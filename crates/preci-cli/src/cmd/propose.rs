//! `preci propose`: turn a local edit of the checks into a pull request.
//!
//! The commit is made in a temporary worktree of the remote's default branch, with a detached
//! `HEAD`. So the user's working copy, index and branches are never written, and a run that is
//! killed halfway leaves no branch behind.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

use clap::Args;
use preci_core::config::{CheckDef, parse_config};
use preci_core::git::{NO_UPKEEP, PLAIN_OUTPUT, Repo, is_object_id};
use preci_core::policy::{
    OrgPolicy, PolicyLayer, PolicySet, Quarantined, check_names, is_policy_file,
};
use preci_core::proc::command;
use preci_core::repo_name::RepoName;
use serde::Serialize;
use serde_json::Value;

use super::store::fail;
use super::{NOT_A_REPO, open_repo, policy};
use crate::ci_change::is_ci_file;
use crate::trust::commands_of;
use crate::worktree_record;

const CONFIG: &str = ".preci.yml";
const BRANCH: &str = "preci/propose-";
/// How many left-out files are named one by one.
const NAMED: usize = 10;

#[derive(Args, Debug)]
pub struct ProposeArgs {
    /// Title of the pull request.
    #[arg(long)]
    pub title: Option<String>,
    /// Propose the checks that the workflows on the default branch got since `.preci.yml` last
    /// changed there. Your own files stay as they are, and nothing of yours is proposed.
    #[arg(long)]
    pub update: bool,
    /// Show what would be proposed and change nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// What happened, why, and what next.
type Outcome<T = ()> = Result<T, String>;

pub fn propose(args: ProposeArgs) -> i32 {
    match run(&args) {
        Ok(()) => 0,
        Err(message) => fail(message),
    }
}

/// The remote's default branch, as it is now.
struct Base {
    branch: String,
    tip: String,
}

/// What would be proposed.
struct Edit {
    /// Whether this is a policy repo.
    policy: bool,
    base: Base,
    /// New contents by path, `None` for a deleted file.
    files: BTreeMap<String, Option<String>>,
    /// Changed files that aren't part of the proposal.
    left_out: Vec<String>,
}

impl Edit {
    /// That others have to approve what is new in here, so that nobody is surprised after the merge.
    /// The first `.preci.yml` of a repo asks nobody.
    fn approval_note(&self, repo: &Repo) -> Option<String> {
        const THEN: &str = "each person who uses it is asked once to approve them in a terminal: `preci approve policy`. Until then the new checks don't run on that computer, and the others do.";
        if self.policy {
            return Some(format!("If it has new commands, {THEN}"));
        }
        let new = parse_config(self.files.get(CONFIG)?.as_ref()?).ok()?;
        let old = repo.show(&self.base.tip, CONFIG).ok().flatten()?;
        let old = parse_config(&old)
            .map(|c| commands_of(&c))
            .unwrap_or_default();
        let added = commands_of(&new).iter().any(|c| !old.contains(c));
        added.then(|| format!("It has new commands. After the merge {THEN}"))
    }
}

fn run(args: &ProposeArgs) -> Outcome {
    let repo = open_repo()
        .map_err(|e| format!("{e:#}. To see why, run `git status`."))?
        .ok_or_else(|| NOT_A_REPO.trim_start_matches("preci: ").to_string())?;
    let route = Route::of(&repo);
    let edit = match args.update {
        true => find_update(&repo, &route.base)?,
        false => find_edit(&repo, &route.base)?,
    };
    if args.update && edit.files.is_empty() {
        println!(
            "Nothing to propose: since `.preci.yml` last changed on `{}`, its workflows got no check that is missing there.",
            edit.base.branch
        );
        return Ok(());
    }
    if edit.files.is_empty() {
        let what = if edit.policy {
            "no policy file of yours differs"
        } else {
            "neither your `.preci.yml` nor a workflow file differs"
        };
        println!(
            "Nothing to propose: {what} from `{}` on the remote.",
            edit.base.branch
        );
        print_left_out(&edit.left_out);
        return Ok(());
    }

    check(&repo, &edit)?;
    let changes = describe(&repo, &edit);
    let title = args.title.clone().unwrap_or_else(|| {
        let what = match edit.files.keys().any(|path| path == CONFIG) {
            _ if edit.policy => "preci policy",
            true if args.update => ".preci.yml with the checks of the workflows",
            true => CONFIG,
            false => "the CI workflows",
        };
        format!("Update {what}")
    });
    if args.dry_run {
        println!(
            "Dry run: nothing was changed. `preci propose` would open a pull request to `{}` titled \"{title}\" with:\n\n{changes}",
            edit.base.branch
        );
        print_left_out(&edit.left_out);
        if let Some(note) = edit.approval_note(&repo) {
            println!("{note}");
        }
        return Ok(());
    }

    let github = route.name.as_ref().map(|name| name.to_string());
    logged_in(&repo, github.as_deref())?;
    let url = open_pr(&repo, &edit, &route, &title, &changes)?;
    println!("Opened {url}\n\n{changes}");
    print_left_out(&edit.left_out);
    println!("Clients get this on their next run after it is merged.");
    if let Some(note) = edit.approval_note(&repo) {
        println!("{note}");
    }
    Ok(())
}

fn print_left_out(files: &[String]) {
    if files.is_empty() {
        return;
    }
    let mut named = files[..files.len().min(NAMED)].join(", ");
    if files.len() > NAMED {
        named = format!("{named} and {} more", files.len() - NAMED);
    }
    println!("Left out, because preci proposes only its own files: {named}.");
}

// ---- where it goes ----------------------------------------------------------

/// Which repo gets the pull request, and where its branch is pushed to.
struct Route {
    /// The remote that the pull request is for.
    base: String,
    /// Its name, when it has one.
    name: Option<RepoName>,
    branch: Branch,
}

enum Branch {
    /// In the repo that gets the pull request.
    There,
    /// In `origin`, which is a fork of this owner.
    Origin(String),
    /// In a fork that is yet to be found or made, because the user can't push to the repo.
    NewFork,
}

impl Route {
    /// `origin`, unless GitHub says that it is a fork of a repo that another remote is for, or that
    /// this user can't push to it. A fork without such a remote counts as a repo of its own.
    fn of(repo: &Repo) -> Route {
        let name = RepoName::of_remote(repo, "origin");
        let there = |name| Route {
            base: "origin".into(),
            name,
            branch: Branch::There,
        };
        let Some(origin) = name else {
            return there(None);
        };
        // Without an answer, the push itself says what is wrong.
        let about = api(repo, &origin, &[&format!("repos/{}", origin.slug())]);
        let Ok(about) = about else {
            return there(Some(origin));
        };
        let parent = about["parent"]["full_name"].as_str();
        let parent = parent.and_then(|slug| RepoName::parse(&format!("{}/{slug}", origin.host())));
        if let Some(parent) = parent
            && let Some(base) = remote_for(repo, &parent)
        {
            let owner = about["owner"]["login"].as_str().map(str::to_string);
            let owner = owner.unwrap_or_else(|| owner_of(origin.slug()));
            return Route {
                base,
                name: Some(parent),
                branch: Branch::Origin(owner),
            };
        }
        let mut route = there(Some(origin));
        if about["permissions"]["push"] == false {
            route.branch = Branch::NewFork;
        }
        route
    }
}

/// Which of `remotes` is for the repo that `origin` is a fork of. `Some(None)`: none is. `None`:
/// GitHub gave no answer until `until`. It is asked only if another remote could be the one.
pub(crate) fn parent_remote<'a>(
    repo: &Repo,
    remotes: impl Iterator<Item = &'a str>,
    until: Instant,
) -> Option<Option<String>> {
    let Some(origin) = RepoName::of_remote(repo, "origin") else {
        return Some(None);
    };
    let others: Vec<(&str, RepoName)> = remotes
        .filter(|name| *name != "origin")
        .filter_map(|name| Some((name, RepoName::of_remote(repo, name)?)))
        .filter(|(_, name)| *name != origin && name.host() == origin.host())
        .collect();
    if others.is_empty() {
        return Some(None);
    }
    let path = format!("repos/{}", origin.slug());
    let mut cmd = command("gh");
    cmd.args(["api", &path]).current_dir(&repo.root);
    if origin.host() != "github.com" {
        cmd.args(["--hostname", origin.host()]);
    }
    cmd.env("GH_PROMPT_DISABLED", "1");
    let said = crate::shared::within(&mut cmd, until, || None).ok()?;
    let about: Value = serde_json::from_slice(&said.said().ok()?).ok()?;
    let parent = about["parent"]["full_name"].as_str();
    let parent = parent.and_then(|slug| RepoName::parse(&format!("{}/{slug}", origin.host())));
    let found = others
        .iter()
        .find(|(_, name)| Some(name) == parent.as_ref());
    Some(found.map(|(remote, _)| remote.to_string()))
}

