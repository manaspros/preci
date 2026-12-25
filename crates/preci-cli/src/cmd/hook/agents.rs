//! `preci hook codex|copilot|cursor <event>` and `preci hook git pre-push`.
//!
//! Codex's hook payload and exit codes match Claude Code's closely enough that both share one
//! decision path (`preci_agents::claude::hook`). The git hook has no payload: it runs the checks
//! for the repo it is started in.

use std::cell::OnceCell;

use clap::{Args, ValueEnum};
use preci_agents::claude::hook::{
    Applies, BackendError, Goes, HOOK_TIMEOUT, HookBackend, HookResponse, RunSummary, Verdict,
    crashed, finished, guarded, guarded_push, match_pre_tool_use, may_push, pre_tool_use, stop,
    unchecked_message,
};
use preci_agents::claude_like::{self, Like, LikePart};
use preci_agents::cursor::CursorPart;
use preci_agents::signoff::is_pushed;
use preci_agents::verify::{EditState, edit_state};
use preci_agents::{Edit, InstallCtx, Part, codex, copilot, cursor};
use preci_core::config::{Mode, Trigger};
use preci_core::git::Repo;
use preci_core::retry::again;

use super::{CliBackend, OutputMode, emit, force_panic_for_tests, log_error, payload_cwd};
use super::{NOT_HEAD_NOTE, git_failed, mark_unread, others_note, quiet_panics, read_stdin};
use crate::cmd::wait::{Waited, wait_for_done};
use crate::pipeline::shared;

#[derive(Args, Debug)]
pub struct CodexHookArgs {
    #[arg(value_enum)]
    pub event: CodexEvent,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexEvent {
    /// Before a shell command: run the checks when it is a push or PR.
    PreToolUse,
    /// When the agent is about to stop: ask for a run if changes are unchecked.
    Stop,
}

pub fn codex_hook(args: CodexHookArgs) -> i32 {
    let stdin = codex::claude_payload(&read_stdin());
    let event = format!("{:?}", args.event);
    let (response, cwd) = match args.event {
        CodexEvent::PreToolUse => {
            // Fast path: nothing below runs unless this is a push or PR command.
            let Some(m) = match_pre_tool_use(&stdin) else {
                return 0;
            };
            quiet_panics();
            let response = guarded_push(HOOK_TIMEOUT, move || {
                force_panic_for_tests();
                pre_tool_use(&stdin, &CliBackend)
            });
            (response, m.cwd)
        }
        CodexEvent::Stop => {
            let cwd = payload_cwd(&stdin);
            quiet_panics();
            let response = guarded(HOOK_TIMEOUT, move || {
                force_panic_for_tests();
                stop(&stdin, &CliBackend)
            });
            // Also covers a fail-open response: Codex wants JSON on every exit-0 Stop.
            (stop_json(response), cwd)
        }
    };
    if let Some(cause) = &response.cause {
        log_error("codex", cwd.as_deref(), &event, cause);
    }
    emit(&response)
}

/// Codex wants JSON on stdout whenever Stop exits 0, and has no `additionalContext` for Stop:
/// the way to hand the agent a message is `{"decision":"block","reason":...}`, which continues
/// the turn once (`stop_hook_active` ends the loop). Anything quiet becomes `{}`.
fn stop_json(mut response: HookResponse) -> HookResponse {
    if response.exit_code != 0 {
        return response;
    }
    let context = serde_json::from_str::<serde_json::Value>(&response.stdout)
        .ok()
        .and_then(|v| {
            v.pointer("/hookSpecificOutput/additionalContext")
                .and_then(|t| t.as_str().map(str::to_string))
        });
    response.stdout = match context {
        Some(reason) => format!(
            "{}\n",
            serde_json::json!({"decision": "block", "reason": reason})
        ),
        None => "{}\n".to_string(),
    };
    response
}

#[derive(Args, Debug)]
pub struct CopilotHookArgs {
    #[arg(value_enum)]
    pub event: CodexEvent,
}

/// Copilot denies the tool call on any non-zero exit, so every path here ends in exit 0.
pub fn copilot_hook(args: CopilotHookArgs) -> i32 {
    let stdin = copilot::claude_payload(&read_stdin());
    let event = format!("{:?}", args.event);
    let (response, cwd) = match args.event {
        CodexEvent::PreToolUse => {
            let Some(m) = match_pre_tool_use(&stdin) else {
                return 0;
            };
            quiet_panics();
            let response = guarded_push(HOOK_TIMEOUT, move || {
                force_panic_for_tests();
                pre_tool_use(&stdin, &CliBackend)
            });
            (copilot::finish_pre_tool_use(response), m.cwd)
        }
        CodexEvent::Stop => {
            let cwd = payload_cwd(&stdin);
            quiet_panics();
            let response = guarded(HOOK_TIMEOUT, move || {
                force_panic_for_tests();
                stop(&stdin, &CliBackend)
            });
            (copilot::finish_stop(response), cwd)
        }
    };
    if let Some(cause) = &response.cause {
        log_error("copilot", cwd.as_deref(), &event, cause);
    }
    emit(&response)
}

#[derive(Args, Debug)]
pub struct CursorHookArgs {
    #[arg(value_enum)]
    pub event: CursorEvent,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorEvent {
    /// Before a shell command: run the checks when it is a push or PR.
    BeforeShellExecution,
    /// When the agent has finished: ask for a run if changes are unchecked.
    Stop,
}

/// Another agent that loads preci's hooks for Claude Code or for Cursor. Each is told by what only
/// its payload has.
#[derive(Clone, Copy)]
pub(super) enum Guest {
    /// The app speaks to these hooks as Claude Code does.
    Cursor,
    /// One with another payload.
    Like(&'static Like),
}

impl Guest {
    pub(super) fn of(stdin: &str) -> Option<Guest> {
        let marks = ["hookEventName", "cursor_version", "prompt_id"];
        if !marks.iter().any(|mark| stdin.contains(mark)) {
            return None;
        }
        let v: serde_json::Value = serde_json::from_str(stdin).ok()?;
        let has = |key: &str| v.get(key).is_some();
        if has("hookEventName") {
            claude_like::by_name("grok").map(Guest::Like)
        } else if has("cursor_version") {
            Some(Guest::Cursor)
        } else if has("prompt_id") && !has("cwd") {
            // Claude Code always names the folder, Devin never does.
            claude_like::by_name("devin").map(Guest::Like)
        } else {
            None
        }
    }

