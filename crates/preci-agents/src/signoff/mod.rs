//! Signoff: tell reviewers that checks passed locally.
//!
//! After a green run in a pushing hook that vouches for the commit ([`why_not`]), and once the push
//! has landed, preci posts the `preci` commit status to GitHub through `gh` ([`post_status`]). It
//! is information and skips nothing. Signoff is honor-system; see [`TRUST_NOTE`].

use preci_core::proc::{Held, Input};
use std::path::Path;

use preci_core::config::Config;
use preci_core::git::{HiddenChange, Repo};
use preci_core::report::{CheckStatus, Compliance, RunReport, SkipReason, name_some};

use crate::process::command_for;
use crate::{Edit, Error, InstallCtx, Part, Result};

/// The honest-trust note.
pub const TRUST_NOTE: &str =
    "signoff is honor-system: it tells reviewers that the pusher says checks passed.";

/// What `preci add signoff` prints.
pub fn add_text() -> String {
    format!(
        "preci signoff posts a `preci` commit status to GitHub after a push whose required checks all passed here (needs the `gh` CLI, logged in). It is information for reviewers and skips nothing.\n\n\
         To have GitHub skip jobs that passed here, run `preci hosted`.\n\n{TRUST_NOTE}\n"
    )
}

/// The signoff integration. Installing it records `signoff.enabled = true` in preci's settings
/// file (see [`crate::settings`]), which the push hooks read, and prints [`add_text`].
pub struct SignoffPart;

impl Part for SignoffPart {
    fn name(&self) -> &'static str {
        "signoff"
    }

    fn describe(&self) -> &'static str {
        "Post a preci commit status to GitHub after a green push."
    }

    fn detect(&self) -> bool {
        true
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        Ok(vec![crate::settings::flag_edit(ctx, "signoff", true)])
    }
}

/// True when at least one check passed, nothing failed or timed out, the guard raised no flags and
/// no shared checks are missing. A run where every check was skipped verified nothing, so it is not
/// green. Not enough for a mark: see [`why_not`].
pub fn is_green(run: &RunReport) -> bool {
    passed_count(run) > 0
        && run.guard.is_empty()
        && run.shared_missing.is_none()
        && !run.changed_during_run.invalidates()
        && !run
            .checks
            .iter()
            .any(|c| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut))
}

/// Number of checks that ran or were served from cache and passed.
fn passed_count(run: &RunReport) -> usize {
    run.checks
        .iter()
        .filter(|c| matches!(c.status, CheckStatus::Passed | CheckStatus::Cached))
        .count()
}

/// Why a run is no reason to mark a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhyNot {
    NotGreen,
    /// Required checks that did not run here, each with the reason: `docs only runs in hosted CI`.
    NotRun(Vec<String>),
    /// Required checks that the run doesn't mention, as after `preci run --only`.
    LeftOut(Vec<String>),
    /// Required checks that the change since the base doesn't need. But no remote has the base, so
    /// nobody may have checked it.
    BaseNotPushed {
        checks: Vec<String>,
        base: String,
        remote: String,
    },
    /// The run used older checks than the default branch has, for example because newer ones wait
    /// for a person.
    Older,
    /// The run checked other files than those of the commit, or it doesn't say which.
    OtherFiles,
    /// These files of the commit are not on the disk, as in a sparse checkout.
    NotHere(Vec<String>),
    /// These files are edited, and git was told not to look at them.
    Hidden(Vec<String>),
}

