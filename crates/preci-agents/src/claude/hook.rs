//! What the Claude Code hooks decide. The pipeline itself is behind [`HookBackend`], so this
//! crate needs no dependency on `preci-cli`.
//!
//! A push goes ahead only for a reason that preci knows, see [`Goes`] and [`may_push`]. An error, a
//! panic or a timeout is none. In every other hook, preci's own problems never block the agent.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use preci_core::config::{Mode, Trigger};
use serde::Deserialize;

pub use super::command_match::Sends;
use super::command_match::{Shell, TriggerMatch, find_in_either, find_trigger};

/// Printed (on stderr, exit 0) whenever preci itself breaks in a hook that decides about no push.
pub const FAIL_OPEN_MESSAGE: &str = "preci: internal error, not blocking (see preci doctor)";

/// The tool of an agent that doesn't say whether it runs PowerShell or bash. See
/// [`super::find_in_either`].
pub const EITHER_SHELL: &str = "PowerShell or bash";

/// The name for the shell tool of an agent that calls every shell the same. On Windows the
/// default is PowerShell, but several of them can start bash as well.
pub(crate) const ANY_SHELL: &str = if cfg!(windows) { EITHER_SHELL } else { "Bash" };

/// How long the checks of a blocking hook may run before preci stops them. Checks that are done by
/// then count. For the others the push goes ahead, and the agent reads that they were not checked.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(25 * 60);

/// Outer limit for the whole hook: the run limit plus time to clean up. It only matters when
/// something other than the checks hangs.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(25 * 60 + 60);

/// What a hook process does: exit code and what it prints.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HookResponse {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// Why preci failed open, for `hook-errors.log`. `None` for a normal outcome.
    pub cause: Option<String>,
}

impl HookResponse {
    pub fn pass() -> HookResponse {
        HookResponse::default()
    }

    /// Exit 2: Claude Code blocks the action and shows `message` (stderr) to the agent.
    pub fn block(message: String) -> HookResponse {
        HookResponse {
            exit_code: 2,
            stdout: String::new(),
            stderr: message,
            cause: None,
        }
    }

    /// Let the agent go on, saying so, and remember `cause` for the error log.
    pub fn fail_open(cause: impl Into<String>) -> HookResponse {
        HookResponse {
            exit_code: 0,
            stdout: String::new(),
            stderr: format!("{FAIL_OPEN_MESSAGE}\n"),
            cause: Some(cause.into()),
        }
    }

    /// The reason in an answer that says no on stdout, in the words of any of the agents. One that
    /// says it with its exit code has none here.
    pub fn refusal(&self) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(&self.stdout).ok()?;
        let nested = &v["hookSpecificOutput"];
        [
            (&v, "decision", "reason"),
            (&v, "permission", "agent_message"),
            (&v, "permissionDecision", "permissionDecisionReason"),
            (nested, "permissionDecision", "permissionDecisionReason"),
        ]
        .into_iter()
        .find(|(v, answer, _)| matches!(v[answer].as_str(), Some("deny" | "block")))
        .map(|(v, _, reason)| v[reason].as_str().unwrap_or_default().to_string())
    }

    /// Put `text`, which ends with a new line, in front of what the agent gets to read.
    pub fn say_first(&mut self, text: &str) {
        if self.exit_code != 0 {
            self.stderr.insert_str(0, text);
            return;
        }
        let said = serde_json::from_str::<serde_json::Value>(&self.stdout)
            .ok()
            .and_then(|v| {
                let told = v.pointer("/hookSpecificOutput/additionalContext")?;
                Some(told.as_str()?.to_string())
            });
        let said = said.unwrap_or_default();
        let all = match said.starts_with(NOTHING_CHECKED) {
            // Nobody may have to look for this one.
            true => format!("{}\n{text}", said.trim_end()),
            false => format!("{text}{said}"),
        };
        self.stdout = HookResponse::context("PreToolUse", &all).stdout;
    }

    /// Exit 0 with extra context for the agent (PreToolUse `additionalContext`).
    pub fn context(event: &str, text: &str) -> HookResponse {
        let body = serde_json::json!({
            "hookSpecificOutput": {"hookEventName": event, "additionalContext": text}
        });
        HookResponse {
            exit_code: 0,
            stdout: format!("{body}\n"),
            stderr: String::new(),
            cause: None,
        }
    }
}