fn owner_of(slug: &str) -> String {
    slug.split('/').next().unwrap_or_default().to_string()
}

/// The remote, if any, that is for `name`.
fn remote_for(repo: &Repo, name: &RepoName) -> Option<String> {
    let remotes = git(&repo.root, &["remote"]).ok()?;
    let mut remotes = remotes.lines();
    remotes
        .find(|remote| RepoName::of_remote(repo, remote).as_ref() == Some(name))
        .map(str::to_string)
}

/// Ask the API of the host that `name` is on.
fn api(repo: &Repo, name: &RepoName, args: &[&str]) -> Outcome<Value> {
    let mut all = vec!["api"];
    all.extend(args);
    if name.host() != "github.com" {
        all.extend(["--hostname", name.host()]);
    }
    let said = gh(&repo.root, &all)?;
    serde_json::from_str(&said).map_err(|e| format!("GitHub's answer can't be read: {e}."))
}

/// The user's fork of `name`, made now if there is none yet.
fn fork(repo: &Repo, name: &RepoName) -> Outcome<RepoName> {
    let forks = format!("repos/{}/forks", name.slug());
    let cannot = |why: &str| {
        format!(
            "nothing was proposed, because you can't push to {} and GitHub made no fork of it: {why} Fork it with `gh repo fork {}`.",
            name.slug(),
            name.slug()
        )
    };
    let made = api(repo, name, &["--method", "POST", &forks]).map_err(|why| cannot(&why))?;
    let slug = made["full_name"].as_str().unwrap_or_default();
    RepoName::parse(&format!("{}/{slug}", name.host())).ok_or_else(|| cannot("it gave no name."))
}