    /// Whether preci has a hook of its own for `event` there, and it can start. In doubt it has
    /// none: a push that is checked twice is better than one that is not checked.
    pub(super) fn has_own(self, event: CodexEvent) -> bool {
        let (Some(home), Ok(preci_exe)) = (preci_agents::home_dir(), std::env::current_exe())
        else {
            return false;
        };
        let ctx = InstallCtx {
            home,
            config_dir: std::path::PathBuf::new(),
            preci_exe,
            repo: None,
        };
        let (plan, id) = match (self, event) {
            (Guest::Cursor, CodexEvent::PreToolUse) => {
                (CursorPart::new().plan(&ctx), "cursor.beforeshell".into())
            }
            (Guest::Cursor, CodexEvent::Stop) => {
                (CursorPart::new().plan(&ctx), "cursor.stop".into())
            }
            (Guest::Like(like), event) => {
                let event = format!("{event:?}").to_lowercase();
                (
                    LikePart::new(like).plan(&ctx),
                    format!("{}.{event}", like.name),
                )
            }
        };
        let works = |edit: &Edit| edit.preci_id == id && edit_state(edit) == EditState::Present;
        plan.is_ok_and(|edits| edits.iter().any(works))
    }
}

/// `like` started a hook that preci put there for another agent: answer in its own way, unless it
/// has one of its own.
pub(super) fn answer_guest(like: &'static Like, raw: String, event: CodexEvent) -> i32 {
    if (event == CodexEvent::Stop && !like.stop) || Guest::Like(like).has_own(event) {
        return 0;
    }
    answer_like(like, raw, event)
}

/// Cursor blocks on anything but valid JSON, so every path here prints a permission.
pub fn cursor_hook(args: CursorHookArgs) -> i32 {
    let event = format!("{:?}", args.event);
    let stdin = read_stdin();
    if args.event == CursorEvent::Stop {
        let stdin = cursor::claude_stop_payload(&stdin);
        let cwd = payload_cwd(&stdin);
        quiet_panics();
        let response = cursor::finish_stop(guarded(HOOK_TIMEOUT, move || {
            force_panic_for_tests();
            stop(&stdin, &CliBackend)
        }));
        if let Some(cause) = &response.cause {
            log_error("cursor", cwd.as_deref(), &event, cause);
        }
        return emit(&response);
    }
    // Grok Build in the terminal.
    if let Some(Guest::Like(like)) = Guest::of(&stdin) {
        return answer_guest(like, stdin, CodexEvent::PreToolUse);
    }
    let stdin = cursor::claude_payload(&stdin);
    let Some(m) = match_pre_tool_use(&stdin) else {
        return emit(&cursor::finish(HookResponse::pass()));
    };
    quiet_panics();
    let response = cursor::finish(guarded_push(HOOK_TIMEOUT, move || {
        force_panic_for_tests();
        pre_tool_use(&stdin, &CliBackend)
    }));
    if let Some(cause) = &response.cause {
        log_error("cursor", m.cwd.as_deref(), &event, cause);
    }
    emit(&response)
}

#[derive(Args, Debug)]
pub struct LikeHookArgs {
    #[arg(value_enum)]
    pub event: CodexEvent,
}

/// The agents of [`claude_like::ALL`].
pub fn like_hook(name: &str, args: LikeHookArgs) -> i32 {
    let like = claude_like::by_name(name).expect("every one of these commands is in the table");
    answer_like(like, read_stdin(), args.event)
}

fn answer_like(like: &'static Like, raw: String, event: CodexEvent) -> i32 {
    let stdin = like.claude_payload(&raw, &|name| std::env::var(name).ok());
    let (response, cwd) = match event {
        CodexEvent::PreToolUse => {
            let Some(m) = match_pre_tool_use(&stdin) else {
                return 0;
            };
            quiet_panics();
            let response = guarded_push(HOOK_TIMEOUT, move || {
                force_panic_for_tests();
                pre_tool_use(&stdin, &CliBackend)
            });
            (like.finish(response), m.cwd)
        }
        CodexEvent::Stop => {
            let cwd = payload_cwd(&stdin);
            let folder = cwd.clone();
            quiet_panics();
            let response = guarded(HOOK_TIMEOUT, move || {
                force_panic_for_tests();
                let response = stop(&stdin, &CliBackend);
                let speaks = response.exit_code != 0 || !response.stdout.is_empty();
                if speaks && !may_speak(like, &raw, folder.as_deref()) {
                    return HookResponse::pass();
                }
                response
            });
            (stop_json(response), cwd)
        }
    };
    if let Some(cause) = &response.cause {
        log_error(like.name, cwd.as_deref(), &format!("{event:?}"), cause);
    }
    emit(&response)
}

/// Where the agent gives no sure end to a chain of blocked stops, preci speaks once in a turn. It
/// remembers the turn as an empty file, and in doubt it stays quiet.
fn may_speak(like: &Like, stdin: &str, cwd: Option<&std::path::Path>) -> bool {
    let Some(turn) = like.turn(stdin) else {
        return true;
    };
    let Ok(Some(repo)) = super::repo_at(cwd) else {
        return false;
    };
    let dir = preci_core::paths::PreciPaths::for_repo(&repo)
        .state
        .join("stops");
    if turn.is_empty() || std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let day = std::time::Duration::from_secs(24 * 60 * 60);
    for old in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let age = old.metadata().and_then(|m| m.modified()).ok();
        if age
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|a| a > day)
        {
            let _ = std::fs::remove_file(old.path());
        }
    }
    let name: String = preci_core::hash::canonical_hash(&turn)
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    std::fs::File::create_new(dir.join(name)).is_ok()
}

#[derive(Args, Debug)]
pub struct GitHookArgs {
    /// The hook to run. Git passes the remote name and URL after it.
    #[arg(value_enum)]
    pub hook: GitEvent,
    /// What git passes to the hook: the remote's name, then its URL. Signoff uses the name.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub rest: Vec<String>,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitEvent {
    /// Run the checks before `git push` sends anything.
    PrePush,
}

/// Most of git's ref list we read: one line per ref, so this is far more than a push needs.
const REF_LIST_CAP: u64 = 1024 * 1024;

/// What the ref lines on stdin say about the push.
#[derive(Debug, PartialEq, Eq)]
enum PushPlan {
    /// Check the repo as it is (HEAD is pushed, or git told us nothing).
    Check {
        /// The other refs that go along, as (name, object id). Their code is not checked.
        others: Vec<(String, String)>,
    },
    /// Every ref is a delete or a tag: there is no new branch code to check.
    NothingToCheck,
    /// Only commits other than HEAD are being pushed.
    NotHead,
}

/// `<local ref> <local sha> <remote ref> <remote sha>` per line. A tag never starts a check, but
/// it is listed among the others when branches are pushed with it.
fn plan_push(refs: &str, head: &str) -> PushPlan {
    let mut others: Vec<(String, String)> = Vec::new();
    let (mut seen_any, mut seen_branch, mut seen_head) = (false, false, false);
    for line in refs.lines() {
        let mut f = line.split_whitespace();
        let (Some(local_ref), Some(sha)) = (f.next(), f.next()) else {
            continue;
        };
        seen_any = true;
        if sha.bytes().all(|b| b == b'0') {
            continue;
        }
        let tag = local_ref.strip_prefix("refs/tags/");
        seen_branch |= tag.is_none();
        if sha == head {
            seen_head |= tag.is_none();
            continue;
        }
        let name = tag
            .or_else(|| local_ref.strip_prefix("refs/heads/"))
            .unwrap_or(local_ref);
        let entry = (name.to_string(), sha.to_string());
        if !others.contains(&entry) {
            others.push(entry);
        }
    }
    if seen_head || !seen_any {
        PushPlan::Check { others }
    } else if seen_branch {
        PushPlan::NotHead
    } else {
        PushPlan::NothingToCheck
    }
}

/// The ref list git writes to stdin, bounded. Not read from a terminal (a hand-run hook would
/// wait forever). A read error is an error: the push is held.
fn read_ref_list() -> Result<String, String> {
    use std::io::{IsTerminal, Read};
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Ok(String::new());
    }
    let mut buf = Vec::new();
    stdin
        .take(REF_LIST_CAP)
        .read_to_end(&mut buf)
        .map_err(|e| format!("could not read the ref list git sent: {e}"))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Exit 1 holds the push. It goes ahead for the reasons that [`may_push`] knows.
pub fn git_hook(args: GitHookArgs) -> i32 {
    let GitEvent::PrePush = args.hook;
    quiet_panics();
    // Git passes the remote's name (or URL) first.
    let remote = args.rest.first().cloned();
    let verdict = finished(HOOK_TIMEOUT, move || {
        force_panic_for_tests();
        match read_ref_list() {
            Ok(refs) => pre_push(&refs, remote.as_deref()),
            Err(e) => Verdict::after(e.into(), false),
        }
    })
    .unwrap_or_else(crashed);
    if let Some(cause) = &verdict.cause {
        log_error("git", None, "pre-push", cause);
    }
    let held = verdict.goes.is_none();
    let mut stderr = verdict.text;
    // An agent has no say in this.
    if held && verdict.no_result && crate::background::patience_now().is_none() {
        stderr.push_str("To push without the checks, run `git push --no-verify`.\n");
    }
    emit(&HookResponse {
        exit_code: i32::from(held),
        stderr,
        ..HookResponse::pass()
    })
}

/// Why a push has to wait that sends a mark which is not about its commit. git has chosen the commit
/// already, so it can't be taken off here.
fn old_mark(repo: &Repo, refs: &str) -> Result<Option<String>, BackendError> {
    let head = repo.head_if_any().map_err(git_failed)?;
    for line in refs.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(id)) = (fields.next(), fields.next()) else {
            return Ok(None);
        };
        if id.bytes().all(|b| b == b'0') {
            continue;
        }
        let Some(commit) = repo.commit_of(id).map_err(git_failed)? else {
            continue;
        };
        if !super::has_old_mark(repo, &commit)?
            || again(|| is_pushed(repo, &commit)).map_err(mark_unread)?
        {
            continue;
        }
        let name = name.strip_prefix("refs/heads/").unwrap_or(name);
        let how = match head.as_ref() == Some(&commit) {
            true => "Run `preci signoff --clear`, then push again".to_string(),
            false => format!(
                "Check it out with `git switch {name}`, run `preci signoff --clear`, then push again"
            ),
        };
        let what = format!("The last commit of `{name}`");
        return Ok(Some(super::held_for_mark(&what, &how)));
    }
    Ok(None)
}