/// The result of a finished run, as the hook needs it.
#[derive(Debug, Clone)]
pub struct RunSummary {
    /// 0 pass; anything else is a failure.
    pub exit_code: i32,
    /// The agent digest.
    pub digest: String,
    /// True when the run passed with guard warnings: the push goes ahead, and the digest is shown.
    pub warned: bool,
    /// The run is no pass, but only because this computer lacked memory, disk space or time for a
    /// check.
    /// The push goes ahead, and the digest says that it was not checked.
    pub unchecked: bool,
}

impl RunSummary {
    /// Whether this result stops the push.
    pub fn holds(&self, mode: Mode) -> bool {
        !self.unchecked && holds_push(mode, self.exit_code)
    }

    /// Add to a run that lets the push go what it saw and the push doesn't send.
    pub fn leave_out(&mut self, left: LeftOut) {
        // Nobody has to read a digest that only says that all is well.
        if self.exit_code == 0 && !self.warned {
            self.digest.clear();
        }
        if left.holds {
            self.exit_code = self.exit_code.max(1);
            self.unchecked = false;
        }
        self.warned = true;
        self.digest.insert_str(0, &left.text);
    }
}

/// Whether a finished run stops the push: a guard block (exit 2) always does, any other failure
/// only in `mode: block`.
pub fn holds_push(mode: Mode, exit_code: i32) -> bool {
    exit_code == 2 || (exit_code != 0 && mode == Mode::Block)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopStatus {
    /// Not a repo, or no changes, or no checks.
    Nothing,
    /// The current state has a passing run.
    Green,
    /// Changes exist and no passing run covers them. Carries the config's mode.
    NeedsRun(Mode),
}

/// Why a [`HookBackend`] has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    /// The user has to fix something before anything can be checked: a `.preci.yml` that cannot be
    /// read or is invalid, or a repo git does not trust. Holds what is wrong and what to do.
    Config(String),
    /// Something could not be read, so nobody knows which checks count.
    Unknown(String),
    /// Nothing can be checked, and docs/design/DECISIONS.md lets a push go ahead for this reason.
    Unchecked(String),
    /// Anything else: preci's own problem.
    Internal(String),
}

/// Why a push goes ahead. There are no other reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goes {
    /// The checks that count passed, or were not needed, or the config lets a failure through.
    Checked,
    /// This repo doesn't use preci, and that is sure.
    NotUsed,
    /// An exception that docs/design/DECISIONS.md lists.
    Decided,
}

/// The answer to a push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// `None`: it is held.
    pub goes: Option<Goes>,
    /// What to say, with a new line at the end, or nothing.
    pub text: String,
    /// It is held by an error that the person may not be able to repair. A mistake in the config or
    /// commands that wait for approval are none.
    pub stuck: bool,
    /// What went wrong inside preci, for `hook-errors.log`.
    pub cause: Option<String>,
}

impl Verdict {
    pub fn goes(why: Goes, text: impl Into<String>) -> Verdict {
        Verdict {
            goes: Some(why),
            text: text.into(),
            stuck: false,
            cause: None,
        }
    }

    pub fn held(text: impl Into<String>) -> Verdict {
        Verdict {
            goes: None,
            text: text.into(),
            stuck: false,
            cause: None,
        }
    }

