//! `preci policy`: create, check and release an org's policy.
//!
//! The signing key exists in three places only: in memory here, in a secret of the policy repo's
//! `release` environment, and in the environment of the release step. It is never saved, printed
//! or passed as an argument.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand};
use preci_attest::bundle::{BUNDLE_SCHEMA, BundlePayload, sign_bundle};
use preci_attest::dsse::Envelope;
use preci_attest::keys::{PublicKey, SecretKey};
use preci_client::ApiMessage;
use preci_core::git::{PLAIN_OUTPUT, Repo};
use preci_core::policy::{PolicySet, is_policy_file};
use preci_core::proc::command;
use preci_core::repo_name::RepoName;
use preci_when::When;
use serde::Deserialize;
use serde_json::{Value, json};
use ureq::tls::{RootCerts, TlsConfig};

use super::policy_workflows::{self, WorkflowsArgs};
use super::store::fail;

const KEY_VAR: &str = "PRECI_BUNDLE_KEY";
const BUNDLE_DAYS: i64 = 30;

#[derive(Args, Debug)]
pub struct PolicyArgs {
    #[command(subcommand)]
    pub command: PolicyCommand,
}

#[derive(Subcommand, Debug)]
pub enum PolicyCommand {
    /// Create a repo with shared checks. With `--server`, a policy repo with its signing key.
    Init(PolicyInitArgs),
    /// Make a new signing key and store it as a secret of the policy repo.
    Key(PolicyKeyArgs),
    /// Check the policy files and list every problem.
    Check(PolicyCheckArgs),
    /// Sign the policy and send it to the server. Run by the policy repo's release workflow.
    Release(PolicyReleaseArgs),
    /// Compare the `hosted` list of this repo with its workflow files.
    Workflows(WorkflowsArgs),
}

#[derive(Args, Debug)]
pub struct PolicyInitArgs {
    /// The repo to create, as `owner/name`.
    pub repo: String,
    /// Your org's preci server, if it has one. Shared checks need none.
    #[arg(long)]
    pub server: Option<String>,
    /// Folder for the local copy.
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// With `--server`: write the files and print the `gh` commands, but create nothing on GitHub.
    /// Without it that is always so.
    #[arg(long)]
    pub no_create: bool,
}

#[derive(Args, Debug)]
pub struct PolicyKeyArgs {
    /// The policy repo, as `owner/name`.
    pub repo: String,
    /// Your org's preci server.
    #[arg(long)]
    pub server: String,
}