// ---- what changed -----------------------------------------------------------

/// Whether `path` is part of a proposal.
fn is_proposed(path: &str, in_policy_repo: bool) -> bool {
    is_ci_file(path, false) || (in_policy_repo && is_policy_file(path))
}

/// The edit is what differs between the working copy and the commit it started from. It is not
/// what differs from the remote's newest commit: proposing that would undo what others merged.
fn find_edit(repo: &Repo, remote: &str) -> Outcome<Edit> {
    let root = &repo.root;
    let base = remote_base(repo, remote)?;
    let start = repo
        .merge_base(&base.tip)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            format!(
                "nothing was proposed, because your branch and `{}` on the remote share no commit, so preci can't tell which changes are yours. Fetch the history with `git fetch --unshallow`.",
                base.branch
            )
        })?;
    let in_policy_repo = root.join("org.yml").is_file();
    let blobs = |rev: &str| -> Outcome<BTreeMap<String, String>> {
        let found = repo.tree_entries(rev).map_err(|e| e.to_string())?;
        Ok(found
            .into_iter()
            .filter(|e| !e.submodule)
            .map(|e| (e.path, e.id))
            .collect())
    };
    let (old, new) = (blobs(&start)?, blobs(&base.tip)?);

    let mut changed = BTreeSet::new();
    for args in [
        &["diff", "--name-only", "--no-renames", "-z", &start][..],
        &["ls-files", "--others", "--exclude-standard", "-z"],
    ] {
        let listed = git(root, args)
            .map_err(|why| format!("git could not list your changes: {why}. Run `git status`."))?;
        changed.extend(
            listed
                .split('\0')
                .filter(|p| !p.is_empty())
                .map(String::from),
        );
    }

    let mut files = BTreeMap::new();
    let mut left_out = Vec::new();
    for path in changed {
        if !is_proposed(&path, in_policy_repo) {
            left_out.push(path);
            continue;
        }
        let unreadable = |why: &str| {
            format!("`{path}` could not be read: {why}. Fix that, then run `preci propose`.")
        };
        let text = match fs::read_to_string(root.join(&path)) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(unreadable(&e.to_string())),
        };
        // As git would store it, so a CRLF checkout is not an edit.
        let mine = match text {
            Some(_) => {
                Some(git(root, &["hash-object", "--", &path]).map_err(|why| unreadable(&why))?)
            }
            None => None,
        };
        let (was, is) = (old.get(&path), new.get(&path));
        if mine.as_ref() == was || mine.as_ref() == is {
            continue;
        }
        if was != is {
            return Err(format!(
                "nothing was proposed, because `{path}` also changed on `{}` since your branch started, and proposing your copy would undo that. Bring your branch up to date with `git pull`.",
                base.branch
            ));
        }
        files.insert(path, text);
    }
    Ok(Edit {
        policy: in_policy_repo,
        base,
        files,
        left_out,
    })
}

/// For `--update`: what [`crate::drift`] finds, on top of the remote's newest commit.
fn find_update(repo: &Repo, remote: &str) -> Outcome<Edit> {
    let base = remote_base(&repo.root, remote)?;
    let new = crate::drift::update(repo, &base.tip)
        .map_err(|why| format!("nothing was proposed: {why:#}"))?;
    Ok(Edit {
        policy: false,
        base,
        files: new
            .map(|text| (CONFIG.to_string(), Some(text)))
            .into_iter()
            .collect(),
        left_out: Vec::new(),
    })
}