    /// The answer after an error. It holds the push, unless a failing check would not hold it either
    /// (`errors_pass`, see [`Applies`]).
    pub fn after(e: BackendError, errors_pass: bool) -> Verdict {
        let stuck = !matches!(e, BackendError::Config(_));
        let (problem, cause) = match e {
            BackendError::Unchecked(problem) => {
                return Verdict::goes(Goes::Decided, unchecked_message(&problem));
            }
            BackendError::Config(problem) | BackendError::Unknown(problem) => (problem, None),
            BackendError::Internal(cause) => (with_a_next_step(&cause), Some(cause)),
        };
        let answer = match errors_pass {
            true => Verdict::goes(Goes::Decided, unchecked_message(&problem)),
            false => Verdict::held(config_block_message(&problem)),
        };
        Verdict {
            stuck,
            cause,
            ..answer
        }
    }
}

fn with_a_next_step(cause: &str) -> String {
    let step = "Push again. If it happens again, run `preci doctor`.";
    preci_core::git::with_next_step(cause, step)
}

impl From<Verdict> for HookResponse {
    fn from(verdict: Verdict) -> HookResponse {
        let mut response = match verdict.goes {
            None => HookResponse::block(verdict.text),
            Some(_) if verdict.text.is_empty() => HookResponse::pass(),
            Some(_) => HookResponse::context("PreToolUse", &verdict.text),
        };
        response.cause = verdict.cause;
        response
    }
}

/// What a push is checked with, once preci knows that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Applies {
    pub mode: Mode,
    /// An error from here on holds no push: it goes ahead and says that nothing was checked. Only
    /// where the approved config is sure to let a failing check through, or in a repo that has no
    /// config, organization or approved set at all.
    pub errors_pass: bool,
}

impl From<Mode> for Applies {
    fn from(mode: Mode) -> Applies {
        Applies {
            mode,
            errors_pass: false,
        }
    }
}

/// The rule for a push, for git's own hook and those of all agents: it goes ahead for one of the
/// reasons in [`Goes`], and everything else holds it.
///
/// The first error decides. `exception` gives the text for a push that needs no checks, such as one
/// of only CI files. It is asked before a mistake in the config counts, because this push may be what
/// repairs it. After an unreadable file it isn't asked: it reads the same ones.
pub fn may_push(
    applies: Result<Option<Applies>, BackendError>,
    exception: impl FnOnce() -> Result<Option<String>, BackendError>,
    check: impl FnOnce(Mode) -> Result<Verdict, BackendError>,
) -> Verdict {
    let known = match applies {
        Ok(None) => return Verdict::goes(Goes::NotUsed, ""),
        Ok(Some(applies)) => Ok(applies),
        Err(e @ (BackendError::Config(_) | BackendError::Unchecked(_))) => Err(e),
        Err(e) => return Verdict::after(e, false),
    };
    match (exception(), known) {
        (Ok(Some(text)), _) => Verdict::goes(Goes::Decided, text),
        (_, Err(e)) => Verdict::after(e, false),
        (Err(e), Ok(applies)) => Verdict::after(e, applies.errors_pass),
        (Ok(None), Ok(applies)) => {
            check(applies.mode).unwrap_or_else(|e| Verdict::after(e, applies.errors_pass))
        }
    }
}

/// [`may_push`] for what `backend` finds in `cwd`. A push without any check says so.
pub fn decide_push(
    backend: &dyn HookBackend,
    cwd: Option<&Path>,
    trigger: Trigger,
    exception: impl FnOnce() -> Result<Option<String>, BackendError>,
    check: impl FnOnce(Mode) -> Result<Verdict, BackendError>,
) -> Verdict {
    let applies = backend.mode(cwd, trigger);
    let note = match applies {
        Ok(None) => backend.nothing_note(cwd, trigger),
        _ => Ok(None),
    };
    match note {
        Ok(note) => {
            let mut verdict = may_push(applies, exception, check);
            verdict.text.push_str(&note.unwrap_or_default());
            verdict
        }
        Err(e) => may_push(Err(e), exception, check),
    }
}

impl From<String> for BackendError {
    fn from(cause: String) -> BackendError {
        BackendError::Internal(cause)
    }
}

impl From<&str> for BackendError {
    fn from(cause: &str) -> BackendError {
        cause.to_string().into()
    }
}