const NO_REPO: &str = "git started its pre-push hook, but preci found no repo with files to check here (a bare repo has none). Push from a checkout of the repo, or run `preci doctor`.";

fn pre_push(refs: &str, remote: Option<&str>) -> Verdict {
    let nothing_to_check = plan_push(refs, "") == PushPlan::NothingToCheck;
    let only_deletes = nothing_to_check && !refs.contains("refs/tags/");
    if only_deletes {
        return Verdict::goes(Goes::Decided, "");
    }
    // git runs this hook for a repo, so finding none is a problem, and never a pass.
    let repo = match super::repo_to_check(None) {
        Ok(Some(repo)) => repo,
        Ok(None) => return Verdict::goes(Goes::Decided, unchecked_message(NO_REPO)),
        Err(e) => return Verdict::after(e, false),
    };
    let marks = match old_mark(&repo, refs) {
        Ok(Some(held)) => return Verdict::held(held),
        marks => marks,
    };
    // A push that only deletes refs or sends tags has nothing to check: no config is read.
    if nothing_to_check {
        return match marks {
            Ok(_) => Verdict::goes(Goes::Decided, ""),
            Err(e) => Verdict::after(e, false),
        };
    }
    let applies = CliBackend.mode(None, Trigger::Push);
    let errors_pass = matches!(&applies, Ok(Some(applies)) if applies.errors_pass);
    if let (Err(e), Ok(Some(_))) = (&marks, &applies) {
        return Verdict::after(e.clone(), errors_pass);
    }
    let verdict = check_push(&repo, applies, refs, remote);
    // The checks may have failed for a commit that was marked before.
    match verdict.goes {
        None | Some(Goes::NotUsed) => verdict,
        Some(_) => match old_mark(&repo, refs) {
            Ok(Some(held)) => Verdict::held(held),
            Ok(None) => verdict,
            Err(_) if errors_pass => verdict,
            Err(e) => Verdict::after(e, false),
        },
    }
}