/// Ask the remote for its default branch and fetch it. The fetch writes no ref, so nothing of
/// the user's repo moves.
fn remote_base(repo: &Repo, remote: &str) -> Outcome<Base> {
    let root = &repo.root;
    let said = git(root, &["ls-remote", "--symref", remote, "HEAD"]).map_err(|why| {
        format!("the changes go to the remote `{remote}`, which could not be read: {why}. Check it with `git remote -v`.")
    })?;
    let mut branch = None;
    let mut tip = None;
    for line in said.lines() {
        if let Some((left, "HEAD")) = line.split_once('\t') {
            match left.strip_prefix("ref: refs/heads/") {
                Some(name) => branch = Some(name.to_string()),
                None => tip = Some(left.to_string()),
            }
        }
    }
    // The remote chose both.
    let branch = branch.filter(|name| repo.is_branch_ref(&format!("refs/heads/{name}")));
    let tip = tip.filter(|id| is_object_id(id));
    let (Some(branch), Some(tip)) = (branch, tip) else {
        return Err(format!(
            "`{remote}` has no default branch with a commit, so there is nothing to open a pull request against. Push your main branch with `git push -u {remote} main`."
        ));
    };
    // Nothing after the colon: the fetch writes no ref.
    let spec = format!("refs/heads/{branch}:");
    git(
        root,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--refmap=",
            "--end-of-options",
            remote,
            &spec,
        ],
    )
    .map_err(|why| {
        format!("`{branch}` could not be fetched from `{remote}`: {why}. Try `git fetch {remote}`.")
    })?;
    Ok(Base { branch, tip })
}

// ---- checking ---------------------------------------------------------------

/// The policy files as they would be after the merge.
fn policy_files(repo: &Repo, edit: &Edit) -> Outcome<(Files, Files)> {
    let mut before = Files::new();
    let tree = repo
        .tree_entries(&edit.base.tip)
        .map_err(|e| e.to_string())?;
    for entry in tree.into_iter().filter(|e| !e.submodule) {
        if is_policy_file(&entry.path)
            && let Some(text) = show(repo, &edit.base.tip, &entry.path)?
        {
            before.insert(entry.path, text);
        }
    }
    let mut after = before.clone();
    for (path, text) in edit.files.iter().filter(|(path, _)| is_policy_file(path)) {
        match text {
            Some(text) => after.insert(path.clone(), text.clone()),
            None => after.remove(path),
        };
    }
    Ok((before, after))
}

type Files = BTreeMap<String, String>;

fn show(repo: &Repo, rev: &str, path: &str) -> Outcome<Option<String>> {
    repo.show(rev, path).map_err(|e| e.to_string())
}

/// Refuse what the release job or the next run would refuse, before anything is pushed.
fn check(repo: &Repo, edit: &Edit) -> Outcome {
    let refused = |problems: Vec<String>| {
        format!(
            "nothing was proposed, because the policy has problems:\n- {}\nFix them, then run `preci policy check`.",
            problems.join("\n- ")
        )
    };
    if edit.policy {
        // Your copy, for what only shows on disk, such as a link.
        policy::compile(&repo.root).map_err(refused)?;
        // A proposal can't take a submodule away, and with one there is no release.
        let tree = repo.tree_entries(&edit.base.tip);
        let pointers: Vec<String> = tree
            .map_err(|e| e.to_string())?
            .iter()
            .filter(|e| e.submodule)
            .filter_map(|e| policy::pointer("160000", &e.path))
            .collect();
        if !pointers.is_empty() {
            return Err(refused(pointers));
        }
        let (_, after) = policy_files(repo, edit)?;
        policy::compile_files(&after).map_err(refused)?;
    }
    if let Some(Some(text)) = edit.files.get(CONFIG) {
        let invalid = |why: String| {
            format!("nothing was proposed, because {why}. Fix it, then run `preci propose`.")
        };
        let config = parse_config(text).map_err(|e| invalid(e.to_string()))?;
        // What the policy or the shared checks define is only known after the merge.
        if config.org.is_none() && config.shared.is_none() {
            check_names(&config)
                .map_err(|e| invalid(format!("{CONFIG} is invalid: {}", e.problems.join(" "))))?;
        }
        let conditions = preci_when::problems(&config);
        if !conditions.is_empty() {
            return Err(invalid(format!(
                "{CONFIG} is invalid: {}",
                conditions.join("; ")
            )));
        }
    }
    Ok(())
}

// ---- describing -------------------------------------------------------------

/// The settings of one file, by name, as a person would write them.
#[derive(Default)]
struct Settings {
    file: BTreeMap<String, String>,
    checks: BTreeMap<String, Check>,
}

