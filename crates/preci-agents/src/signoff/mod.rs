//! Signoff: tell reviewers that checks passed locally.
//!
//! After a green run in a pushing hook, preci can
//! 1. add a `Preci-Verified: <run id> <tree id>` trailer to HEAD ([`maybe_add_trailer`]), only when
//!    the run vouches for it ([`why_not`]), HEAD is not yet on any remote and the working tree is
//!    clean, and
//! 2. after the push, post the `preci` commit status to GitHub through `gh`
//!    ([`post_status`]).
//!
//! The tree id tells a mark from an old one that an amend or a rebase carried along ([`mark_of`]).
//! The hook handlers call these two functions after a green pushing run. Signoff is
//! honor-system; see [`TRUST_NOTE`].

use std::path::Path;
use std::process::Stdio;

use preci_core::config::Config;
use preci_core::git::{HiddenChange, Repo};
use preci_core::report::{CheckStatus, Compliance, RunReport, SkipReason, name_some};

use crate::process::command_for;
use crate::{Edit, Error, InstallCtx, Part, Result};

/// The snippet `preci add signoff` prints.
const SNIPPET: &str = include_str!("workflow_snippet.yml");

/// The honest-trust note printed next to the snippet.
pub const TRUST_NOTE: &str =
    "signoff is honor-system: it tells reviewers that the pusher says checks passed.";

/// The trailer key preci writes.
pub const TRAILER_KEY: &str = "Preci-Verified";

/// The GitHub workflow snippet that skips CI for commits carrying the trailer.
pub fn workflow_snippet() -> &'static str {
    SNIPPET
}

/// What `preci add signoff` prints: what it does, the snippet and the trust note.
pub fn add_text() -> String {
    format!(
        "preci signoff adds a `{TRAILER_KEY}: <run id> <tree id>` trailer to your last unpushed commit after a green run of all required checks, \
         and posts a `preci` commit status to GitHub after the push (needs the `gh` CLI, logged in).\n\n\
         To skip your CI for those commits, add this to your GitHub workflow:\n\n{SNIPPET}\n{TRUST_NOTE}\n"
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
        "Add a Preci-Verified trailer to unpushed commits and post a preci commit status after a green push."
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
                // The mark would make hosted CI skip the only place where they run.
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
        CheckStatus::Skipped(SkipReason::NotApproved) => Some("waits for a person's approval"),
    }
}

/// Whether `run` is a reason to mark `commit` as checked: `None` when it is. The one rule for the
/// trailer, the commit status and the git hook.
///
/// The hosted jobs skip a marked commit, so each required check of `config` has to have passed (now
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
    // Nobody here has looked at that one, so nobody can say that it isn't needed.
    let waits = |name: &str| run.waiting().any(|c| c.name == name);
    let missing: Vec<String> = in_run
        .chain(off)
        .filter(|(name, _)| required(name) || waits(name))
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrailerOutcome {
    Added,
    SkippedNotGreen,
    /// Required checks did not run, or the run is about other files.
    SkippedNotVouched(WhyNot),
    SkippedAlreadyPushed,
    /// Files that are not committed, also new ones.
    SkippedDirtyTree(Vec<String>),
    SkippedAlreadyPresent,
    /// The run checked a different commit than HEAD, so the trailer would vouch for code the
    /// run never saw.
    SkippedCommitMismatch,
    /// A rebase, merge or cherry-pick is in progress; amending would corrupt it.
    SkippedInProgress,
    /// git has no author identity, so it cannot amend.
    SkippedNoIdentity,
    /// The run vouches for the commit, but an amend would break something.
    SkippedTied(Tied),
}

impl TrailerOutcome {
    /// One line for human output; `None` when the commit has the trailer, and when the run itself
    /// says what is wrong.
    pub fn note(&self) -> Option<String> {
        let text = match self {
            TrailerOutcome::Added | TrailerOutcome::SkippedAlreadyPresent => return None,
            TrailerOutcome::SkippedNotGreen => {
                "preci: not marked: the run was not green. To see why, run `preci digest`."
            }
            TrailerOutcome::SkippedNotVouched(why) => return why.note(),
            TrailerOutcome::SkippedAlreadyPushed => {
                "preci: not marked: this commit is already on a remote."
            }
            TrailerOutcome::SkippedDirtyTree(files) => {
                return Some(format!(
                    "preci: not marked: {} not in the commit, but the checks saw {}. Commit, remove or ignore {}, then run `git push`.",
                    are(files),
                    them(files),
                    them(files)
                ));
            }
            TrailerOutcome::SkippedCommitMismatch => {
                "preci: not marked: the run checked a different commit than HEAD. Run `preci run` again."
            }
            TrailerOutcome::SkippedInProgress => {
                "preci: not marked: a rebase or merge is in progress. Finish it, then run `preci run`."
            }
            TrailerOutcome::SkippedTied(tied) => {
                return Some(format!(
                    "preci: the commit got no `{TRAILER_KEY}` line, because {}. Hosted CI checks it.",
                    tied.why()
                ));
            }
            TrailerOutcome::SkippedNoIdentity => {
                "preci: not marked: git does not know who you are, so it cannot amend the commit. Run `git config --global user.email you@example.com`."
            }
        };
        Some(text.to_string())
    }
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
    git_with(repo, args, None)
}