fn check_push(
    repo: &Repo,
    applies: Result<Option<Applies>, BackendError>,
    refs: &str,
    remote: Option<&str>,
) -> Verdict {
    let head = OnceCell::new();
    let exception = || {
        let head: &String = head
            .get_or_init(|| repo.head())
            .as_ref()
            .map_err(|e| BackendError::Internal(e.in_short()))?;
        let PushPlan::Check { others } = plan_push(refs, head) else {
            // It would not have been checked, so a mistake in the config must not hold it either.
            return Ok(Some(format!("{NOT_HEAD_NOTE}\n")));
        };
        let alone = others.iter().all(|(_, sha)| sha == head);
        Ok(alone.then(|| super::only_ci(repo)).flatten())
    };
    may_push(applies, exception, |mode| {
        let head = match head.get() {
            Some(Ok(head)) => head,
            _ => return Err("the commit that is pushed is not known".into()),
        };
        let mut verdict = check_head(mode, remote, refs)?;
        if let PushPlan::Check { others } = plan_push(refs, head) {
            // An annotated tag has its own id; when it names HEAD, its code is what gets checked.
            let unchecked: Vec<String> = others
                .into_iter()
                .filter(|(_, sha)| repo.commit_of(sha).ok().flatten().as_ref() != Some(head))
                .map(|(name, _)| name)
                .collect();
            if let Some(note) = others_note(&unchecked) {
                verdict.text.insert_str(0, &format!("{note}\n"));
            }
        }
        Ok(verdict)
    })
}