/// What a held push says when the config is the reason.
pub fn config_block_message(problem: &str) -> String {
    format!("preci: nothing could be checked, so this was blocked. {problem}\n")
}

const NOTHING_CHECKED: &str = "preci: nothing was checked.";

/// What a push that goes ahead says when nothing could be checked.
pub fn unchecked_message(problem: &str) -> String {
    format!("{NOTHING_CHECKED} {problem}\n")
}

/// The pipeline, as the hooks use it. `cwd` is the directory Claude Code reported.
pub trait HookBackend {
    /// What applies when there is a run for `trigger` here; `None` when there is surely nothing to
    /// run (not a repo, no checks, trigger not enabled).
    fn mode(&self, cwd: Option<&Path>, trigger: Trigger) -> Result<Option<Applies>, BackendError>;
    /// What to say about a push that [`HookBackend::mode`] has nothing to run for, because the repo
    /// has no check. `None` when that is what somebody chose, or when it is no repo.
    fn nothing_note(
        &self,
        _cwd: Option<&Path>,
        _trigger: Trigger,
    ) -> Result<Option<String>, BackendError> {
        Ok(None)
    }
    fn run(&self, cwd: Option<&Path>, trigger: Trigger) -> Result<RunSummary, BackendError>;
    /// Start a background run for `trigger` and return its id.
    fn start_detached(&self, cwd: Option<&Path>, trigger: Trigger) -> Result<String, BackendError>;
    /// Note that the background run `id` belongs to the tool call `call`, for the hook that waits
    /// for it.
    fn started_for(&self, _cwd: Option<&Path>, _id: &str, _call: &str) -> Result<(), String> {
        Ok(())
    }
    fn stop_status(&self, cwd: Option<&Path>) -> Result<StopStatus, BackendError>;
    /// Called after a **green, blocking** run for a `git push`, before the push goes ahead, with
    /// what the command says (without a remote, the branch's default counts). This is where GitHub
    /// is told what passed here, which has to happen before the commit arrives there. Returns what
    /// to tell the agent, such as why the commit got no mark. The default does nothing; an
    /// implementation handles its own failures and never blocks the push.
    fn after_green_push(
        &self,
        _cwd: Option<&Path>,
        _push: &Matched,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// Called right before `gh pr create` goes ahead, whatever came of the checks. This is where
    /// GitHub is told that it can't skip jobs any more, when the default branch moved since the push.
    /// Returns what to tell the agent, and whether that holds the command.
    fn before_pull_request(&self, _cwd: Option<&Path>) -> Option<LeftOut> {
        None
    }
    /// Called right before a `git push` goes ahead, whatever came of the checks. When they said
    /// nothing good about the commit, this is where a mark that GitHub has of it from an earlier try is
    /// taken away. `Err`: that isn't certain, so the push is held, or GitHub could skip what nothing
    /// here passed.
    fn before_push(&self, _cwd: Option<&Path>, _push: &Matched) -> Result<(), Box<Verdict>> {
        Ok(())
    }
    /// What to tell the agent about the refs a `git push` names (`sources`) that are not at
    /// HEAD: the hook only ever checks HEAD. `None` when there are none.
    fn unchecked_note(
        &self,
        _cwd: Option<&Path>,
        _sources: &[String],
    ) -> Result<Option<String>, BackendError> {
        Ok(None)
    }
    /// What to say when the push (of `sources`, or of the current branch) changes only CI files. It
    /// goes ahead without a run then. `None` when it changes anything else, or when that is not
    /// certain.
    fn only_ci(&self, _cwd: Option<&Path>, _sources: &[String]) -> Option<String> {
        None
    }
    /// `text`, which is all that the answer says about a run that speaks, with a line that there is
    /// room for under it. Called last, so that the room is what is really left.
    fn under(&self, text: String) -> String {
        text
    }
    /// What the checks saw that the push (of `sources`, or of the current branch) doesn't send.
    fn left_out(
        &self,
        _cwd: Option<&Path>,
        _sources: &[String],
    ) -> Result<Option<LeftOut>, BackendError> {
        Ok(None)
    }
}

/// Something to say about a push that its checks don't: changes that are in no commit, or a mark
/// that is not about the commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOut {
    /// What to say, with a new line at the end.
    pub text: String,
    /// What was pushed isn't what passed: a repair that the checks needed is not in the commit.
    pub holds: bool,
}