struct Check {
    command: String,
    fields: BTreeMap<String, String>,
}

/// The list of changes for the pull request and the terminal.
fn describe(repo: &Repo, edit: &Edit) -> String {
    let (before, after) = if edit.policy {
        match policy_files(repo, edit) {
            Ok((before, after)) => (
                PolicySet::from_files(&before).ok().map(|s| of_set(&s)),
                PolicySet::from_files(&after).ok().map(|s| of_set(&s)),
            ),
            Err(_) => (None, None),
        }
    } else {
        let old = show(repo, &edit.base.tip, CONFIG).ok().flatten();
        let new = edit.files.get(CONFIG).cloned().flatten();
        let read = |text: Option<String>| match text {
            Some(text) => of_config(&text),
            None => Some(BTreeMap::new()),
        };
        (read(old), read(new))
    };
    let empty = Settings::default();
    let mut lines = Vec::new();
    for (path, text) in &edit.files {
        lines.push(format!("**{path}**"));
        if text.is_none() {
            lines.push("- the file is removed".to_string());
            continue;
        }
        let (Some(before), Some(after)) = (&before, &after) else {
            lines.push("- changed".to_string());
            continue;
        };
        // A file whose settings preci doesn't know, such as a workflow.
        if !before.contains_key(path) && !after.contains_key(path) {
            lines.push("- changed".to_string());
            continue;
        }
        let changes = differences(
            before.get(path).unwrap_or(&empty),
            after.get(path).unwrap_or(&empty),
        );
        if changes.is_empty() {
            lines.push("- only comments or layout change".to_string());
        }
        lines.extend(changes.into_iter().map(|c| format!("- {c}")));
    }
    lines.join("\n")
}

fn differences(old: &Settings, new: &Settings) -> Vec<String> {
    let mut lines = Vec::new();
    let value = |map: &BTreeMap<String, String>, key: &str| {
        map.get(key).cloned().unwrap_or_else(|| "none".to_string())
    };
    let keys = |a: &BTreeMap<String, String>, b: &BTreeMap<String, String>| {
        a.keys().chain(b.keys()).cloned().collect::<BTreeSet<_>>()
    };
    for key in keys(&old.file, &new.file) {
        let (was, is) = (value(&old.file, &key), value(&new.file, &key));
        if was != is {
            lines.push(format!("{key}: {was} → {is}"));
        }
    }
    let names: BTreeSet<&String> = old.checks.keys().chain(new.checks.keys()).collect();
    for name in names {
        match (old.checks.get(name), new.checks.get(name)) {
            (None, Some(check)) => {
                lines.push(format!("`{name}`: added, runs `{}`", check.command));
                // What decides whether, where and how strictly it runs.
                let telling = |field: &String| {
                    let top = field.split('.').next().unwrap_or_default();
                    ["eval", "host", "when", "where"].contains(&top)
                };
                for (field, value) in check.fields.iter().filter(|(field, _)| telling(field)) {
                    if (field.as_str(), value.as_str()) != ("where", "local") {
                        lines.push(format!("`{name}`: {field} is {value}"));
                    }
                }
            }
            (Some(_), None) => lines.push(format!("`{name}`: removed")),
            (Some(a), Some(b)) => {
                for field in keys(&a.fields, &b.fields) {
                    let (was, is) = (value(&a.fields, &field), value(&b.fields, &field));
                    if was != is {
                        lines.push(format!("`{name}`: {field} {was} → {is}"));
                    }
                }
            }
            (None, None) => {}
        }
    }
    lines
}

/// A value on one line. `None` for what is unset.
fn plain(value: &Value) -> Option<String> {
    let text = match value {
        Value::Null => return None,
        Value::String(s) => s.clone(),
        Value::Array(a) if a.is_empty() => return None,
        Value::Object(o) if o.is_empty() => return None,
        Value::Array(a) if a.iter().all(Value::is_string) => a
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
        other => other.to_string(),
    };
    Some(text.replace(char::is_control, " "))
}

fn set(map: &mut BTreeMap<String, String>, key: &str, value: impl Serialize) {
    if let Some(text) = serde_json::to_value(value).ok().as_ref().and_then(plain) {
        map.insert(key.to_string(), text);
    }
}