/// A coding agent runs `git push` in a tool call that may end before the checks do. Run them in
/// the background, and when the time is nearly up hold the push and say how to wait. The next push
/// of the same takes the result, whatever it is: also a run without a result is one, and an agent
/// could never deliver if each push started over.
///
/// `None`: they can't run this way.
fn within(patience: std::time::Duration, mode: Mode, refs: &str) -> Result<Option<Within>, String> {
    // A signed run starts over each time.
    // When git can't tell, the usual run says so.
    let Ok(Some(repo)) = super::repo_at(None) else {
        return Ok(None);
    };
    if crate::verify::wanted(&repo).unwrap_or(true) || crate::machine::inside_a_check() {
        return Ok(None);
    }
    let key = shared::key_of_push(&repo, refs);
    if let Some(key) = &key
        && let Some(id) = shared::left_by_the_last_push(&repo, key)
    {
        let dir = preci_core::paths::PreciPaths::for_repo(&repo)
            .runs
            .join(&id);
        match wait_for_done(&dir, patience, &|| false) {
            Waited::Going => return Ok(Some(Within::GoesOn(goes_on(&id, mode)))),
            Waited::Gone => {}
            Waited::Done => {
                shared::taken_by_a_push(&repo, key);
                if let Some(summary) = summary_of(&repo, &id) {
                    return Ok(Some(Within::Done(summary)));
                }
            }
        }
    }
    // Approved: a push must not choose its own checks.
    let args = ["--agent", "--for-push", "--approved"].map(String::from);
    let id = match crate::background::run(&repo, &args, patience) {
        Ok(crate::background::Ended::HandedOver { id }) => id,
        Ok(crate::background::Ended::Said { id, .. }) => {
            return Ok(summary_of(&repo, &id).map(Within::Done));
        }
        Err(_) => return Ok(None),
    };
    if let Some(key) = &key {
        shared::leave_for_the_next_push(&repo, key, &id);
    }
    Ok(Some(Within::GoesOn(goes_on(&id, mode))))
}