#[derive(Deserialize, Default)]
struct Payload {
    tool_name: Option<String>,
    tool_input: Option<ToolInput>,
    cwd: Option<PathBuf>,
    tool_use_id: Option<String>,
    stop_hook_active: Option<bool>,
}

#[derive(Deserialize, Default)]
struct ToolInput {
    command: Option<String>,
}

/// What the fast path found out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matched {
    pub trigger: Trigger,
    pub cwd: Option<PathBuf>,
    /// The remote a `git push` command names, if it does.
    pub remote: Option<String>,
    /// The refs a `git push` command names; see [`super::TriggerMatch::sources`].
    pub sources: Vec<String>,
    /// Which branches the push sends.
    pub sends: Sends,
    /// See [`super::TriggerMatch::alone`].
    pub alone: bool,
    /// See [`super::TriggerMatch::settled`].
    pub settled: bool,
    /// The push goes out from a folder that preci can't know. `cwd` is the one the agent is in.
    pub elsewhere: bool,
    /// See [`super::TriggerMatch::more`].
    pub more: bool,
    /// The agent's id of this tool call. Every hook of the call gets the same.
    pub call: Option<String>,
    /// The folder the agent is in.
    started_in: Option<PathBuf>,
}

impl Matched {
    /// `mkdir x && cd x`, or a path of another kind of shell: a folder that isn't there says
    /// nothing. Looks at the disk, so it is not part of the fast path.
    pub fn look_at_folder(&mut self) {
        if self.cwd != self.started_in && !self.cwd.as_deref().is_some_and(Path::is_dir) {
            self.elsewhere = true;
        }
        if self.elsewhere {
            self.cwd.clone_from(&self.started_in);
        }
    }

    /// What to say about pushes that no check saw.
    fn not_seen(&self) -> String {
        let mut text = String::new();
        if self.elsewhere {
            text.push_str("preci: the folder of this push can't be known before the command runs, so what it sends was not checked. preci looked at the current folder instead. Write the folder out: `git -C <path> push`.\n");
        }
        if self.more {
            text.push_str("preci: this command pushes from more than one folder. Only the first was looked at, the rest was not checked. Run each `git push` on its own.\n");
        }
        text
    }
}

/// `~` and, on Windows, the paths of Git Bash (`/c/work`) as the system knows them.
fn real_path(dir: &str) -> PathBuf {
    if let Some(rest) = dir.strip_prefix('~') {
        let home = ["HOME", "USERPROFILE"]
            .iter()
            .find_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()));
        if let Some(home) = home {
            return PathBuf::from(home).join(rest.trim_start_matches(['/', '\\']));
        }
    }
    #[cfg(windows)]
    if let [b'/', drive, rest @ ..] = dir.as_bytes()
        && drive.is_ascii_alphabetic()
        && matches!(rest.first(), None | Some(b'/'))
    {
        return PathBuf::from(format!(
            "{}:/{}",
            *drive as char,
            dir[2..].trim_start_matches('/')
        ));
    }
    PathBuf::from(dir)
}