/// `value` with its inner settings one by one, such as `eval.budget.usd`, so that a small change
/// doesn't show as two long blocks. Stored amounts of money are millionths of a dollar.
fn flat(map: &mut BTreeMap<String, String>, key: &str, value: &Value) {
    let money = key.contains(".prices.") || key.ends_with(".usd") || key.ends_with(".usd_per_day");
    match value {
        Value::Object(inner) => {
            for (name, value) in inner {
                let name = match name.as_str() {
                    "micro_usd" => "usd",
                    "micro_usd_per_day" => "usd_per_day",
                    other => other,
                };
                flat(map, &format!("{key}.{name}"), value);
            }
        }
        Value::Number(micro) if money => {
            let micro = micro.as_u64().unwrap_or_default();
            let cents = format!("{:06}", micro % 1_000_000);
            let cents = format!("{:0<2}", cents.trim_end_matches('0'));
            map.insert(key.to_string(), format!("${}.{cents}", micro / 1_000_000));
        }
        other => set(map, key, other),
    }
}

fn check_of(def: &CheckDef) -> Check {
    let mut fields = BTreeMap::new();
    if let Ok(Value::Object(object)) = serde_json::to_value(def) {
        for (key, value) in &object {
            match key.as_str() {
                "eval" => flat(&mut fields, key, value),
                "host" => {
                    // Also without labels it is a setting.
                    fields.insert(key.clone(), "set".to_string());
                    flat(&mut fields, key, value);
                }
                _ => set(&mut fields, key, value),
            }
        }
    }
    Check {
        command: def.run.join(" "),
        fields,
    }
}

/// The settings of a `.preci.yml`, under its own path. `None` when it can't be read.
fn of_config(text: &str) -> Option<BTreeMap<String, Settings>> {
    let config = parse_config(text).ok()?;
    let mut settings = Settings::default();
    if let Ok(Value::Object(object)) = serde_json::to_value(&config) {
        for (key, value) in &object {
            if key != "checks" {
                set(&mut settings.file, key, value);
            }
        }
    }
    for (name, def) in &config.checks {
        let mut check = check_of(def);
        // With an org, a check that is left at the default may repeat an optional one of the policy.
        if (config.org.is_some() || config.shared.is_some()) && !config.required_set.contains(name)
        {
            check.fields.remove("required");
        }
        settings.checks.insert(name.clone(), check);
    }
    Some(BTreeMap::from([(CONFIG.to_string(), settings)]))
}

// The policy types are read without `..`, so that a new setting has to be described here too.
fn of_layer(layer: &PolicyLayer) -> Settings {
    let PolicyLayer {
        stage,
        mode,
        guard,
        on_no_resources,
        checks,
        setup,
        setup_inputs,
        hosted,
        protected,
        disabled,
    } = layer;
    let mut settings = Settings::default();
    let file = &mut settings.file;
    set(file, "stage", stage);
    set(file, "mode", mode);
    set(file, "guard", guard);
    set(file, "on_no_resources", on_no_resources);
    set(file, "setup", setup);
    set(file, "setup_inputs", setup_inputs);
    set(file, "hosted", hosted);
    set(file, "protected", protected);
    set(file, "disabled", disabled);
    for (name, check) in checks {
        let mut described = check_of(&check.def);
        set(&mut described.fields, "overridable", &check.overridable);
        settings.checks.insert(name.clone(), described);
    }
    settings
}

/// A team or repo file. Leaving `required` out there keeps what `org.yml` says, so its default is
/// not a setting.
fn of_lower_layer(layer: &PolicyLayer) -> Settings {
    let mut settings = of_layer(layer);
    for (name, check) in &layer.checks {
        if !check.required_set
            && let Some(described) = settings.checks.get_mut(name)
        {
            described.fields.remove("required");
        }
    }
    settings
}

fn of_set(policy: &PolicySet) -> BTreeMap<String, Settings> {
    let PolicySet {
        org,
        teams,
        repos,
        quarantine,
    } = policy;
    let OrgPolicy {
        name,
        layer,
        allow,
        allow_env,
        spot_check_percent,
        fallback_after_minutes,
        runner_rates,
        model_proxy,
    } = org;
    let mut settings = of_layer(layer);
    let file = &mut settings.file;
    set(file, "name", name);
    set(file, "allow", allow);
    set(file, "allow_env", allow_env);
    set(file, "spot_check_percent", spot_check_percent);
    set(file, "fallback_after_minutes", fallback_after_minutes);
    set(file, "runner_rates", runner_rates);
    if let Some(proxy) = model_proxy {
        set(file, "model_proxy", "set");
        if let Ok(value) = serde_json::to_value(proxy) {
            flat(file, "model_proxy", &value);
        }
    }
    let mut all = BTreeMap::from([
        ("org.yml".to_string(), settings),
        ("quarantine.yml".to_string(), of_quarantine(quarantine)),
    ]);
    for (name, team) in teams {
        let mut settings = of_lower_layer(&team.layer);
        set(&mut settings.file, "repos", &team.repos);
        all.insert(format!("teams/{name}.yml"), settings);
    }
    for (name, layer) in repos {
        all.insert(format!("repos/{name}.yml"), of_lower_layer(layer));
    }
    all
}