impl WhyNot {
    /// One line for human output. `None` for a run that says itself what is wrong.
    pub fn note(&self) -> Option<String> {
        match self {
            WhyNot::NotGreen => None,
            WhyNot::NotRun(checks) => {
                let (whose, them) = match checks.len() {
                    1 => ("its job", "it"),
                    _ => ("their jobs", "them"),
                };
                // They run nowhere else.
                let hosted = match checks.iter().any(|c| c.ends_with(ONLY_HOSTED)) {
                    true => format!(", so hosted CI is still needed for {them}"),
                    false => String::new(),
                };
                Some(format!(
                    "preci: not marked: {}{hosted}. Give {whose} no skip and set `required: false` for {them}, or let {them} run here. To see every check, run `preci status`.",
                    name_some(checks)
                ))
            }
            WhyNot::LeftOut(checks) => Some(format!(
                "preci: not marked: the latest run left out {}. Run `preci run`, then push again.",
                name_some(checks)
            )),
            WhyNot::BaseNotPushed {
                checks,
                base,
                remote,
            } => Some(format!(
                "preci: not marked: {} skipped because the change since `{base}` doesn't need {}, but no remote has `{base}`, so it may never have been checked. Push it first with `git push {remote} {base}`, or run `git fetch` if it is there already. Then push again.",
                were(checks),
                them(checks)
            )),
            WhyNot::NotHere(files) => Some(format!(
                "preci: not marked: some files of the commit are not on this computer, so the checks ran without them: {}. Hosted CI checks the commit. To get them, run `git sparse-checkout disable`.",
                name_some(files)
            )),
            WhyNot::Hidden(files) => Some(format!(
                "preci: not marked: git was told not to look at {}, and the content is not that of the commit. Run `git update-index --no-skip-worktree {file}` and `git update-index --no-assume-unchanged {file}`, then `git status`.",
                name_some(files),
                file = files.first().map_or("<file>", String::as_str)
            )),
            WhyNot::Older => Some(
                "preci: not marked: the run used older checks than the default branch has now. If newer ones wait, a person has to approve them with `preci approve policy`. Then run `preci run` and push again."
                    .to_string(),
            ),
            WhyNot::OtherFiles => Some(
                "preci: not marked: the checks ran with other files than those of this commit. Commit or remove what is left over (`git status`), then run `preci run`."
                    .to_string(),
            ),
        }
    }
}

const ONLY_HOSTED: &str = "only runs in hosted CI";

/// Why a check that is in the run gives no answer about the change. `None` when it does, or when the
/// change doesn't need it. Every reason is named, so that a new one has to be decided on here.
fn not_run(status: CheckStatus) -> Option<&'static str> {
    match status {
        CheckStatus::Passed | CheckStatus::Cached => None,
        CheckStatus::Skipped(SkipReason::PathsUnaffected | SkipReason::Condition) => None,
        CheckStatus::Failed | CheckStatus::TimedOut => Some("did not pass"),
        CheckStatus::Skipped(SkipReason::RemoteOnly) => Some(ONLY_HOSTED),
        CheckStatus::Skipped(SkipReason::OsMismatch) => Some("is not for this operating system"),
        CheckStatus::Skipped(SkipReason::DependencyFailed) => {
            Some("did not run because a check it depends on failed")
        }
    }
}

/// Whether `run` is a reason to mark `commit` as checked: `None` when it is. The rule for
/// the commit status.
///
/// Each required check of `config` has to have passed (now
/// or before, from the cache) or not be needed for this change, and the run has to be about exactly
/// the files of the commit.
pub fn why_not(
    repo: &Repo,
    run: &RunReport,
    config: &Config,
    commit: &str,
) -> Result<Option<WhyNot>> {
    if !is_green(run) {
        return Ok(Some(WhyNot::NotGreen));
    }
    if run.compliance == Compliance::Stale {
        return Ok(Some(WhyNot::Older));
    }
    let required = |name: &str| config.checks.get(name).is_none_or(|def| def.required);
    let in_run = run
        .checks
        .iter()
        .filter_map(|c| Some((c.name.as_str(), not_run(c.status)?)));
    let off = run
        .off
        .iter()
        .map(|off| (off.name.as_str(), "is turned off"));
    let known = |name: &String| {
        run.checks.iter().any(|c| c.name == *name) || run.off.iter().any(|off| off.name == *name)
    };
    let left_out: Vec<String> = config
        .checks
        .keys()
        .filter(|name| required(name) && !known(name))
        .cloned()
        .collect();
    if !left_out.is_empty() {
        return Ok(Some(WhyNot::LeftOut(left_out)));
    }
    let missing: Vec<String> = in_run
        .chain(off)
        .filter(|(name, _)| required(name))
        .map(|(name, why)| format!("{name} {why}"))
        .collect();
    if !missing.is_empty() {
        return Ok(Some(WhyNot::NotRun(missing)));
    }
    if !run.base_pushed {
        // Every reason that depends on what changed since the base.
        let unneeded = |status| {
            matches!(
                status,
                CheckStatus::Skipped(SkipReason::PathsUnaffected | SkipReason::Condition)
            )
        };
        let checks: Vec<String> = run
            .checks
            .iter()
            .filter(|c| unneeded(c.status) && required(&c.name))
            .map(|c| c.name.clone())
            .collect();
        if !checks.is_empty() {
            let base = repo.default_branch().map_err(failed)?;
            return Ok(Some(WhyNot::BaseNotPushed {
                checks,
                base: base.unwrap_or_else(|| "main".into()),
                remote: default_push_remote(repo),
            }));
        }
    }
    other_files(repo, run, commit)
}