/// The answer to git when run `id` takes longer than the agent waits.
fn goes_on(id: &str, mode: Mode) -> Verdict {
    let wait = crate::background::how_to_wait(id);
    let held = mode == Mode::Block;
    let what = if held {
        "so this push did not happen yet. When they pass, push again: that is quick then"
    } else {
        "and this push goes ahead before they are done"
    };
    let text = format!(
        "preci: the checks take longer than your tool may wait, {what}. Run {id} goes on in the background. {wait}\n"
    );
    match held {
        true => Verdict::held(text),
        false => Verdict::goes(Goes::Decided, text),
    }
}

enum Within {
    Done(RunSummary),
    GoesOn(Verdict),
}

/// The saved result of run `id`. `None`: it left no report, so nothing is known.
fn summary_of(repo: &preci_core::git::Repo, id: &str) -> Option<RunSummary> {
    let (report, summary) = saved(repo, id, OutputMode::Agent)?;
    super::count_if_held(repo, &report.commit, &report, report.exit_code());
    Some(summary)
}

/// The result that the agent's hook had for this push a moment ago.
fn from_the_agents_hook() -> Option<RunSummary> {
    let repo = super::repo_at(None).ok()??;
    let id = shared::left_by_the_agents_hook(&repo)?;
    // A signed run starts over each time.
    if crate::verify::wanted(&repo).unwrap_or(true) {
        return None;
    }
    saved(&repo, &id, OutputMode::Human).map(|(_, summary)| summary)
}