/// git with `stdin`, if there is any.
fn git_with(repo: &Repo, args: &[&str], stdin: Option<&str>) -> Result<String> {
    use std::io::Write;
    let failed = |detail: String| Error::CommandFailed {
        command: format!("git {}", args.join(" ")),
        detail,
    };
    let mut cmd = repo.command();
    cmd.args(args)
        .env("LC_ALL", "C")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| failed(e.to_string()))?;
    // git reads all of a commit message before it prints anything.
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let _ = pipe.write_all(text.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| failed(e.to_string()))?;
    if !out.status.success() {
        return Err(failed(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// True while a rebase, merge or cherry-pick is underway in this repo.
fn operation_in_progress(repo: &Repo) -> Result<bool> {
    let dir = git(repo, &["rev-parse", "--absolute-git-dir"])?;
    let dir = Path::new(dir.trim());
    Ok([
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
    ]
    .iter()
    .any(|name| dir.join(name).exists()))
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

/// What an amend of HEAD would break.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tied {
    /// This tag names HEAD, and would stay on the old commit.
    Tag(String),
    /// HEAD has a signature, and git isn't told to sign the new commit.
    Signed,
    /// The push names HEAD by something that doesn't move with it, such as its id.
    Named,
}

impl Tied {
    fn why(&self) -> String {
        match self {
            Tied::Tag(tag) => format!("the tag `{tag}` would stay on the old commit"),
            Tied::Signed => "it is signed, and git would not sign it again".into(),
            Tied::Named => "the push doesn't name it as `HEAD` or by its branch".into(),
        }
    }

    /// How to get an old mark off all the same.
    fn how(&self) -> String {
        let next = match self {
            Tied::Tag(tag) => {
                format!("Run `preci signoff --clear`, then `git tag -f {tag}`, then push again")
            }
            Tied::Signed => {
                "To have git sign it again, run `git config commit.gpgsign true`, then push again"
                    .into()
            }
            Tied::Named => "Push it by the name of its branch: `git push origin HEAD`".into(),
        };
        format!(
            "preci leaves the commit alone, because {}. {next}",
            self.why()
        )
    }
}

/// `sources`: how the push names what it sends, see [`crate::claude::TriggerMatch::sources`].
fn tied(repo: &Repo, sources: &[String]) -> Result<Option<Tied>> {
    let branch = repo.current_branch().map_err(failed)?;
    let moves = |name: &String| {
        matches!(name.as_str(), "HEAD" | "@")
            || branch
                .as_deref()
                .is_some_and(|b| name == b || name.strip_prefix("refs/heads/") == Some(b))
    };
    if !sources.iter().all(moves) {
        return Ok(Some(Tied::Named));
    }
    let args = [
        "for-each-ref",
        "--count=1",
        "--points-at=HEAD",
        "--format=%(refname:short)",
        "refs/tags",
    ];
    let tag = git(repo, &args)?.trim().to_string();
    if !tag.is_empty() {
        return Ok(Some(Tied::Tag(tag)));
    }
    Ok((is_signed(repo)? && !signs_commits(repo)).then_some(Tied::Signed))
}

fn is_signed(repo: &Repo) -> Result<bool> {
    let commit = git(repo, &["cat-file", "commit", "HEAD"])?;
    let mut head = commit.lines().take_while(|line| !line.is_empty());
    Ok(head.any(|line| line.starts_with("gpgsig")))
}

fn signs_commits(repo: &Repo) -> bool {
    git(repo, &["config", "--type=bool", "--get", "commit.gpgSign"])
        .is_ok_and(|set| set.trim() == "true")
}

/// What the message of a commit says about its checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    None,
    /// A mark with the id of the files that the commit has.
    Current,
    /// A mark that is about other files, or that doesn't say about which. An amend, a rebase, a
    /// squash, a cherry-pick and `git commit -C` keep the message and change the files.
    Old,
}

/// Whether the whole line is a mark: `Preci-Verified: <run id> [<tree id>]`. Text about one is not.
/// GitHub's `contains` ignores the case and finds it anywhere, so where it stands doesn't matter: a
/// squash indents the messages it takes along, and other text can follow.
fn is_mark(line: &str) -> bool {
    let hex = |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit());
    let Some((key, value)) = line.split_once(':') else {
        return false;
    };
    let mut ids = value.split_whitespace();
    key.trim().eq_ignore_ascii_case(TRAILER_KEY)
        && ids
            .next()
            .and_then(|run| run.strip_prefix("r_"))
            .is_some_and(hex)
        && ids.next().is_none_or(hex)
        && ids.next().is_none()
}

fn message_of(repo: &Repo, rev: &str) -> Result<String> {
    git(repo, &["log", "-1", "--format=%B", rev, "--"])
}

pub fn mark_of(repo: &Repo, rev: &str) -> Result<Mark> {
    let message = message_of(repo, rev)?;
    let mut marks = message.lines().filter(|line| is_mark(line)).peekable();
    if marks.peek().is_none() {
        return Ok(Mark::None);
    }
    let Some(files) = tree_of(repo, rev)? else {
        return Ok(Mark::Old);
    };
    // One current mark is enough: next to it, an old one changes nothing.
    let current = marks.any(|line| line.split_whitespace().any(|word| word == files));
    Ok(if current { Mark::Current } else { Mark::Old })
}

/// The run that a commit says it was checked by, when hosted jobs skip the commit for that. `None`
/// when they don't, and an empty id when the message names no run for these files. The condition is
/// the one in `workflow_snippet.yml`, so it also holds for text that is no whole mark. A mark for
/// other files counts too: workflows from before the snippet had the tree id skip for any mark.
pub fn claimed_run(message: &str, files: &str) -> Option<String> {
    let old = message.lines().any(is_mark).then(String::new);
    let low = message.to_ascii_lowercase();
    let key = format!("{}:", TRAILER_KEY.to_ascii_lowercase());
    if files.is_empty() || !low.contains(&key) || !low.contains(&files.to_ascii_lowercase()) {
        return old;
    }
    let id = message
        .lines()
        .filter(|line| is_mark(line) && line.contains(files))
        .flat_map(str::split_whitespace)
        .find(|word| word.starts_with("r_") && word.len() <= 40);
    Some(id.unwrap_or_default().to_string())
}

/// [`claimed_run`] for a commit of this clone.
pub fn marked_run(repo: &Repo, rev: &str) -> Result<Option<String>> {
    let files = tree_of(repo, rev)?.unwrap_or_default();
    Ok(claimed_run(&message_of(repo, rev)?, &files))
}

/// The local branches whose last commit has a mark, current or old. One question to git, however many
/// branches there are.
pub fn marked_branches(repo: &Repo) -> Result<Vec<String>> {
    let format = "--format=%(refname:lstrip=2)%00%(contents)%00";
    let listed = git(repo, &["for-each-ref", format, "refs/heads"])?;
    let mut fields = listed.split('\0');
    let mut branches = Vec::new();
    while let (Some(name), Some(message)) = (fields.next(), fields.next()) {
        if message.lines().any(is_mark) {
            branches.push(name.trim_start().to_string());
        }
    }
    Ok(branches)
}

/// Give HEAD a message without old marks, and with `mark` if there is one. Its files, the index and
/// the working tree stay as they are: `--only` leaves out what is staged.
fn write_message(repo: &Repo, mark: Option<&str>) -> Result<()> {
    let message = message_of(repo, "HEAD")?;
    let kept: Vec<&str> = message.lines().filter(|line| !is_mark(line)).collect();
    let text = format!("{}\n", kept.join("\n").trim_end());
    let mut args = vec![
        "-c",
        "i18n.commitEncoding=UTF-8",
        "commit",
        "--quiet",
        "--amend",
        "--only",
        "--allow-empty",
        "--allow-empty-message",
        "--no-verify",
        "--cleanup=verbatim",
        "--file=-",
    ];
    if let Some(mark) = mark {
        args.extend(["--trailer", mark]);
    }
    git_with(repo, &args, Some(&text)).map(drop)
}

/// Whether git refused because it doesn't know who commits.
fn no_identity(e: &Error) -> bool {
    matches!(e, Error::CommandFailed { detail, .. }
        if detail.contains("identity unknown")
            || detail.contains("unable to auto-detect")
            || detail.contains("empty ident"))
}

/// Add `Preci-Verified: <run id> <tree id>` to HEAD with `git commit --amend`, but only for a run
/// that vouches for this exact commit (see [`why_not`]), when HEAD is on no remote branch, nothing
/// is left uncommitted, no rebase or merge is in progress and the amend breaks nothing ([`Tied`]).
/// An old mark is replaced. Anything else is skipped and reported in the returned outcome.
/// `sources` is how the push names what it sends; empty when it names nothing.
///
/// This rewrites HEAD, so it must run **before** `git push` starts (from the agent's
/// pre-push step, for example the `PreToolUse` hook on a push command), never from a git
/// `pre-push` hook: by then git has already decided which commit to send.
pub fn maybe_add_trailer(
    repo: &Repo,
    run: &RunReport,
    config: &Config,
    sources: &[String],
) -> Result<TrailerOutcome> {
    if !is_green(run) {
        return Ok(TrailerOutcome::SkippedNotGreen);
    }
    if operation_in_progress(repo)? {
        return Ok(TrailerOutcome::SkippedInProgress);
    }
    if git(repo, &["rev-parse", "HEAD"])?.trim() != run.commit {
        return Ok(TrailerOutcome::SkippedCommitMismatch);
    }
    if is_pushed(repo, "HEAD")? {
        return Ok(TrailerOutcome::SkippedAlreadyPushed);
    }
    let why = why_not(repo, run, config, "HEAD")?;
    if let Some(why @ (WhyNot::NotGreen | WhyNot::NotRun(_) | WhyNot::LeftOut(_))) = why {
        return Ok(TrailerOutcome::SkippedNotVouched(why));
    }
    let left = repo.not_committed().map_err(failed)?;
    if !left.is_empty() {
        return Ok(TrailerOutcome::SkippedDirtyTree(left));
    }
    if let Some(why) = why {
        return Ok(TrailerOutcome::SkippedNotVouched(why));
    }
    if mark_of(repo, "HEAD")? == Mark::Current {
        return Ok(TrailerOutcome::SkippedAlreadyPresent);
    }
    if let Some(tied) = tied(repo, sources)? {
        return Ok(TrailerOutcome::SkippedTied(tied));
    }
    let files = run.tree.as_deref().unwrap_or_default();
    let mark = format!("{TRAILER_KEY}: {} {files}", run.id.0);
    match write_message(repo, Some(&mark)) {
        Ok(()) => Ok(TrailerOutcome::Added),
        Err(e) if no_identity(&e) => Ok(TrailerOutcome::SkippedNoIdentity),
        Err(e) => Err(e),
    }
}

/// What became of a mark on HEAD that has to go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OffOutcome {
    Off,
    /// Hosted CI has seen the commit already.
    Pushed,
    /// HEAD still has it: why, and what to do.
    Stuck(String),
}