#[derive(Args, Debug)]
pub struct PolicyCheckArgs {
    /// The policy repo. Defaults to the current folder.
    pub dir: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct PolicyReleaseArgs {
    /// Version of the bundle. It must be higher than the last one.
    #[arg(long)]
    pub version: u64,
    /// Your org's preci server.
    #[arg(long)]
    pub server: String,
    /// The policy repo on GitHub, as `owner/name`: warn when its `main` needs no review.
    #[arg(long)]
    pub repo: Option<String>,
    /// Also write the signed bundle to this file.
    #[arg(long)]
    pub out: Option<PathBuf>,
}

/// What happened, why, and what next.
type Outcome<T = ()> = Result<T, String>;

pub fn policy(args: PolicyArgs) -> i32 {
    let done = match args.command {
        PolicyCommand::Workflows(args) => return policy_workflows::workflows(args),
        PolicyCommand::Init(args) => init(args),
        PolicyCommand::Key(args) => key(args),
        PolicyCommand::Check(args) => check(args),
        PolicyCommand::Release(args) => release(args),
    };
    match done {
        Ok(()) => 0,
        Err(message) => fail(message),
    }
}

// ---- check ------------------------------------------------------------------

/// Read and check the policy files in `dir`. The error lists every problem.
pub fn compile(dir: &Path) -> Result<PolicySet, Vec<String>> {
    let files = policy_files(dir);
    // A clone shows a submodule as an empty folder, so only git knows about it.
    let listed = git(dir, &["ls-files", "--stage", "-z"]).unwrap_or_default();
    // `<mode> <id> <stage>`, a tab and the path.
    let entries = listed.split('\0').filter_map(|e| e.split_once('\t'));
    let mut problems: Vec<String> = entries
        .filter_map(|(about, path)| pointer(about.split(' ').next()?, path))
        .collect();
    if problems.is_empty() {
        return compile_files(&files?);
    }
    problems.extend(files.err().unwrap_or_default());
    Err(problems)
}

/// What is wrong with a link or submodule among the policy files. git stores only where those
/// point, so reviewers wouldn't see the policy.
pub(super) fn pointer(mode: &str, path: &str) -> Option<String> {
    let in_policy_folder = matches!(path.split('/').next(), Some("teams" | "repos"));
    let points = matches!(mode, "120000" | "160000");
    (points && (is_policy_file(path) || in_policy_folder)).then(|| {
        format!(
            "{path} is a link or a submodule. Replace it with the files themselves, then run `preci policy check`."
        )
    })
}

/// The same for files that were read already, by path with `/`.
pub(super) fn compile_files(files: &BTreeMap<String, String>) -> Result<PolicySet, Vec<String>> {
    let set = PolicySet::from_files(files).map_err(|e| e.problems)?;
    let mut problems = set.problems_at(now());
    problems.extend(set.bad_conditions(|when| When::parse(when).err().map(|e| e.to_string())));
    if problems.is_empty() {
        Ok(set)
    } else {
        Err(problems)
    }
}

/// The policy files under `dir` as written, by path with `/`.
pub(super) fn policy_files(dir: &Path) -> Result<BTreeMap<String, String>, Vec<String>> {
    let mut files = BTreeMap::new();
    let mut problems = Vec::new();
    walk(dir, "", &mut files, &mut problems);
    if problems.is_empty() {
        Ok(files)
    } else {
        Err(problems)
    }
}

fn walk(
    dir: &Path,
    prefix: &str,
    files: &mut BTreeMap<String, String>,
    problems: &mut Vec<String>,
) {
    let unreadable = |path: &str, why: &dyn std::fmt::Display| {
        format!("{path} could not be read: {why}. Fix that, then run `preci policy check`.")
    };
    let entries = match fs::read_dir(dir).and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
    {
        Ok(entries) => entries,
        Err(e) => return problems.push(unreadable(&dir.display().to_string(), &e)),
    };
    for entry in entries {
        let path = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if path.starts_with('.') {
            continue;
        }
        let on_disk = entry.path();
        let is_link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
        if is_link && (is_policy_file(&path) || on_disk.is_dir()) {
            // git stores the link and not what it points at, so reviewers wouldn't see the policy.
            problems.push(format!(
                "{path} is a link. Replace it with the file itself, then run `preci policy check`."
            ));
        } else if on_disk.is_dir() {
            walk(&on_disk, &format!("{path}/"), files, problems);
        } else if is_policy_file(&path) {
            match fs::read_to_string(&on_disk) {
                Ok(text) => {
                    files.insert(path, text);
                }
                Err(e) => problems.push(unreadable(&path, &e)),
            }
        }
    }
}

fn check(args: PolicyCheckArgs) -> Outcome {
    let dir = args.dir.unwrap_or_else(|| ".".into());
    let set = compile(&dir).map_err(list)?;
    println!(
        "The policy for {} has no problems: {}, {} and {}.",
        set.org.name,
        count(set.org.layer.checks.len(), "org check"),
        count(set.teams.len(), "team file"),
        count(set.repos.len(), "repo file"),
    );
    for note in set.notes() {
        println!("\nNote: {}", one_line(&note));
    }
    print!("{}", name_list(&set));
    for hint in host_hints(&dir, &set) {
        println!("\nNote: {}", one_line(&hint));
    }
    for q in &set.quarantine {
        let entry = format!(
            "quarantine.yml: `{}` in check `{}` of {}",
            q.test, q.check, q.repo
        );
        let what = if q.counts(now()) {
            format!(
                "{entry} may fail until {} without failing its check.",
                q.until
            )
        } else {
            format!(
                "{entry} counts again since {} ended. The entry can be removed.",
                q.until
            )
        };
        println!("\nNote: {}", one_line(&what));
    }
    if !set.teams.is_empty() {
        println!(
            "\nThese team files reach these repos. org.yml doesn't say which repos belong to a team, so check in the review that each one does:"
        );
        for (name, team) in &set.teams {
            println!("- teams/{name}.yml: {}", one_line(&team.repos.join(", ")));
        }
    }
    Ok(())
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// The full name of every repo that a file is for. A name without a host is on github.com, and
/// this is where an org on another host notices.
fn name_list(set: &PolicySet) -> String {
    let mut text = String::new();
    for (file, repos) in set.names() {
        let repos: Vec<String> = repos.into_iter().collect();
        text.push_str(&format!("\n{file} is for {}", repos.join(", ")));
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// What to write when the policy repo itself is on another host than the repos it names. A name
/// without a host used to match any host.
fn host_hints(dir: &Path, set: &PolicySet) -> Vec<String> {
    let own = Repo::discover(dir).ok().flatten();
    let own = own.and_then(|repo| RepoName::of_remote(&repo, "origin"));
    let host = own.as_ref().map_or("", RepoName::host);
    if host == "github.com" || !host.contains('.') {
        return Vec::new();
    }
    let mut hints = Vec::new();
    for (file, repos) in set.names() {
        for path in repos
            .iter()
            .filter_map(|repo| repo.strip_prefix("github.com/"))
        {
            let instead = match file.split('/').next() {
                Some("repos") => format!("move the file to repos/{host}/{path}.yml"),
                Some("teams") => format!("write `- {host}/{path}` in {file}"),
                _ => format!("write `repo: {host}/{path}` in {file}"),
            };
            hints.push(format!(
                "{file} is for {path} on github.com, but this policy repo is on {host}. If the repo is there too, {instead}."
            ));
        }
    }
    hints
}

pub(super) fn list(problems: Vec<String>) -> String {
    let lines: Vec<String> = problems.iter().map(|p| one_line(p)).collect();
    format!(
        "{} in the policy:\n- {}",
        count(problems.len(), "problem"),
        lines.join("\n- ")
    )
}

// ---- release ----------------------------------------------------------------

fn release(args: PolicyReleaseArgs) -> Outcome {
    let retry = format!("preci policy release --version {}", args.version);
    let server = server_url(&args.server, &retry)?;
    let retry = format!("{retry} --server {server}");
    let root = git(Path::new("."), &["rev-parse", "--show-toplevel"]).map_err(|why| {
        format!("a release is made from a commit of the policy repo, and git found none here: {why}. Go to your clone of it, then run `git status`.")
    })?;
    let root = Path::new(&root);

    let source_commit = git(root, &["rev-parse", "--verify", "HEAD"]).map_err(|why| {
        format!("the policy repo has no commit to release: {why}. Commit the policy, then run `git log`.")
    })?;
    let files = committed_files(root, &source_commit)?;
    let changed = differences(&files, &policy_files(root).map_err(list)?);
    if !changed.is_empty() {
        return Err(format!(
            "nothing was released, because these policy files differ from the last commit: {}. A release holds only what was reviewed and committed. Commit or undo the changes, then run `git status`.",
            one_line(&changed.join(", "))
        ));
    }
    let set = compile_files(&files).map_err(list)?;
    let names = name_list(&set);
    let key = key_from_env()?;

    let issued_at = now();
    let bundle = BundlePayload {
        schema: BUNDLE_SCHEMA,
        org: set.org.name,
        server: Some(server.clone()),
        version: args.version,
        issued_at,
        expires_at: issued_at + BUNDLE_DAYS * 24 * 60 * 60,
        source_commit,
        files,
    };
    let envelope = sign_bundle(&bundle, &key);
    if let Some(out) = &args.out {
        let text = serde_json::to_string_pretty(&envelope).expect("an envelope is plain JSON");
        fs::write(out, text + "\n").map_err(|e| {
            format!(
                "nothing was released, because the signed policy could not be written to {}: {e}. Choose another file for `--out`, then run `{retry}` again.",
                out.display()
            )
        })?;
    }
    publish(&server, &envelope, &retry)?;
    println!(
        "Released policy version {} for {} to {server}. Laptops get it on their next run. It lasts {BUNDLE_DAYS} days.\nSigned by {}.",
        bundle.version,
        bundle.org,
        key.public().fingerprint()
    );
    print!("{names}");
    if let Some(why) = args.repo.as_deref().and_then(review_gap) {
        // GitHub shows a line like this on the page of the workflow run.
        println!("::warning title=preci policy::{}", one_line(&why));
    }
    Ok(())
}

/// Why it is not certain that a change to `main` of `repo` needs a review, if it isn't.
fn review_gap(repo: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Rule {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        parameters: Value,
    }
    let fix = format!(
        "Until one does, anyone with write access can change the policy for everyone. Add one at https://github.com/{repo}/settings/rules."
    );
    if let Err(why) = owner_and_name(repo) {
        return Some(why);
    }
    // The rules of the org count too.
    let rules = format!("repos/{repo}/rules/branches/main?per_page=100");
    let rules: Vec<Rule> = match gh(&["api", &rules], None)
        .and_then(|said| serde_json::from_str(&said).map_err(|e| format!("{e}.")))
    {
        Ok(rules) => rules,
        Err(why) => {
            return Some(format!(
                "preci could not ask GitHub whether a rule requires a review for `main`: {why} {fix}"
            ));
        }
    };
    let reviewed = rules.iter().any(|rule| {
        let asks = &rule.parameters;
        rule.kind == "pull_request"
            && (asks["required_approving_review_count"].as_u64() > Some(0)
                || asks["require_code_owner_review"] == true)
    });
    if reviewed {
        return None;
    }
    // The older kind of rule, which only admins can read.
    match gh(
        &["api", &format!("repos/{repo}/branches/main/protection")],
        None,
    ) {
        Ok(said) => {
            let protection: Value = serde_json::from_str(&said).unwrap_or_default();
            if protection["required_pull_request_reviews"].is_object() {
                return None;
            }
        }
        Err(why) if why.contains("HTTP 404") => {}
        Err(_) => {
            return Some(format!(
                "no ruleset requires a review for `main`, and preci may not read whether branch protection does. {fix}"
            ));
        }
    }
    Some(format!("no rule requires a review for `main`. {fix}"))
}

/// The policy files of `commit`, byte for byte. The folder isn't asked: it can hold files that
/// nobody reviewed and that `git status` doesn't name, such as those of a repo inside the repo.
fn committed_files(root: &Path, commit: &str) -> Outcome<BTreeMap<String, String>> {
    let unreadable = |why: String| {
        format!(
            "nothing was released, because git could not read the last commit: {why}. To see why, run `git fsck`."
        )
    };
    let tree = git(root, &["ls-tree", "-r", "-z", "--full-tree", commit]).map_err(unreadable)?;
    let mut files = BTreeMap::new();
    let mut problems = Vec::new();
    for entry in tree.split('\0').filter(|entry| !entry.is_empty()) {
        // `<mode> <type> <id>`, a tab and the path.
        let parsed = entry.split_once('\t').and_then(|(about, path)| {
            let mut about = about.split(' ');
            Some((about.next()?, about.nth(1)?, path))
        });
        let Some((mode, id, path)) = parsed else {
            return Err(unreadable(format!("`{}` is unexpected", one_line(entry))));
        };
        if let Some(problem) = pointer(mode, path) {
            problems.push(problem);
            continue;
        }
        match mode {
            "100644" | "100755" if is_policy_file(path) => {
                let blob = git_bytes(root, &["cat-file", "blob", id]).map_err(unreadable)?;
                match String::from_utf8(blob) {
                    Ok(text) => {
                        files.insert(path.to_string(), text);
                    }
                    Err(_) => problems.push(format!(
                        "{path} is not UTF-8 text. Save it as UTF-8, then run `preci policy check`."
                    )),
                }
            }
            _ => {}
        }
    }
    if problems.is_empty() {
        Ok(files)
    } else {
        Err(list(problems))
    }
}

/// The files that aren't the same in both. Line ends don't count: git may convert them.
fn differences(
    committed: &BTreeMap<String, String>,
    folder: &BTreeMap<String, String>,
) -> Vec<String> {
    let text = |files: &BTreeMap<String, String>, path: &str| {
        files.get(path).map(|text| text.replace("\r\n", "\n"))
    };
    let paths: BTreeSet<&String> = committed.keys().chain(folder.keys()).collect();
    paths
        .into_iter()
        .filter(|path| text(committed, path) != text(folder, path))
        .cloned()
        .collect()
}

fn key_from_env() -> Outcome<SecretKey> {
    const NEXT: &str = "To make a new key and store it there, run `preci policy key <owner>/<name> --server <url>`.";
    let text = std::env::var(KEY_VAR).unwrap_or_default();
    if text.trim().is_empty() {
        return Err(format!(
            "nothing was released, because {KEY_VAR} is not set, so there is no key to sign with. The release workflow reads it from a secret of the `release` environment. {NEXT}"
        ));
    }
    SecretKey::parse(&text).map_err(|e| {
        format!("nothing was released, because {KEY_VAR} does not hold a signing key: {e}. {NEXT}")
    })
}

fn publish(server: &str, envelope: &Envelope, retry: &str) -> Outcome {
    // An error means that a provider is installed already, which is as good. Deprecated since
    // rustls prefers aws-lc for post-quantum key exchange; DECISIONS.md says why preci uses ring.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(60)))
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .into();
    let url = format!("{server}/api/v1/bundles");
    let mut answer = agent.put(&url).send_json(envelope).map_err(|e| {
        format!("the policy was not released, because {server} could not be reached: {e}. Check that the server is running, then run `{retry}` again.")
    })?;
    let status = answer.status();
    if status.is_success() {
        return Ok(());
    }
    let body = answer.body_mut().read_to_string().unwrap_or_default();
    Err(match serde_json::from_str::<ApiMessage>(&body) {
        Ok(said) => format!(
            "the policy was not released, because {server} refused it: {} Next: {}",
            one_line(&said.message),
            one_line(&said.next)
        ),
        Err(_) => format!(
            "the policy was not released: {server} answered with status {}, which is not an answer of a preci server. Check the address, then run `{retry}` again.",
            status.as_u16()
        ),
    })
}

/// Text from elsewhere, for a log. GitHub Actions obeys lines that start with `::`.
pub(super) fn one_line(text: &str) -> String {
    text.replace(char::is_control, " ")
}

/// The server's address without a slash at the end. Plain http is for this computer only.
///
/// `retry` is the start of the command to run again, without `--server`.
fn server_url(text: &str, retry: &str) -> Outcome<String> {
    let bad = |why: &str| {
        format!(
            "`{}` can't be used as the server: {why}. Run `{retry} --server https://preci.example.com` with your own server.",
            one_line(text)
        )
    };
    let url = url::Url::parse(text).map_err(|e| bad(&e.to_string()))?;
    if !url.username().is_empty() || url.password().is_some() {
        // Not repeated here, because this may end up in a log.
        return Err(format!(
            "the server address holds a user name or password. Leave them out: run `{retry} --server https://preci.example.com` with your own server."
        ));
    }
    let local = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(name)) => name == "localhost",
        None => false,
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && local) {
        return Err(bad("it has to start with https://"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(bad("it has something after the address"));
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

pub(super) fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |time| time.as_secs() as i64)
}

// ---- init and key -----------------------------------------------------------

/// `templates/shared-repo`, by path.
const SHARED_TEMPLATE: [(&str, &str); 4] = [
    (
        "org.yml",
        include_str!("../../../../templates/shared-repo/org.yml"),
    ),
    (
        "README.md",
        include_str!("../../../../templates/shared-repo/README.md"),
    ),
    (
        "quarantine.yml",
        include_str!("../../../../templates/policy-repo/quarantine.yml"),
    ),
    (
        ".github/workflows/check.yml",
        include_str!("../../../../templates/policy-repo/.github/workflows/check.yml"),
    ),
];

/// `templates/policy-repo`, by path.
const TEMPLATE: [(&str, &str); 8] = [
    (
        "quarantine.yml",
        include_str!("../../../../templates/policy-repo/quarantine.yml"),
    ),
    (
        "org.yml",
        include_str!("../../../../templates/policy-repo/org.yml"),
    ),
    (
        "teams/example.yml",
        include_str!("../../../../templates/policy-repo/teams/example.yml"),
    ),
    (
        "repos/example.yml",
        include_str!("../../../../templates/policy-repo/repos/example.yml"),
    ),
    (
        "CODEOWNERS",
        include_str!("../../../../templates/policy-repo/CODEOWNERS"),
    ),
    (
        "README.md",
        include_str!("../../../../templates/policy-repo/README.md"),
    ),
    (
        ".github/workflows/check.yml",
        include_str!("../../../../templates/policy-repo/.github/workflows/check.yml"),
    ),
    (
        ".github/workflows/release.yml",
        include_str!("../../../../templates/policy-repo/.github/workflows/release.yml"),
    ),
];

fn init(args: PolicyInitArgs) -> Outcome {
    let (owner, name) = owner_and_name(&args.repo)?;
    let retry = format!("preci policy init {}", args.repo);
    let server = match &args.server {
        Some(server) => Some(server_url(server, &retry)?),
        None => None,
    };
    let retry = match &server {
        Some(server) => format!("{retry} --server {server}"),
        None => retry,
    };
    let dir = args.dir.unwrap_or_else(|| name.into());
    let in_use = match fs::read_dir(&dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(e) => e.kind() != ErrorKind::NotFound,
    };
    if in_use {
        return Err(format!(
            "{} already exists and isn't an empty folder, so nothing was created. Choose another folder with `{retry} --dir <path>`.",
            dir.display()
        ));
    }
    let Some(server) = server else {
        return init_shared(&dir, owner, &args.repo, &retry);
    };
    if !args.no_create {
        logged_in()?;
    }

    write_template(&dir, &TEMPLATE, owner, &args.repo, &server).map_err(|e| {
        format!("the policy files could not be written to {}: {e}. Fix that, delete the folder, then run `{retry}` again.", dir.display())
    })?;
    // Without `[skip ci]` this push would start a release that has to fail: the server doesn't know
    // the key yet.
    commit(&dir, "Add the preci policy [skip ci]").map_err(|why| {
        format!("the policy files are in {}, but git could not commit them: {why}. Fix that, delete the folder, then run `{retry}` again.", dir.display())
    })?;

    let path = dir.display().to_string();
    let quoted = quoted(&path);
    let steps = [
        format!("gh repo create {} --private --source {quoted}", args.repo),
        format!("git -C {quoted} push -u origin main"),
        format!("preci policy key {} --server {server}", args.repo),
    ];
    if args.no_create {
        println!(
            "The policy files are in {path}. Nothing was created on GitHub. To do that, run these in order:\n\n{}\n\nThe last one makes the signing key and says what to do with its public half.",
            steps.join("\n")
        );
        return Ok(());
    }

    let stopped = |done: usize, what: &str, why: String| {
        format!(
            "{what}: {why}\nThe policy files are in {path}. Fix that, then finish by running:\n{}",
            steps[done..].join("\n")
        )
    };
    gh(
        &["repo", "create", &args.repo, "--private", "--source", &path],
        None,
    )
    .map_err(|why| stopped(0, &format!("{} was not created on GitHub", args.repo), why))?;
    push(&dir).map_err(|why| stopped(1, "the policy files were not pushed", why))?;
    // The key comes last: if anything before it fails, there is no key whose public half is lost.
    let public = store_new_key(&args.repo).map_err(|why| {
        stopped(
            2,
            "the repo is on GitHub, but no signing key was saved",
            why,
        )
    })?;

    println!(
        "Created {} on GitHub, with a copy in {path}. Its policy is a draft, so no repo uses it yet.\nBefore you change that, follow README.md there to require reviews on main.\n",
        args.repo
    );
    if let Some(why) = review_gap(&args.repo) {
        println!("\nWarning: {}", one_line(&why));
    }
    print_next(&args.repo, &server, &public);
    Ok(())
}

fn quoted(path: &str) -> String {
    if path.contains(char::is_whitespace) {
        format!("\"{path}\"")
    } else {
        path.to_string()
    }
}

/// Write a repo with shared checks to `dir`, and say how to publish it. Nothing leaves this
/// computer.
fn init_shared(dir: &Path, owner: &str, repo: &str, retry: &str) -> Outcome {
    write_template(dir, &SHARED_TEMPLATE, owner, repo, "").map_err(|e| {
        format!("the files could not be written to {}: {e}. Fix that, delete the folder, then run `{retry}` again.", dir.display())
    })?;
    commit(dir, "Add shared checks").map_err(|why| {
        format!("the files are in {}, but git could not commit them: {why}. Fix that, delete the folder, then run `{retry}` again.", dir.display())
    })?;
    let path = dir.display().to_string();
    println!(
        "The files are in {path}. No check is in them yet: write yours in org.yml, then commit.

To publish the repo on GitHub (leave out `--private` for a public one):

gh repo create {repo} --private --source {quoted} --push

Then, in each repo that should use it:

preci add shared {repo}
preci propose

A change counts for all of them once it is merged there. README.md says how to protect it.",
        quoted = quoted(&path)
    );
    Ok(())
}

fn key(args: PolicyKeyArgs) -> Outcome {
    owner_and_name(&args.repo)?;
    let server = server_url(&args.server, &format!("preci policy key {}", args.repo))?;
    logged_in()?;
    let public = store_new_key(&args.repo)
        .map_err(|why| {
            format!("{} did not get a new signing key, and nothing was saved: {why}\nFix that, then run `preci policy key {} --server {server}` again.", args.repo, args.repo)
        })?;
    println!("Stored a new signing key for {}.\n", args.repo);
    print_next(&args.repo, &server, &public);
    println!(
        "
If this replaces another key, keep that order: laptops use the new key only once their repo lists
it, and nothing is signed with it until step 3. After the release, remove the old key from each
`.preci.yml`. If the old key leaked, remove it first, and revoke it: run
`preci-server admin signing-keys revoke <old key>` on the server. To see the release, run `gh run list --repo {}`.",
        args.repo
    );
    Ok(())
}

fn print_next(repo: &str, server: &str, public: &PublicKey) {
    println!(
        "The signing key is a secret of the `release` environment on GitHub, and there is no other copy.
If it is lost, make a new one with `preci policy key {repo} --server {server}`
and add its public key to each repo by pull request.

Public key:  {public}
Fingerprint: {}

Next:
1. Add this to `.preci.yml` in each repo, by pull request. Keep keys that are listed there already.

org:
  server: \"{server}\"
  bundle_keys:
    - \"{public}\"

2. Add the public key to the server. If you are still in its setup wizard, paste it there. Otherwise
   run this on the server:

preci-server admin signing-keys add {public}

3. Release the policy with `gh workflow run release.yml --repo {repo}`.",
        public.fingerprint()
    );
}

fn owner_and_name(repo: &str) -> Outcome<(&str, &str)> {
    let good = |part: &str| {
        !part.is_empty()
            && !part.starts_with(['-', '.'])
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    repo.split_once('/')
        .filter(|(owner, name)| good(owner) && good(name))
        .ok_or_else(|| {
            format!("`{}` is not a repo name. Give it as owner/name, for example `preci policy init acme/policy --server https://preci.example.com`.", one_line(repo))
        })
}

fn write_template(
    dir: &Path,
    template: &[(&str, &str)],
    owner: &str,
    repo: &str,
    server: &str,
) -> std::io::Result<()> {
    for (path, text) in template {
        // A checkout on Windows may have given the template CRLF line ends.
        let text = text
            .replace("\r\n", "\n")
            .replace("your-org/policy", repo)
            .replace("your-org", owner)
            .replace("https://preci.example.com", server)
            .replace("\"0.0.0\"", &format!("\"{}\"", env!("CARGO_PKG_VERSION")));
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap_or(dir))?;
        fs::write(path, text)?;
    }
    Ok(())
}

fn commit(dir: &Path, message: &str) -> Outcome {
    git(dir, &["init", "--quiet", "-b", "main"])?;
    git(dir, &["add", "--all", "--force"])?;
    git(
        dir,
        &["commit", "--quiet", "--no-verify", "-s", "-m", message],
    )?;
    Ok(())
}

/// Push over https with the login of `gh`, as `gh repo create --push` does.
fn push(dir: &Path) -> Outcome {
    git(
        dir,
        &[
            "-c",
            "credential.https://github.com.helper=",
            "-c",
            "credential.https://github.com.helper=!gh auth git-credential",
            "push",
            "--quiet",
            "--no-verify",
            "-u",
            "origin",
            "main",
        ],
    )
    .map(drop)
}

/// Make a key, hand it to GitHub, and return its public half.
///
/// `gh` reads the secret from standard input and encrypts it before it leaves the computer.
fn store_new_key(repo: &str) -> Outcome<PublicKey> {
    limit_environment(repo)?;
    let key = SecretKey::generate();
    gh(
        &["secret", "set", KEY_VAR, "--env", "release", "--repo", repo],
        Some(&key.expose_text()),
    )?;
    Ok(key.public())
}

/// Make sure that only `main` can use the `release` environment. Without that limit, a workflow
/// on any branch could read the key, with no review.
///
/// An environment that has a limit is left alone: setting it again would drop its reviewers.
fn limit_environment(repo: &str) -> Outcome {
    let env = format!("repos/{repo}/environments/release");
    let branches = format!("{env}/deployment-branch-policies");
    let limit = match gh(&["api", &env, "--jq", ".deployment_branch_policy"], None) {
        Ok(limit) => limit,
        Err(why) if why.contains("HTTP 404") => {
            let body = json!({"deployment_branch_policy":
                {"protected_branches": false, "custom_branch_policies": true}});
            gh(
                &["api", "--method", "PUT", &env, "--input", "-"],
                Some(&body.to_string()),
            )
            .map_err(|why| {
                format!("GitHub did not create the `release` environment, which keeps the key away from other branches: {why} In a private repo this needs GitHub Team or Enterprise, or Pro for a personal account.")
            })?;
            return allow_main(&branches);
        }
        Err(why) => return Err(why),
    };
    if limit.is_empty() || limit == "null" {
        return Err(format!(
            "any branch can use the `release` environment, so a workflow on any branch could read the key. Limit it to the branch `main` at {}.",
            settings(repo)
        ));
    }
    let limit: Value = serde_json::from_str(&limit).unwrap_or_default();
    if limit["custom_branch_policies"] == true {
        return only_main(repo, &branches);
    }
    if limit["protected_branches"] == true {
        // Without any protection rule, GitHub lets every branch use such an environment.
        let rule = format!("repos/{repo}/branches/main/protection");
        return match gh(&["api", &rule], None) {
            Ok(_) => Ok(()),
            Err(why) if why.contains("HTTP 404") => Err(format!(
                "the `release` environment is limited to protected branches, but `main` has no branch protection rule. While a repo has none at all, GitHub lets every branch use it and read the key. Limit it to the branch `main` at {}.",
                settings(repo)
            )),
            Err(why) => Err(format!(
                "the `release` environment is limited to protected branches, and GitHub didn't say whether `main` is one: {why} Limit it to the branch `main` at {}.",
                settings(repo)
            )),
        };
    }
    Err(format!(
        "GitHub's answer doesn't say which branches can use the `release` environment. Limit it to the branch `main` at {}.",
        settings(repo)
    ))
}

fn settings(repo: &str) -> String {
    format!("https://github.com/{repo}/settings/environments")
}

/// Accept a list that holds the branch `main` and nothing else, and complete an empty one.
fn only_main(repo: &str, branches: &str) -> Outcome {
    #[derive(Deserialize)]
    struct Rules {
        total_count: usize,
        branch_policies: Vec<Rule>,
    }
    #[derive(Deserialize)]
    struct Rule {
        name: String,
        #[serde(rename = "type")]
        kind: String,
    }

    let answer = gh(&["api", &format!("{branches}?per_page=100")], None)?;
    let rules: Rules = serde_json::from_str(&answer).map_err(|e| {
        format!("GitHub's list of the branches that can use the `release` environment can't be read: {e}. Check it at {}.", settings(repo))
    })?;
    if rules.total_count == 0 && rules.branch_policies.is_empty() {
        return allow_main(branches);
    }
    let extra: Vec<String> = rules
        .branch_policies
        .iter()
        .filter(|rule| rule.kind != "branch" || rule.name != "main")
        .map(|rule| format!("{} `{}`", one_line(&rule.kind), one_line(&rule.name)))
        .collect();
    if extra.is_empty() && rules.total_count == rules.branch_policies.len() {
        return Ok(());
    }
    let mut shown: Vec<String> = extra.into_iter().take(5).collect();
    if rules.total_count > shown.len() + 1 {
        shown.push("others".into());
    }
    let shown = shown.join(", ");
    Err(format!(
        "not only the branch `main` can use the `release` environment, but also: {shown}. A workflow there could read the key without a review. Leave only the branch `main` at {}.",
        settings(repo)
    ))
}

fn allow_main(branches: &str) -> Outcome {
    let body = json!({"name": "main", "type": "branch"}).to_string();
    gh(
        &["api", "--method", "POST", branches, "--input", "-"],
        Some(&body),
    )
    .map(drop)
}

// ---- gh and git -------------------------------------------------------------

fn logged_in() -> Outcome {
    gh(&["auth", "status"], None).map(drop).map_err(|why| {
        format!("preci creates the policy repo with GitHub's `gh` tool, which is not ready: {why} Nothing was created. Log in with `gh auth login`.")
    })
}

/// Run `gh` and return what it printed. The error is what it said, on one line.
fn gh(args: &[&str], stdin: Option<&str>) -> Outcome<String> {
    let mut cmd = command("gh");
    cmd.args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .env_remove(KEY_VAR);
    let out = run(cmd, stdin).map_err(|e| match e {
        RunError::NotFound => {
            "`gh` is not installed. Get it from https://cli.github.com.".to_string()
        }
        RunError::Failed(why) => format!("{}.", why.trim_end_matches('.')),
    })?;
    Ok(trimmed(&out))
}

fn git(dir: &Path, args: &[&str]) -> Outcome<String> {
    git_bytes(dir, args).map(|out| trimmed(&out))
}

/// The same, with the output exactly as git wrote it.
fn git_bytes(dir: &Path, args: &[&str]) -> Outcome<Vec<u8>> {
    let mut cmd = command("git");
    // git runs hooks and filters, which have no business with the key.
    cmd.arg("-C")
        .arg(dir)
        .args(PLAIN_OUTPUT)
        .args(args)
        .env_remove(KEY_VAR);
    run(cmd, None).map_err(|e| match e {
        RunError::NotFound => "`git` is not installed".to_string(),
        RunError::Failed(why) => why.trim_end_matches('.').to_string(),
    })
}

/// Text without the line break at the end.
fn trimmed(out: &[u8]) -> String {
    String::from_utf8_lossy(out).trim_end().to_string()
}

enum RunError {
    NotFound,
    Failed(String),
}

/// Run `cmd` with `stdin` and return its output.
fn run(mut cmd: std::process::Command, stdin: Option<&str>) -> Result<Vec<u8>, RunError> {
    let failed = |e: std::io::Error| RunError::Failed(e.to_string());
    let input = if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = cmd
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => RunError::NotFound,
            _ => failed(e),
        })?;
    if let (Some(mut pipe), Some(text)) = (child.stdin.take(), stdin) {
        // A program that fails early closes its input. Its own message says more than this error.
        let _ = pipe.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().map_err(failed)?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said: Vec<&str> = said
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    Err(RunError::Failed(if said.is_empty() {
        format!("it ended with {}", out.status)
    } else {
        one_line(&said.join(" "))
    }))
}