fn saved(
    repo: &preci_core::git::Repo,
    id: &str,
    out: OutputMode,
) -> Option<(preci_core::report::RunReport, RunSummary)> {
    let dir = preci_core::paths::PreciPaths::for_repo(repo).runs.join(id);
    let read = |name: &str| std::fs::read(dir.join(name)).ok();
    let report: preci_core::report::RunReport =
        serde_json::from_slice(&read("report.json")?).ok()?;
    if dir.join("error.txt").exists() {
        return None;
    }
    let meta: serde_json::Value = serde_json::from_slice(&read("meta.json")?).ok()?;
    let notes: Vec<String> = meta["notes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str().map(String::from))
        .collect();
    let summary = RunSummary {
        exit_code: report.exit_code(),
        warned: super::worth_a_word(&report),
        unchecked: report.lets_push_through(),
        digest: crate::output::render(&report, out, &notes, false),
    };
    Some((report, summary))
}

/// Run the checks on HEAD and answer git.
fn check_head(mode: Mode, remote: Option<&str>, refs: &str) -> Result<Verdict, BackendError> {
    let backend = CliBackend;
    if mode == Mode::Async {
        let id = backend.start_detached_inner(None, remote)?;
        return Ok(Verdict::goes(
            Goes::Decided,
            format!(
                "preci: started the checks in the background (run {id}). See the result with `preci wait {id}`.\n"
            ),
        ));
    }
    let early = match (from_the_agents_hook(), crate::background::patience_now()) {
        (Some(summary), _) => Some(Within::Done(summary)),
        (None, Some(patience)) => within(patience, mode, refs)?,
        (None, None) => None,
    };
    let mut summary = match early {
        Some(Within::GoesOn(verdict)) => return Ok(verdict),
        Some(Within::Done(summary)) => summary,
        None => backend.run_inner(None, Trigger::Push, OutputMode::Human, remote)?,
    };
    if summary.exit_code == 0
        && let Some(left) = backend.left_out(None, &[])?
    {
        summary.leave_out(left);
    }
    if summary.exit_code == 0 {
        let mut said = String::new();
        // Signoff: post the commit status once the push has landed. Never amends here, and
        // never changes the answer to git.
        if preci_agents::settings::load_default().signoff && !super::signs_results(None) {
            match backend.signoff_from_pre_push(remote) {
                Ok(Some(why)) => said = format!("{why}\n"),
                Ok(None) => {}
                Err(cause) => log_error("signoff", None, "pre-push", &cause),
            }
        }
        // A guard warning is shown, but the push goes ahead.
        if summary.warned {
            said.push_str(&summary.digest);
        }
        return Ok(Verdict::goes(Goes::Checked, said));
    }
    Ok(match summary.holds(mode) {
        true => Verdict::held(summary.digest),
        false => Verdict::goes(Goes::Checked, summary.digest),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "a1b2c3";
    const ZERO: &str = "0000000000000000000000000000000000000000";

    fn check(others: &[(&str, &str)]) -> PushPlan {
        PushPlan::Check {
            others: others
                .iter()
                .map(|(name, sha)| (name.to_string(), sha.to_string()))
                .collect(),
        }
    }

    #[test]
    fn push_plans() {
        let line = |r: &str, sha: &str| format!("{r} {sha} {r} {ZERO}\n");
        let delete = format!("(delete) {ZERO} refs/heads/x abc\n");
        let head = line("refs/heads/a", HEAD);
        let other = line("refs/heads/b", "ffff");
        let tag = line("refs/tags/v1", "eeee");
        for (refs, plan) in [
            (String::new(), check(&[])),
            (head.clone(), check(&[])),
            (delete.clone(), PushPlan::NothingToCheck),
            (tag.clone(), PushPlan::NothingToCheck),
            (line("refs/tags/v1", HEAD), PushPlan::NothingToCheck),
            (other.clone(), PushPlan::NotHead),
            (format!("{other}{tag}"), PushPlan::NotHead),
            (format!("{head}{other}"), check(&[("b", "ffff")])),
            (format!("{other}{head}"), check(&[("b", "ffff")])),
            (format!("{delete}{head}"), check(&[])),
            (format!("{head}{tag}"), check(&[("v1", "eeee")])),
            (format!("{head}{}", line("refs/heads/b", HEAD)), check(&[])),
        ] {
            assert_eq!(plan_push(&refs, HEAD), plan, "{refs}");
        }
    }

    #[test]
    fn stop_output_is_always_json_and_never_additional_context() {
        let quiet = stop_json(HookResponse::pass());
        assert_eq!(quiet.stdout, "{}\n");
        let open = stop_json(HookResponse::fail_open("boom"));
        assert_eq!(open.stdout, "{}\n");
        assert_eq!(open.exit_code, 0);
        assert!(open.stderr.contains("not blocking"));
        let ctx = serde_json::json!({"hookSpecificOutput": {"hookEventName": "Stop", "additionalContext": "run preci"}});
        let r = stop_json(HookResponse {
            stdout: format!("{ctx}\n"),
            ..HookResponse::pass()
        });
        let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
        assert_eq!(v["decision"], "block");
        assert_eq!(v["reason"], "run preci");
        assert!(v.get("hookSpecificOutput").is_none());
        let blocked = stop_json(HookResponse::block("no".into()));
        assert_eq!((blocked.exit_code, blocked.stdout.as_str()), (2, ""));
    }
}