/// Whether `run` checked other files than those of `commit`: `None` when they are the same.
pub fn other_files(repo: &Repo, run: &RunReport, commit: &str) -> Result<Option<WhyNot>> {
    let files = tree_of(repo, commit)?;
    if files.is_some() && run.tree == files {
        return Ok(None);
    }
    let (not_here, hidden): (Vec<_>, Vec<_>) = repo
        .hidden_changes()
        .map_err(failed)?
        .into_iter()
        .partition(|file| file.not_here);
    let names = |files: Vec<HiddenChange>| files.into_iter().map(|f| f.path).collect::<Vec<_>>();
    Ok(Some(if !hidden.is_empty() {
        WhyNot::Hidden(names(hidden))
    } else if !not_here.is_empty() {
        WhyNot::NotHere(names(not_here))
    } else {
        WhyNot::OtherFiles
    }))
}

fn tree_of(repo: &Repo, rev: &str) -> Result<Option<String>> {
    repo.tree_of(rev).map_err(failed)
}

fn failed(e: preci_core::git::GitError) -> Error {
    Error::CommandFailed {
        command: "git".into(),
        detail: e.to_string(),
    }
}

/// What to say when `files` are not in the commit that is pushed.
pub fn not_committed_note(files: &[String]) -> String {
    format!(
        "preci: not marked: {} not in the commit, but the checks saw {}. Commit, remove or ignore {}, then run `git push`.",
        are(files),
        them(files),
        them(files)
    )
}

/// `a.txt is`, `a.txt, b.txt are`.
fn are(files: &[String]) -> String {
    let verb = if files.len() == 1 { "is" } else { "are" };
    format!("{} {verb}", name_some(files))
}

/// `src was`, `src, docs were`.
fn were(checks: &[String]) -> String {
    let verb = if checks.len() == 1 { "was" } else { "were" };
    format!("{} {verb}", name_some(checks))
}

fn them(files: &[String]) -> &'static str {
    if files.len() == 1 { "it" } else { "them" }
}