/// Take every mark off the message of HEAD, under the same conditions as adding one. `asked` is for
/// a person who asks for it, with files that are not committed (they are not touched) or a tag.
pub fn take_mark_off(repo: &Repo, sources: &[String], asked: bool) -> Result<OffOutcome> {
    let stuck = |text: String| Ok(OffOutcome::Stuck(text));
    if operation_in_progress(repo)? {
        return stuck("Finish the rebase or merge that is in progress, then run `git push`".into());
    }
    if is_pushed(repo, "HEAD")? {
        return Ok(OffOutcome::Pushed);
    }
    let left = repo.not_committed().map_err(failed)?;
    if !left.is_empty() && !asked {
        return stuck(format!(
            "preci leaves the commit alone because {} not committed. To take the mark off, run `preci signoff --clear`, then `git push`",
            are(&left)
        ));
    }
    match tied(repo, sources)? {
        Some(Tied::Tag(_)) if asked => {}
        Some(tied) => return stuck(tied.how()),
        None => {}
    }
    match write_message(repo, None) {
        Ok(()) => Ok(OffOutcome::Off),
        Err(e) if no_identity(&e) => stuck(
            "git does not know who you are, so it cannot amend the commit. Run `git config --global user.email you@example.com`, then `git push`"
                .into(),
        ),
        Err(e) => Err(e),
    }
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
        .output()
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