fn of_quarantine(entries: &[Quarantined]) -> Settings {
    let mut settings = Settings::default();
    for entry in entries {
        let Quarantined {
            repo,
            check,
            test,
            until,
            reason,
        } = entry;
        let key = format!("quarantine of `{test}` in check `{check}` of {repo}");
        let value = format!("may fail until {until} ({reason})");
        let known = settings.file.entry(key.replace(char::is_control, " "));
        // An ended entry may still stand next to its successor.
        known
            .and_modify(|all| *all = format!("{all}, {value}"))
            .or_insert(value.replace(char::is_control, " "));
    }
    settings
}

// ---- the pull request -------------------------------------------------------

/// A detached worktree in the temp folder, removed on drop.
struct Worktree<'a> {
    common_dir: &'a Path,
    /// Holds the worktree, and the folder for its hooks, which stays empty.
    holder: PathBuf,
}

impl<'a> Worktree<'a> {
    fn add(repo: &'a Repo, id: &str, tip: &str) -> Outcome<Self> {
        let holder = std::env::temp_dir().join(format!("preci-propose-{id}"));
        let cannot = |why: String| {
            format!(
                "nothing was proposed, because a temporary copy of the repo could not be made: {why}. Check the free space, then run `preci propose`."
            )
        };
        private_dir(&holder).map_err(|e| cannot(e.to_string()))?;
        let common_dir = &repo.common_dir;
        let worktree = Worktree { common_dir, holder };
        let tree = worktree.tree().display().to_string();
        // Only the index is needed. Checking out every file of a large app would be for nothing.
        let add = [
            "worktree",
            "add",
            "--quiet",
            "--detach",
            "--no-checkout",
            &tree,
            tip,
        ];
        worktree.quiet(&repo.root, &add).map_err(cannot)?;
        worktree
            .quiet(&worktree.tree(), &["read-tree", "HEAD"])
            .map_err(cannot)?;
        Ok(worktree)
    }

    fn tree(&self) -> PathBuf {
        self.holder.join("tree")
    }

    /// git without the user's hooks: they are meant for the user's own work, and preci's
    /// `pre-push` hook would report the proposal as `modified`.
    fn quiet(&self, dir: &Path, args: &[&str]) -> Outcome<String> {
        let hooks = format!("core.hooksPath={}", self.holder.join("hooks").display());
        let mut all = vec!["-c", hooks.as_str()];
        all.extend(args);
        git(dir, &all)
    }

    /// Write the edit into the worktree and commit it, signed off. Returns the commit.
    fn commit(&self, edit: &Edit, title: &str) -> Outcome<String> {
        let tree = self.tree();
        let cannot = |why: String| {
            format!(
                "nothing was proposed, because the change could not be committed: {why}. If git doesn't know who you are, set it with `git config user.email <address>`."
            )
        };
        for (path, text) in &edit.files {
            let target = tree.join(path);
            let written = match text {
                Some(text) => fs::create_dir_all(target.parent().unwrap_or(&tree))
                    .and_then(|()| fs::write(&target, text)),
                None => match fs::remove_file(&target) {
                    Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                },
            };
            written.map_err(|e| cannot(e.to_string()))?;
            self.quiet(&tree, &["update-index", "--add", "--remove", "--", path])
                .map_err(cannot)?;
        }
        self.quiet(
            &tree,
            &["commit", "--quiet", "--no-verify", "-s", "-m", title],
        )
        .map_err(cannot)?;
        git(&tree, &["rev-parse", "HEAD"]).map_err(cannot)
    }
}

impl Drop for Worktree<'_> {
    fn drop(&mut self) {
        // Not `git worktree remove`: on Windows it follows links to folders and empties those.
        let _ = fs::remove_dir_all(self.tree());
        worktree_record::forget(self.common_dir, &self.tree());
        let _ = fs::remove_dir_all(&self.holder);
    }
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