fn git(repo: &Repo, args: &[&str]) -> Result<String> {
    let failed = |detail: String| Error::CommandFailed {
        command: format!("git {}", args.join(" ")),
        detail,
    };
    let out = repo
        .command()
        .args(args)
        .env("LC_ALL", "C")
        .held_output(Input::Nothing)
        .map_err(|e| failed(e.to_string()))?;
    if !out.status.success() {
        return Err(failed(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether `rev` is on a branch of a remote, as far as this clone knows.
pub fn is_pushed(repo: &Repo, rev: &str) -> Result<bool> {
    let args = [
        "for-each-ref",
        "--count=1",
        "--contains",
        rev,
        "refs/remotes",
    ];
    Ok(!git(repo, &args)?.trim().is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusOutcome {
    Posted,
    SkippedNotVouched(WhyNot),
    SkippedNotGithub,
}

impl StatusOutcome {
    pub fn note(&self) -> Option<String> {
        let text = match self {
            StatusOutcome::Posted => return None,
            StatusOutcome::SkippedNotVouched(WhyNot::NotGreen) => {
                "preci: not marked: the run was not green. To see why, run `preci digest`."
            }
            StatusOutcome::SkippedNotVouched(why) => return why.note(),
            StatusOutcome::SkippedNotGithub => {
                "preci: commit status skipped: the push remote is not on GitHub."
            }
        };
        Some(text.to_string())
    }
}

/// The first 10 characters of a commit name (never panics, whatever the text holds).
pub fn short_sha(sha: &str) -> &str {
    let end = sha.char_indices().nth(10).map_or(sha.len(), |(i, _)| i);
    &sha[..end]
}

/// `(owner, repo)` from a GitHub remote URL in https, scp-like ssh or `ssh://` form.
pub fn parse_github_remote(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let path = if let Some(rest) = url.strip_prefix("git@github.com:") {
        rest
    } else {
        let rest = url.split_once("://")?.1;
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        let host = host.split(':').next()?;
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    if owner.is_empty() || name.is_empty() || parts.next().is_some() {
        return None;
    }
    Some((owner.to_string(), name.to_string()))
}

/// The remote a plain `git push` from the current branch goes to: the remote part of
/// `@{push}`, falling back to `origin`.
pub fn default_push_remote(repo: &Repo) -> String {
    git(repo, &["rev-parse", "--abbrev-ref", "@{push}"])
        .ok()
        .and_then(|r| {
            r.trim()
                .split_once('/')
                .map(|(remote, _)| remote.to_string())
        })
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "origin".to_string())
}

/// The URL pushes to `remote` go to.
fn push_remote_url(repo: &Repo, remote: &str) -> Option<String> {
    let url = git(repo, &["remote", "get-url", "--push", remote]).ok()?;
    Some(url.trim().to_string())
}

/// Post the `preci` commit status for `sha` to the GitHub repo behind `remote` with `gh api`.
pub fn post_status(
    repo: &Repo,
    remote: &str,
    sha: &str,
    run: &RunReport,
    config: &Config,
) -> Result<StatusOutcome> {
    post_status_via(repo, remote, sha, run, config, "gh")
}

/// [`post_status`] with the `gh` program given, so tests can point it at a stub.
pub fn post_status_via(
    repo: &Repo,
    remote: &str,
    sha: &str,
    run: &RunReport,
    config: &Config,
    gh: &str,
) -> Result<StatusOutcome> {
    if let Some(why) = why_not(repo, run, config, sha)? {
        return Ok(StatusOutcome::SkippedNotVouched(why));
    }
    let Some((owner, name)) = test_github_repo().or_else(|| {
        push_remote_url(repo, remote)
            .as_deref()
            .and_then(parse_github_remote)
    }) else {
        return Ok(StatusOutcome::SkippedNotGithub);
    };
    let argv = vec![
        "api".to_string(),
        format!("repos/{owner}/{name}/statuses/{sha}"),
        "-f".into(),
        "state=success".into(),
        "-f".into(),
        "context=preci".into(),
        "-f".into(),
        format!(
            "description={} passed locally",
            preci_core::report::count_of(passed_count(run), "check")
        ),
    ];
    run_gh(gh, &argv, &repo.root, sha)?;
    Ok(StatusOutcome::Posted)
}

/// Test hook (debug builds only, R7): `PRECI_TEST_GITHUB_REPO=owner/repo` stands in for the
/// GitHub repo behind the push remote, so a test can use a local bare repository as the remote.
#[cfg(debug_assertions)]
fn test_github_repo() -> Option<(String, String)> {
    let v = std::env::var("PRECI_TEST_GITHUB_REPO").ok()?;
    let (owner, name) = v.split_once('/')?;
    Some((owner.to_string(), name.to_string()))
}

#[cfg(not(debug_assertions))]
fn test_github_repo() -> Option<(String, String)> {
    None
}

fn run_gh(gh: &str, argv: &[String], cwd: &Path, sha: &str) -> Result<()> {
    let display = format!("{gh} {}", argv.join(" "));
    let mut command = command_for(gh, argv).map_err(|detail| Error::CommandFailed {
        command: display.clone(),
        detail,
    })?;
    let out = command
        .current_dir(cwd)
        .held_output(Input::Nothing)
        .map_err(|e| Error::CommandFailed {
            command: display.clone(),
            detail: format!(
                "{e}. Install the GitHub CLI from https://cli.github.com, run `gh auth login`, then push again"
            ),
        })?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let next = if stderr.contains("422")
        || stderr.contains("No commit found")
        || stderr.contains("Unprocessable")
    {
        format!(
            "GitHub does not have commit {} yet. Push it first with `git push`, then run `preci signoff --post`",
            short_sha(sha)
        )
    } else if stderr.contains("auth") || stderr.contains("401") || stderr.contains("403") {
        "gh is not signed in or may not write statuses here. Run `gh auth login`".to_string()
    } else {
        "Run that command yourself to see why, then run `preci signoff --post`".to_string()
    };
    Err(Error::CommandFailed {
        command: display,
        detail: format!("{} {stderr}. {next}", out.status),
    })
}