/// The cheap check every PreToolUse call starts with: parse the JSON, look at the tool name and
/// the command. `None` means "not a push or PR": exit 0 at once.
pub fn match_pre_tool_use(stdin: &str) -> Option<Matched> {
    let payload: Payload = serde_json::from_str(stdin).ok()?;
    let find: fn(&str) -> Option<TriggerMatch> = match payload.tool_name?.as_str() {
        "Bash" => |command| find_trigger(command, Shell::Posix),
        "PowerShell" => |command| find_trigger(command, Shell::PowerShell),
        EITHER_SHELL => find_in_either,
        _ => return None,
    };
    let found = find(&payload.tool_input?.command?)?;
    let started_in = payload.cwd.filter(|c| !c.as_os_str().is_empty());
    // `cd <dir> && git push` and `git -C <dir> push` push that repo, not the one Claude works in.
    let cwd = match found.dir.filter(|_| !found.elsewhere) {
        Some(dir) => Some(match &started_in {
            Some(base) => base.join(real_path(&dir)),
            None => real_path(&dir),
        }),
        None => started_in.clone(),
    };
    Some(Matched {
        trigger: found.trigger,
        cwd,
        remote: found.remote,
        sources: found.sources,
        sends: found.sends,
        alone: found.alone,
        settled: found.settled,
        elsewhere: found.elsewhere,
        more: found.more,
        started_in,
        call: payload.tool_use_id.filter(|id| !id.is_empty()),
    })
}

/// PreToolUse: run the checks before a push or PR.
pub fn pre_tool_use(stdin: &str, backend: &dyn HookBackend) -> HookResponse {
    check_push(stdin, backend, false)
}

/// [`pre_tool_use`] for Claude Code, which a second hook wakes when a run in the background fails.
pub fn pre_tool_use_in_claude(stdin: &str, backend: &dyn HookBackend) -> HookResponse {
    check_push(stdin, backend, true)
}

fn check_push(stdin: &str, backend: &dyn HookBackend, wakes: bool) -> HookResponse {
    let Some(mut m) = match_pre_tool_use(stdin) else {
        return HookResponse::pass();
    };
    m.look_at_folder();
    let mut response = answer(&m, backend, wakes);
    if m.trigger == Trigger::Pr
        && response.exit_code == 0
        && let Some(why) = backend.before_pull_request(m.cwd.as_deref())
    {
        if why.holds {
            response = HookResponse::block(why.text);
        } else {
            response.say_first(&why.text);
        }
    }
    if m.trigger == Trigger::Push
        && response.exit_code == 0
        && !m.elsewhere
        && let Err(held) = backend.before_push(m.cwd.as_deref(), &m)
    {
        response = (*held).into();
    }
    let unseen = m.not_seen();
    if !unseen.is_empty() {
        response.say_first(&unseen);
    }
    response
}

fn answer(m: &Matched, backend: &dyn HookBackend, wakes: bool) -> HookResponse {
    decide(m, backend, wakes).into()
}

fn decide(m: &Matched, backend: &dyn HookBackend, wakes: bool) -> Verdict {
    let cwd = m.cwd.as_deref();
    let exception = || Ok(m.alone.then(|| backend.only_ci(cwd, &m.sources)).flatten());
    decide_push(backend, cwd, m.trigger, exception, |mode| {
        check(m, backend, mode, wakes)
    })
}

fn check(
    m: &Matched,
    backend: &dyn HookBackend,
    mode: Mode,
    wakes: bool,
) -> Result<Verdict, BackendError> {
    let cwd = m.cwd.as_deref();
    let note = match m.sources.is_empty() {
        true => None,
        false => backend.unchecked_note(cwd, &m.sources)?,
    };
    let note = note.map_or_else(String::new, |n| format!("{n}\n"));
    if mode == Mode::Async {
        let id = backend.start_detached(cwd, m.trigger)?;
        if let Some(call) = &m.call {
            backend.started_for(cwd, &id, call)?;
        }
        let then = if wakes {
            format!("If they fail you will be told; to see the result now run `preci wait {id}`.")
        } else {
            format!("Nobody will tell you how they end. To see it, run `preci wait {id}`.")
        };
        return Ok(Verdict::goes(
            Goes::Decided,
            format!("{note}preci started the checks in the background (run {id}). {then}"),
        ));
    }
    let mut summary = backend.run(cwd, m.trigger)?;
    // A command before the push may still commit it. The git hook sees what really goes out.
    if !summary.holds(mode)
        && m.alone
        && let Some(left) = backend.left_out(cwd, &m.sources)?
    {
        summary.leave_out(left);
    }
    let green = summary.exit_code == 0;
    let mut text = note;
    if green
        && m.trigger == Trigger::Push
        && !m.elsewhere
        && m.sends != Sends::Nothing
        && let Some(why) = backend.after_green_push(cwd, m)?
    {
        text.push_str(&why);
        text.push('\n');
    }
    if !green || summary.warned {
        text.push_str(&summary.digest);
        text = backend.under(text);
    }
    Ok(match summary.holds(mode) {
        true => Verdict::held(text),
        false => Verdict::goes(Goes::Checked, text),
    })
}