fn open_pr(repo: &Repo, edit: &Edit, route: &Route, title: &str, changes: &str) -> Outcome<String> {
    let root = &repo.root;
    let mut push_to = "origin".to_string();
    let mut owner = None;
    match (&route.branch, &route.name) {
        (Branch::Origin(login), _) => owner = Some(login.clone()),
        (Branch::NewFork, Some(name)) => {
            let fork = fork(repo, name)?;
            push_to = crate::shared::address(&fork, repo);
            owner = Some(owner_of(fork.slug()));
        }
        _ => {}
    }
    let mut random = [0u8; 4];
    getrandom::fill(&mut random).map_err(|e| {
        format!("nothing was proposed, because the system gave no random numbers: {e}. Try again with `preci propose`.")
    })?;
    let id = hex::encode(random);
    let branch = format!("{BRANCH}{id}");
    let worktree = Worktree::add(repo, &id, &edit.base.tip)?;
    let commit = worktree.commit(edit, title)?;
    drop(worktree);

    let target = format!("{commit}:refs/heads/{branch}");
    // GitHub needs a moment to fill a new fork.
    let mut tries = match route.branch {
        Branch::NewFork => 5,
        _ => 1,
    };
    let pushed = loop {
        let push = ["push", "--quiet", "--no-verify", "--no-follow-tags"];
        let pushed = git(root, &[&push[..], &[&push_to, &target]].concat());
        tries -= 1;
        if pushed.is_ok() || tries == 0 {
            break pushed;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    };
    if let Err(why) = pushed {
        let left = remove_branch(root, &push_to, &branch, &commit);
        return Err(format!(
            "nothing was proposed, because `{push_to}` did not take the branch: {why}.{left} Fix that, then run `preci propose`."
        ));
    }

    let body = format!("{changes}\n\nOpened with `preci propose`.");
    let head = match &owner {
        Some(owner) => format!("{owner}:{branch}"),
        None => branch.clone(),
    };
    let mut args = vec![
        "pr",
        "create",
        "--base",
        &edit.base.branch,
        "--head",
        &head,
        "--title",
        title,
        "--body",
        &body,
    ];
    // github.com is what `gh` assumes. Any other host has to be named.
    let slug = route.name.as_ref().map(crate::shared::shown);
    if let Some(slug) = &slug {
        args.extend(["--repo", slug]);
    }
    let said = gh(root, &args).map_err(|why| {
        let left = remove_branch(root, &push_to, &branch, &commit);
        format!("nothing was proposed, because GitHub did not open the pull request: {why}{left} Check your access with `gh auth status`.")
    })?;
    Ok(said.lines().last().unwrap_or_default().trim().to_string())
}

/// Delete the branch this run pushed, if the remote has it. Says so when that fails.
fn remove_branch(root: &Path, remote: &str, branch: &str, commit: &str) -> String {
    let refname = format!("refs/heads/{branch}");
    let listed = git(root, &["ls-remote", remote, &refname]);
    if !listed.is_ok_and(|found| found.starts_with(commit)) {
        return String::new();
    }
    let delete = format!(":{refname}");
    match git(root, &["push", "--quiet", "--no-verify", remote, &delete]) {
        Ok(_) => String::new(),
        Err(_) => format!(
            " The branch `{branch}` is still on `{remote}`; delete it with `git push {remote} --delete {branch}`."
        ),
    }
}

// ---- gh and git -------------------------------------------------------------

fn logged_in(repo: &Repo, github: Option<&str>) -> Outcome {
    let mut args = vec!["auth", "status"];
    if let Some((host, _)) = github.and_then(|name| name.split_once('/')) {
        args.extend(["--hostname", host]);
    }
    gh(&repo.root, &args).map(drop).map_err(|why| {
        format!("the pull request is opened with GitHub's `gh` tool, which is not ready: {why} Nothing was proposed. Log in with `gh auth login`.")
    })
}

/// Run `gh` and return what it printed.
fn gh(dir: &Path, args: &[&str]) -> Outcome<String> {
    let mut cmd = command("gh");
    cmd.current_dir(dir)
        .args(args)
        .env("GH_PROMPT_DISABLED", "1");
    run_command(cmd).map_err(|e| match e {
        RunError::NotFound => {
            "`gh` is not installed. Get it from https://cli.github.com.".to_string()
        }
        RunError::Failed(why) => format!("{}.", why.trim_end_matches('.')),
    })
}

fn git(dir: &Path, args: &[&str]) -> Outcome<String> {
    let mut cmd = command("git");
    cmd.arg("-C")
        .arg(dir)
        .args(NO_UPKEEP)
        .args(PLAIN_OUTPUT)
        .args(args)
        // Don't refresh the user's index on the side, and don't wait for a password.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    run_command(cmd).map_err(|e| match e {
        RunError::NotFound => "`git` is not installed".to_string(),
        RunError::Failed(why) => why.trim_end_matches('.').to_string(),
    })
}

enum RunError {
    NotFound,
    Failed(String),
}

/// Run `cmd` and return its output, without the line break at the end.
fn run_command(mut cmd: std::process::Command) -> Result<String, RunError> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => RunError::NotFound,
            _ => RunError::Failed(e.to_string()),
        })?;
    if out.status.success() {
        let text = String::from_utf8_lossy(&out.stdout);
        return Ok(text.trim_end().to_string());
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
        said.join(" ").replace(char::is_control, " ")
    }))
}