/// Stop: when there are changes no passing run covers, tell the agent to run `preci run`.
/// Blocks (exit 2) only in `block` mode.
pub fn stop(stdin: &str, backend: &dyn HookBackend) -> HookResponse {
    let payload: Payload = serde_json::from_str(stdin).unwrap_or_default();
    if payload.stop_hook_active == Some(true) {
        return HookResponse::pass();
    }
    let cwd = payload.cwd.filter(|c| !c.as_os_str().is_empty());
    match backend.stop_status(cwd.as_deref()) {
        Err(BackendError::Internal(cause)) => HookResponse::fail_open(cause),
        // Only a warning: nothing is being pushed yet.
        Err(
            BackendError::Config(problem)
            | BackendError::Unknown(problem)
            | BackendError::Unchecked(problem),
        ) => HookResponse::context(
            "Stop",
            &format!("preci: your changes cannot be checked. {problem}"),
        ),
        Ok(StopStatus::Nothing | StopStatus::Green) => HookResponse::pass(),
        Ok(StopStatus::NeedsRun(Mode::Block)) => HookResponse::block(format!("{STOP_GUIDANCE}\n")),
        // Outside block mode the agent is told once; `stop_hook_active` then ends the loop.
        Ok(StopStatus::NeedsRun(_)) => HookResponse::context("Stop", STOP_GUIDANCE),
    }
}

const STOP_GUIDANCE: &str = "preci: your changes have not passed the checks yet, so they may fail CI after you push. Run `preci run --agent` and fix what it reports.";

/// Run `f` so that a panic or a run longer than `timeout` ends as [`HookResponse::fail_open`],
/// with the panic message or the timeout as its `cause`. For hooks that decide about no push.
pub fn guarded<F>(timeout: Duration, f: F) -> HookResponse
where
    F: FnOnce() -> HookResponse + Send + 'static,
{
    finished(timeout, f).unwrap_or_else(HookResponse::fail_open)
}

/// [`guarded`] for a push, which is held then.
pub fn guarded_push<F>(timeout: Duration, f: F) -> HookResponse
where
    F: FnOnce() -> HookResponse + Send + 'static,
{
    finished(timeout, f).unwrap_or_else(|cause| crashed(cause).into())
}

/// The answer to a push when preci itself broke.
pub fn crashed(cause: String) -> Verdict {
    let problem = format!("preci itself failed ({cause})");
    Verdict {
        cause: Some(cause),
        ..Verdict::after(BackendError::Internal(problem), false)
    }
}

/// What `f` gives, or why it gave nothing. On timeout the worker thread is left behind; the process
/// exits right after.
pub fn finished<T, F>(timeout: Duration, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("preci-hook".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            let _ = tx.send(result.map_err(|payload| {
                let message = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".into());
                format!("panic: {message}")
            }));
        })
        .map_err(|e| format!("could not start the hook thread: {e}"))?;
    rx.recv_timeout(timeout).unwrap_or_else(|e| {
        Err(match e {
            mpsc::RecvTimeoutError::Timeout => format!("timed out after {}s", timeout.as_secs()),
            mpsc::RecvTimeoutError::Disconnected => "the hook thread ended without a result".into(),
        })
    })
}
