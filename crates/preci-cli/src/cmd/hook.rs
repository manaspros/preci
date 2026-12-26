//! `preci hook claude <event>`: the entry points Claude Code calls.
//!
//! Keep the start of this file cheap. A call that is not a push or PR command must parse stdin
//! and exit without opening SQLite, reading config or running git (spec: under 20 ms).

use preci_core::proc::{Held, Input};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use clap::{Args, Subcommand, ValueEnum};
use preci_agents::claude::hook::{
    Applies, BackendError, HOOK_TIMEOUT, HookBackend, HookResponse, LeftOut, Matched, RUN_TIMEOUT,
    RunSummary, StopStatus, Verdict, guarded, guarded_push, holds_push, match_pre_tool_use,
    pre_tool_use, pre_tool_use_in_claude, stop, unchecked_message,
};
use preci_core::config::{Config, ConfigError, Mode, Trigger, parse_config};
use preci_core::git::{GitError, Repo};
use preci_core::paths::PreciPaths;
use preci_core::proc::command;
use preci_core::report::{CheckStatus, RunReport, SkipReason};
use preci_core::retry::again_unless;
use preci_runner::Deadline;

use crate::fix::state::key;
use crate::output::{OutputMode, render};
use crate::pipeline::progress::Finished;
use crate::pipeline::{PipelineError, PipelineOpts, new_run_id, run_pipeline_full};
use crate::resolve::{
    Blocked, NoPolicy, Resolved, Unread, Unsearched, has_approved, head_of, resolve_for_push,
};
use crate::trust::Admission;

mod agents;
mod memory;

#[derive(Args, Debug)]
pub struct HookArgs {
    #[command(subcommand)]
    pub agent: HookAgent,
}

#[derive(Subcommand, Debug)]
pub enum HookAgent {
    /// Hook entry points for Claude Code. Claude Code runs these; you do not.
    Claude(ClaudeHookArgs),
    /// Hook entry points for the Codex CLI. Codex runs these; you do not.
    Codex(agents::CodexHookArgs),
    /// Hook entry points for git. Git runs these; you do not.
    Git(agents::GitHookArgs),
    /// Hook entry points for the Copilot CLI. Copilot runs these; you do not.
    Copilot(agents::CopilotHookArgs),
    /// Hook entry points for Cursor. Cursor runs these; you do not.
    Cursor(agents::CursorHookArgs),
    /// Hook entry points for Grok Build in the terminal. It runs these; you do not.
    Grok(agents::LikeHookArgs),
    /// Hook entry points for Factory Droid. Droid runs these; you do not.
    Droid(agents::LikeHookArgs),
    /// Hook entry points for Devin. Devin runs these; you do not.
    Devin(agents::LikeHookArgs),
    /// Hook entry points for Qwen Code. Qwen Code runs these; you do not.
    Qwen(agents::LikeHookArgs),
}

#[derive(Args, Debug)]
pub struct ClaudeHookArgs {
    #[arg(value_enum)]
    pub event: ClaudeEvent,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeEvent {
    /// Before a shell command: run the checks when it is a push or PR.
    PreToolUse,
    /// When the agent is about to stop: ask for a run if changes are unchecked.
    Stop,
    /// Background companion of `pre-tool-use` for `mode: async`.
    Rewake,
    /// Before a shell command: start a build or a test with `preci --`.
    Memory,
}

pub fn hook(args: HookArgs) -> i32 {
    match args.agent {
        HookAgent::Claude(claude) => claude_hook(claude),
        HookAgent::Codex(codex) => agents::codex_hook(codex),
        HookAgent::Git(git) => agents::git_hook(git),
        HookAgent::Copilot(copilot) => agents::copilot_hook(copilot),
        HookAgent::Cursor(cursor) => agents::cursor_hook(cursor),
        HookAgent::Grok(args) => agents::like_hook("grok", args),
        HookAgent::Droid(args) => agents::like_hook("droid", args),
        HookAgent::Devin(args) => agents::like_hook("devin", args),
        HookAgent::Qwen(args) => agents::like_hook("qwen", args),
    }
}

fn claude_hook(claude: ClaudeHookArgs) -> i32 {
    let stdin = read_stdin();
    let shared = match claude.event {
        ClaudeEvent::Stop => agents::CodexEvent::Stop,
        ClaudeEvent::PreToolUse | ClaudeEvent::Rewake | ClaudeEvent::Memory => {
            agents::CodexEvent::PreToolUse
        }
    };
    let guest = agents::Guest::of(&stdin);
    if claude.event == ClaudeEvent::Memory {
        // Another agent that loads these hooks has its own rules for commands, and preci can't
        // read them.
        return if guest.is_some() {
            0
        } else {
            memory::hook(&stdin)
        };
    }
    match guest {
        // Only Claude Code waits for this one.
        Some(_) if claude.event == ClaudeEvent::Rewake => return 0,
        Some(agents::Guest::Like(like)) => return agents::answer_guest(like, stdin, shared),
        Some(guest) if guest.has_own(shared) => return 0,
        _ => {}
    }
    let event = format!("{:?}", claude.event);
    let payload_cwd = (claude.event != ClaudeEvent::PreToolUse
        || match_pre_tool_use(&stdin).is_some())
    .then(|| payload_cwd(&stdin))
    .flatten();
    let response = match claude.event {
        ClaudeEvent::PreToolUse => {
            // Fast path: nothing below runs unless this is a push or PR command.
            if match_pre_tool_use(&stdin).is_none() {
                return 0;
            }
            quiet_panics();
            guarded_push(HOOK_TIMEOUT, move || {
                force_panic_for_tests();
                match guest {
                    None => pre_tool_use_in_claude(&stdin, &CliBackend),
                    Some(_) => pre_tool_use(&stdin, &CliBackend),
                }
            })
        }
        ClaudeEvent::Stop => {
            quiet_panics();
            guarded(HOOK_TIMEOUT, move || stop(&stdin, &CliBackend))
        }
        ClaudeEvent::Memory => HookResponse::pass(),
        ClaudeEvent::Rewake => {
            let Some(mut m) = match_pre_tool_use(&stdin) else {
                return 0;
            };
            m.look_at_folder();
            quiet_panics();
            let started = SystemTime::now();
            guarded(HOOK_TIMEOUT, move || {
                force_panic_for_tests();
                let cwd = m.cwd.as_deref();
                // Then the blocking hook started no run.
                if m.alone && CliBackend.only_ci(cwd, &m.sources).is_some() {
                    return HookResponse::pass();
                }
                rewake(cwd, m.trigger, started, m.call.as_deref())
            })
        }
    };
    if let Some(cause) = &response.cause {
        log_error("claude", payload_cwd.as_deref(), &event, cause);
    }
    emit(&response)
}

/// How long a push waits for its checks. Debug builds can shorten it for tests (R7).
fn push_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(limit) = std::env::var("PRECI_TEST_PUSH_LIMIT")
        .ok()
        .and_then(|text| humantime::parse_duration(&text).ok())
    {
        return limit;
    }
    RUN_TIMEOUT
}

/// After the limit: time to stop the checks, look at the files once more and save the report.
const WRAP_UP: Duration = Duration::from_secs(40);

/// Said when there is no report in time, for example because `setup` took all of it. An error when it
/// can't be told which checks are required.
fn no_report(repo: &Repo, run_id: &str, deadline: Deadline) -> Result<RunSummary, BackendError> {
    let resolved = resolve_for_push(repo).map_err(|e| why_not(&e))?;
    let run_dir = PreciPaths::for_repo(repo).runs.join(run_id);
    let finished = crate::pipeline::progress::finished(&run_dir).map_err(|e| {
        BackendError::Internal(format!(
            "the checks took too long, and what is done of them can't be read in {}: {e}",
            run_dir.display()
        ))
    })?;
    let clean = resolved.config.clean;
    let required = resolved.approved().and_then(|approved| {
        let central = &approved.from_policy;
        let mut checks = resolved.config.checks.iter();
        let open = checks.find(|(name, def)| {
            def.required && central.contains(*name) && !finished.all.contains(name)
        });
        open.map(|(name, _)| name.clone())
    });
    let names = resolved.config.checks.into_keys().collect();
    let why = deadline.shortage().why;
    let mut summary = without_report(names, &finished, required.as_deref(), &why);
    if clean {
        // A plain run has other packages, and its passes don't count for the next push.
        let again = preci_digest::command::again(true);
        let digest = summary.digest.replace("`preci run`", &format!("`{again}`"));
        summary.digest = digest;
    }
    Ok(summary)
}

/// The push goes ahead, unless a check is known to have failed, or the shared rules require one that
/// was not finished: `required`.
fn without_report(
    mut names: Vec<String>,
    finished: &Finished,
    required: Option<&str>,
    why: &str,
) -> RunSummary {
    names.retain(|name| !finished.all.contains(name));
    let open = match names.is_empty() {
        true => String::new(),
        false => format!(" Not finished: {}.", names.join(", ")),
    };
    let failed = finished.failed.join(", ");
    let digest = match (failed.is_empty(), required) {
        (true, Some(check)) => format!(
            "preci ⚠ not checked: {why}.{open}\nThe push is held: the shared rules require {check}. Run `preci run`, which waits until all checks are done, then push again.\n"
        ),
        (true, None) => format!(
            "preci ⚠ not checked: {why}.{open}\nThe push goes ahead, and hosted CI checks it. To see what takes so long, run `preci run`.\n"
        ),
        (false, _) => format!(
            "preci ✗ failed: {failed}. There was no time for a report ({why}).{open}\nThe push is held. Run `preci run`, fix what it finds, then push again.\n"
        ),
    };
    RunSummary {
        exit_code: 1,
        digest,
        warned: false,
        unchecked: finished.failed.is_empty() && required.is_none(),
    }
}

/// `cwd` of the hook payload (only read after the fast path, or for non-PreToolUse events).
fn payload_cwd(stdin: &str) -> Option<PathBuf> {
    let v: serde_json::Value = serde_json::from_str(stdin).ok()?;
    let cwd = PathBuf::from(v.get("cwd")?.as_str()?);
    (!cwd.as_os_str().is_empty()).then_some(cwd)
}

/// Largest size of `hook-errors.log` before its oldest half is dropped.
const LOG_CAP: u64 = 1024 * 1024;

/// Append one line saying what went wrong inside a hook, to `<state>/hook-errors.log`. Best effort: a
/// problem here must never change what the hook does.
pub(crate) fn log_error(agent: &str, cwd: Option<&Path>, event: &str, cause: &str) {
    let Ok(Some(repo)) = repo_at(cwd) else {
        return;
    };
    let state = PreciPaths::for_repo(&repo).state;
    if std::fs::create_dir_all(&state).is_err() {
        return;
    }
    let path = state.join("hook-errors.log");
    let when = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let cause: String = cause.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = format!("{when} {agent} {event}: {cause}\n");
    append_capped(&path, &line, LOG_CAP);
}

fn append_capped(path: &Path, line: &str, cap: u64) {
    use std::io::Write;
    if std::fs::metadata(path).is_ok_and(|m| m.len() > cap)
        && let Ok(bytes) = std::fs::read(path)
    {
        let mut cut = bytes.len() / 2;
        // keep whole lines: start after the next newline
        if let Some(nl) = bytes[cut..].iter().position(|b| *b == b'\n') {
            cut += nl + 1;
        }
        let _ = std::fs::write(path, &bytes[cut..]);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

fn emit(r: &HookResponse) -> i32 {
    use crate::output::{tell, write};
    let written = write(&r.stdout);
    tell(&r.stderr);
    let Err(e) = written else {
        return r.exit_code;
    };
    // Exit code 2 is a no for every agent that reads one on stdout, with stderr as the reason.
    let no = r.refusal();
    if let Some(reason) = &no {
        tell(&format!("{}\n", reason.trim_end()));
    }
    tell(&format!(
        "preci: could not write its answer: {e}. Run `preci digest` to see the last run.\n"
    ));
    match no {
        Some(_) => 2,
        None => r.exit_code.max(1),
    }
}

/// Hook input is one small JSON document; cap what is read so a bad caller cannot stall us.
fn read_stdin() -> String {
    let mut buf = Vec::new();
    let _ = std::io::stdin().take(4 * 1024 * 1024).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// A panic in a hook is reported by [`guarded`] or [`guarded_push`]; the default panic output would
/// only add noise.
fn quiet_panics() {
    std::panic::set_hook(Box::new(|_| {}));
}

/// Test hook (debug builds only, R7): `PRECI_FORCE_PANIC` makes the hook crash.
fn force_panic_for_tests() {
    #[cfg(debug_assertions)]
    if std::env::var_os("PRECI_FORCE_PANIC").is_some_and(|v| !v.is_empty()) {
        panic!("PRECI_FORCE_PANIC is set");
    }
}

fn repo_at(cwd: Option<&Path>) -> Result<Option<Repo>, String> {
    let dir = dir_of(cwd)?;
    if !dir.is_dir() {
        return Ok(None);
    }
    Repo::discover(&dir).map_err(|e| e.to_string())
}

fn dir_of(cwd: Option<&Path>) -> Result<PathBuf, String> {
    match cwd {
        Some(c) => Ok(c.to_path_buf()),
        None => std::env::current_dir().map_err(|e| e.to_string()),
    }
}

/// [`repo_at`] for what decides about a push: a repo that git refuses for its owner is for the
/// user to fix, and is not let through as a problem of preci.
fn repo_to_check(cwd: Option<&Path>) -> Result<Option<Repo>, BackendError> {
    let dir = dir_of(cwd)?;
    if !dir.is_dir() {
        return Ok(None);
    }
    Repo::discover(&dir).map_err(|e| match e {
        GitError::NotTrusted { .. } if lets_failures_through(&dir) => {
            BackendError::Unchecked(e.to_string())
        }
        GitError::NotTrusted { .. } | GitError::Spawn(_) => BackendError::Config(e.to_string()),
        // Whether this is a repo with checks is not known.
        e => BackendError::Unknown(format!(
            "git could not say whether this folder is a repo: {}. Try again. If it happens again, run `preci doctor`.",
            e.in_short()
        )),
    })
}

/// Whether the `.preci.yml` around `dir` says that a failing check does not hold the push. Read
/// without git. An org policy or shared checks can be stricter than the file, so a file with one of
/// them does not count.
fn lets_failures_through(dir: &Path) -> bool {
    dir.ancestors()
        .find(|d| d.join(".git").exists())
        .and_then(|root| std::fs::read_to_string(root.join(".preci.yml")).ok())
        .and_then(|text| parse_config(&text).ok())
        .is_some_and(|config| {
            config.org.is_none() && config.shared.is_none() && config.mode != Mode::Block
        })
}

/// A push of a repo in which preci has nothing to run.
const NO_CHECKS: &str =
    "This repo has no check that preci can run on this computer. To choose one, run `preci init`.";

/// Said when nothing that is pushed was checked.
const NOT_HEAD_NOTE: &str =
    "preci: pushing a commit other than HEAD — not checked (run preci run on it first)";

/// Most ref names [`others_note`] lists.
const MAX_NAMED_REFS: usize = 10;

/// Said when HEAD is pushed (and checked) together with refs that are not. `None` for no refs.
fn others_note(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let mut list: Vec<String> = names
        .iter()
        .take(MAX_NAMED_REFS)
        .map(|n| format!("`{n}`"))
        .collect();
    if names.len() > MAX_NAMED_REFS {
        list.push(format!("{} more", names.len() - MAX_NAMED_REFS));
    }
    Some(format!(
        "preci: only HEAD is checked — not checked: {} (check one out and run preci run)",
        list.join(", ")
    ))
}

struct CliBackend;

/// The result that the offer to leave a check to hosted CI is about, kept until all else that the
/// answer says is there: the repo, the report, and whether an agent reads it.
static OFFER: std::sync::Mutex<Option<(Repo, RunReport, bool)>> = std::sync::Mutex::new(None);

pub(super) fn offer_later(repo: &Repo, report: &RunReport, agent: bool) {
    let mut offer = OFFER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *offer = Some((repo.clone(), report.clone(), agent));
}

/// `text` with the line under it, where there is one and room for it.
pub(super) fn with_offer(text: String) -> String {
    let offer = OFFER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    match offer {
        Some((repo, report, agent)) => crate::heavy::under(&repo, &report, agent, text),
        None => text,
    }
}

/// What the checks of a push ran on.
enum Checked {
    WorkingCopy(crate::pipeline::RunOutcome),
    /// A clean copy of the commit, in an org repo.
    Commit(crate::verify::VerifiedRun),
}

impl HookBackend for CliBackend {
    fn under(&self, text: String) -> String {
        with_offer(text)
    }

    fn mode(&self, cwd: Option<&Path>, trigger: Trigger) -> Result<Option<Applies>, BackendError> {
        let Some(repo) = repo_to_check(cwd)? else {
            return Ok(None);
        };
        if !has_commits(&repo)? {
            return Ok(None);
        }
        // This is a push or a pull request, so it is worth asking what is on the default branch now.
        crate::main_branch::look(&repo);
        let resolved = resolve_as(
            &repo,
            |repo| {
                // Merged, it would stop everyone's checks. The approved ones can't find that.
                crate::ci_change::no_mistake(repo)?;
                resolve_for_push(repo)
            },
            |repo, r| crate::trust::admit(repo, r, trigger),
        )?;
        let config = &resolved.config;
        if config.checks.is_empty()
            && let Some(missing) = &resolved.no_policy
        {
            return Err(why_not(&missing.clone().into()));
        }
        // Shared checks that can't run are worth a word, also when there are no others.
        let nothing = config.checks.is_empty() && resolved.shared_missing.is_none();
        if nothing || !config.triggers.contains(&trigger) {
            return Ok(None);
        }
        Ok(Some(Applies {
            mode: config.mode,
            errors_pass: resolved.errors_pass(),
        }))
    }

    fn nothing_note(
        &self,
        cwd: Option<&Path>,
        trigger: Trigger,
    ) -> Result<Option<String>, BackendError> {
        let Some(repo) = repo_to_check(cwd)? else {
            return Ok(None);
        };
        if !has_commits(&repo)? {
            return Ok(None);
        }
        let resolved = resolve_as(&repo, resolve_for_push, |repo, r| {
            crate::trust::admit(repo, r, trigger)
        })?;
        let config = &resolved.config;
        let none = config.checks.is_empty() && config.triggers.contains(&trigger);
        // What keeps the newest checks out is why there are none, if something does.
        let why = resolved.broken.as_deref().map(|why| {
            let mut rest = why.chars();
            let first = rest.next().map(|c| c.to_ascii_uppercase());
            first.into_iter().chain(rest).collect::<String>() + "."
        });
        Ok(none.then(|| unchecked_message(why.as_deref().unwrap_or(NO_CHECKS))))
    }

    fn run(&self, cwd: Option<&Path>, trigger: Trigger) -> Result<RunSummary, BackendError> {
        self.run_inner(cwd, trigger, OutputMode::Agent, None)
    }

    fn start_detached(&self, cwd: Option<&Path>, trigger: Trigger) -> Result<String, BackendError> {
        self.start_detached_inner(cwd, trigger, None)
    }

    fn started_for(&self, cwd: Option<&Path>, id: &str, call: &str) -> Result<(), String> {
        let repo = repo_at(cwd)?.ok_or("not a git repository")?;
        let file = PreciPaths::for_repo(&repo).runs.join(id).join(CALL);
        preci_core::atomic::write(&file, call).map_err(|e| e.to_string())
    }

    fn stop_status(&self, cwd: Option<&Path>) -> Result<StopStatus, BackendError> {
        self.stop_status_inner(cwd)
    }

    fn unchecked_note(
        &self,
        cwd: Option<&Path>,
        sources: &[String],
    ) -> Result<Option<String>, BackendError> {
        let Some(repo) = repo_to_check(cwd)? else {
            return Ok(None);
        };
        let head = repo.head().map_err(git_failed)?;
        // A name that is no commit yet (`git checkout -b x && git push origin x`) says nothing.
        let mut commits: Vec<(&String, String)> = Vec::new();
        for name in sources {
            commits.extend(
                repo.commit_of(name)
                    .map_err(git_failed)?
                    .map(|id| (name, id)),
            );
        }
        let others: Vec<String> = commits
            .iter()
            .filter(|(_, commit)| *commit != head)
            .map(|(name, _)| (*name).clone())
            .collect();
        Ok(if others.is_empty() {
            None
        } else if others.len() == commits.len() {
            Some(NOT_HEAD_NOTE.to_string())
        } else {
            others_note(&others)
        })
    }

    fn only_ci(&self, cwd: Option<&Path>, sources: &[String]) -> Option<String> {
        let repo = repo_at(cwd).ok()??;
        let head = repo.head().ok()?;
        let is_head = |name: &String| repo.commit_of(name).ok().flatten().as_ref() == Some(&head);
        // Without a name, git's settings can make a push send more than the current branch.
        if !sources.iter().all(is_head) || (sources.is_empty() && pushes_more(&repo)) {
            return None;
        }
        only_ci(&repo)
    }

    fn left_out(
        &self,
        cwd: Option<&Path>,
        sources: &[String],
    ) -> Result<Option<LeftOut>, BackendError> {
        let Some(repo) = repo_to_check(cwd)? else {
            return Ok(None);
        };
        // Signed checks run on a clean copy of the commit.
        if crate::verify::wanted(&repo).map_err(|e| why_not(&e))? {
            return Ok(None);
        }
        let head = repo.head().map_err(git_failed)?;
        for name in sources {
            if repo.commit_of(name).map_err(git_failed)?.as_ref() != Some(&head) {
                return Ok(None);
            }
        }
        match crate::fix::state::not_committed(&repo, true) {
            Ok(files) if files.is_empty() => {}
            Ok(files) => {
                return Ok(Some(LeftOut {
                    text: format!(
                        "preci: the checks ran with what `preci fix` changed, and the commit you push doesn't have that: {}. Run `{}`, then push again.\n",
                        preci_core::report::name_some(&files),
                        crate::fix::commit_command(&files)
                    ),
                    holds: true,
                }));
            }
            Err(e) => {
                return Ok(Some(LeftOut {
                    holds: true,
                    text: format!(
                        "preci: could not tell whether the commit has what `preci fix` changed: {e:#}. See `git status`\n"
                    ),
                }));
            }
        }
        // A git that never started was started twice already.
        let frozen = |e: &anyhow::Error| {
            e.chain()
                .any(|e| matches!(e.downcast_ref(), Some(GitError::NeverStarted(_))))
        };
        let changed = again_unless(frozen, || crate::fix::state::differ_from_head(&repo))
            .map_err(|e| BackendError::Internal(format!("{e:#}")))?;
        let text = match changed.len() {
            0 => return Ok(None),
            1 => "preci: 1 changed file is not in this push, but was part of the check.\n".into(),
            n => format!(
                "preci: {n} changed files are not in this push, but were part of the check.\n"
            ),
        };
        Ok(Some(LeftOut { text, holds: false }))
    }

    /// Tell GitHub which hosted jobs passed here, and with signoff start the poster of the commit
    /// status, which waits until the commit is on the remote.
    fn after_green_push(
        &self,
        cwd: Option<&Path>,
        push: &Matched,
    ) -> Result<Option<String>, String> {
        let mut said: Vec<String> = self.tell_github(cwd, push).into_iter().collect();
        if preci_agents::settings::load_default().signoff && !signs_results(cwd) {
            if push.settled {
                // Signoff never changes what the hook decides: its failures are logged, not raised.
                match self.sign_off(cwd, push.remote.as_deref()) {
                    Ok(note) => said.extend(note),
                    Err(cause) => log_error("signoff", cwd, "PreToolUse", &cause),
                }
            } else {
                said.push("preci: not marked: something runs before the push and can change the commit. To get the mark, run `git push` on its own.".into());
            }
        }
        Ok((!said.is_empty()).then(|| said.join("\n")))
    }

    fn before_pull_request(&self, cwd: Option<&Path>) -> Option<LeftOut> {
        crate::hosted_mark::before_pull_request(&repo_at(cwd).ok()??)
    }

    fn before_push(&self, cwd: Option<&Path>, push: &Matched) -> Result<(), Box<Verdict>> {
        if crate::hosted_mark::looked() {
            return Ok(());
        }
        let unsure = |e: GitError| crate::hosted_mark::not_sure(&e.in_short());
        let repo = match dir_of(cwd).map(|dir| Repo::discover(&dir)) {
            Ok(Ok(Some(repo))) => repo,
            // preci never sent a mark for a repo that git refuses.
            Ok(Ok(None) | Err(GitError::NotTrusted { .. })) | Err(_) => return Ok(()),
            Ok(Err(e)) => return Err(unsure(e)),
        };
        // Else the git hook does it a moment later.
        if !crate::hosted_mark::wanted(&repo).map_err(unsure)? || git_hook_works(&repo) {
            return Ok(());
        }
        let head = repo.head().map_err(unsure)?;
        crate::hosted_mark::forget(&repo, &[head], push.remote.as_deref())
    }
}

/// The config, telling a `.preci.yml` the user has to fix from a failure of preci itself.
fn resolve_as(
    repo: &Repo,
    how: impl Fn(&Repo) -> anyhow::Result<Resolved>,
    admit: impl Fn(&Repo, &Resolved) -> anyhow::Result<Admission>,
) -> Result<Resolved, BackendError> {
    let resolved = how(repo).and_then(|r| match admit(repo, &r)? {
        Admission::Nothing(waiting) => {
            let may = crate::agent_yes::may(repo, &r);
            let mut message = waiting.message_for(may);
            for line in &r.addresses {
                message.push('\n');
                message.push_str(line);
            }
            Err(Blocked(message).into())
        }
        Admission::Earlier(earlier) => Ok(*earlier),
        Admission::All => Ok(r),
    });
    resolved.map_err(|e| why_not(&e))
}

/// What an error means for a push. It says that itself: nothing is looked at again.
fn why_not(e: &anyhow::Error) -> BackendError {
    let message = format!("{e:#}");
    if let Some(missing) = e.downcast_ref::<NoPolicy>() {
        return match missing.push_goes_ahead {
            true => BackendError::Unchecked(message),
            false => BackendError::Unknown(message),
        };
    }
    if e.is::<Unsearched>() {
        BackendError::Unchecked(message)
    } else if e.is::<Unread>() {
        BackendError::Unknown(message)
    } else if e.is::<ConfigError>() || e.is::<Blocked>() {
        BackendError::Config(message)
    } else {
        let git = e.chain().find_map(|cause| cause.downcast_ref::<GitError>());
        BackendError::Internal(git.map_or(message, GitError::in_short))
    }
}

/// git failed after it was known which checks count.
fn git_failed(e: GitError) -> BackendError {
    BackendError::Internal(e.in_short())
}

/// `Err` when git can't tell.
fn has_commits(repo: &Repo) -> Result<bool, BackendError> {
    match head_of(repo) {
        Ok(_) => Ok(true),
        Err(e) if e.is::<PipelineError>() => Ok(false),
        Err(e) => Err(why_not(&e)),
    }
}

/// Whether a push runs its checks for a signed result. That one speaks for the checks of the default
/// branch as they are, so while the earlier ones stand in for them there is none.
fn signs(repo: &Repo) -> anyhow::Result<bool> {
    let wanted = crate::verify::wanted(repo)?;
    let waits = || {
        let admission = resolve_for_push(repo).and_then(|r| crate::trust::admission(repo, &r));
        matches!(admission, Ok(Admission::Earlier(_)))
    };
    Ok(wanted && !waits())
}

/// What to say when `HEAD` changes only CI files, compared to the default branch.
fn only_ci(repo: &Repo) -> Option<String> {
    let change = crate::ci_change::of_head(repo).filter(|change| change.is_only_ci(repo))?;
    // The guard's own list of files holds even when the shared checks can't be read.
    let guard = preci_agents::settings::load_default().guard.then(|| {
        let resolved = resolve_for_push(repo).ok();
        crate::pipeline::guard_config(resolved.as_ref().and_then(Resolved::approved))
    });
    Some(change.goes_ahead(repo, guard.as_ref()))
}

/// For `preci stats`. A push that goes ahead unchecked was not stopped.
fn count_if_held(repo: &Repo, head: &str, report: &RunReport, exit_code: i32) {
    let mode = report.mode.unwrap_or(Mode::Block);
    if holds_push(mode, exit_code) && !report.lets_push_through() {
        super::stats::record_blocked(repo, head);
    }
}

/// Whether `git push` without a name may send other branches than the current one.
fn pushes_more(repo: &Repo) -> bool {
    let set = |args: &[&str]| {
        let out = repo
            .command()
            .arg("config")
            .args(args)
            .held_output(Input::Nothing);
        out.map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let default = set(&["--get", "push.default"]);
    let remotes = set(&["--get-regexp", r"^remote\..*\.(push|mirror)$"]);
    !default.is_ok_and(|text| text != "matching") || !remotes.is_ok_and(|text| text.is_empty())
}

/// Whether git calls preci itself before a push from `repo`.
fn git_hook_works(repo: &Repo) -> bool {
    let ctx = super::add::install_ctx().map(|ctx| preci_agents::InstallCtx {
        repo: Some(repo.clone()),
        ..ctx
    });
    let state = ctx
        .ok()
        .and_then(|ctx| crate::install_state::look(&ctx).ok());
    state.is_some_and(|now| now.part("git-hook").works)
}

/// True where the org server gets signed results. Signoff is off there: the signed
/// result says more.
fn signs_results(cwd: Option<&Path>) -> bool {
    let Ok(Some(repo)) = repo_at(cwd) else {
        return true;
    };
    // In doubt no mark.
    crate::verify::wanted(&repo).unwrap_or(true)
}

impl CliBackend {
    /// Tell GitHub which hosted jobs passed here, unless the git hook does it a moment later.
    fn tell_github(&self, cwd: Option<&Path>, push: &Matched) -> Option<String> {
        let repo = repo_at(cwd).ok()??;
        // In doubt nothing is said here, and `before_push` looks again.
        if !crate::hosted_mark::wanted(&repo).unwrap_or(false) {
            return None;
        }
        if git_hook_works(&repo) {
            return None;
        }
        if !push.settled || !push.alone {
            return Some("preci: GitHub runs all jobs of this push, because the command does more than push. To skip there what passed here, run `git push` on its own.".into());
        }
        let branch = repo.current_branch().ok()??;
        let sends = |name: &String| *name == branch || matches!(name.as_str(), "HEAD" | "@");
        if !push.sources.is_empty() && !push.sources.iter().any(sends) {
            return None;
        }
        crate::hosted_mark::before_push(&repo, &[branch], push.remote.as_deref())
    }

    /// Start the poster of the commit status, only when the run vouches for this exact, clean HEAD.
    /// Returns why not, if there is something to say.
    fn sign_off(&self, cwd: Option<&Path>, remote: Option<&str>) -> Result<Option<String>, String> {
        use preci_agents::signoff::{
            WhyNot, default_push_remote, is_pushed, not_committed_note, why_not,
        };
        let Some(repo) = repo_at(cwd)? else {
            return Ok(None);
        };
        // It got its status when it was first pushed.
        if is_pushed(&repo, "HEAD").map_err(|e| e.to_string())? {
            return Ok(None);
        }
        let head = repo.head().map_err(|e| e.to_string())?;
        let Some((report, config)) = run_of(&repo, "HEAD")? else {
            return Ok(None);
        };
        let why = why_not(&repo, &report, &config, &head).map_err(|e| e.to_string())?;
        let left = repo.not_committed().map_err(|e| e.to_string())?;
        // Files that are left over are the reason for other files, and say more.
        if !left.is_empty() && !matches!(why, Some(WhyNot::NotRun(_) | WhyNot::LeftOut(_))) {
            return Ok(Some(not_committed_note(&left)));
        }
        if let Some(why) = why {
            return Ok(why.note());
        }
        let remote = remote.map_or_else(|| default_push_remote(&repo), str::to_string);
        super::signoff::spawn_status_post(&repo, &head, &remote)?;
        Ok(None)
    }

    fn run_inner(
        &self,
        cwd: Option<&Path>,
        trigger: Trigger,
        out: OutputMode,
        remote: Option<&str>,
    ) -> Result<RunSummary, BackendError> {
        let repo = repo_to_check(cwd)?.ok_or("git finds no repo here any more")?;
        #[cfg_attr(not(debug_assertions), allow(unused_mut))]
        let mut deadline = Deadline::after(push_limit());
        // The runner ends it then, however slow this computer is: see `PRECI_TEST_END_AFTER`.
        #[cfg(debug_assertions)]
        if std::env::var_os("PRECI_TEST_END_AFTER").is_some() {
            deadline.at = std::time::Instant::now() + RUN_TIMEOUT;
        }
        let run_id = new_run_id();
        let opts = PipelineOpts {
            only: Vec::new(),
            all: false,
            // `clean: true` in the config does it.
            clean: false,
            trigger: Some(trigger),
            agent: out == OutputMode::Agent,
            run_id: Some(run_id.clone()),
            on_event: None,
            at: None,
            approved: true,
            fresh: false,
            deadline: Some(deadline),
            failed_there: None,
        };
        let look = || Ok((has_approved(&repo)?, signs(&repo)?, head_of(&repo)?));
        let (approved, verified, head) = look().map_err(|e: anyhow::Error| why_not(&e))?;
        // Taken before the run: an approval while it runs makes another set count, which this result
        // says nothing about.
        let agents = out == OutputMode::Agent && trigger == Trigger::Push;
        let key = agents
            .then(|| crate::pipeline::shared::key_of_push(&repo, ""))
            .flatten();
        // The pipeline ends by itself at the deadline. This is for what it can't cut short, such as
        // `setup`. Dropping the pipeline future on timeout kills every check's process tree (the runner
        // wraps each check in a job object / kill-on-drop), so nothing is left running.
        let run = super::runtime().block_on(async {
            tokio::time::timeout_at((deadline.at + WRAP_UP).into(), async {
                if verified {
                    let how = crate::verify::How {
                        approved,
                        ..Default::default()
                    };
                    crate::verify::run_verified_as(&repo, &head, opts, how)
                        .await
                        .map(Checked::Commit)
                } else {
                    run_pipeline_full(&repo, opts)
                        .await
                        .map(Checked::WorkingCopy)
                }
            })
            .await
        });
        let Ok(run) = run else {
            return no_report(&repo, &run_id, deadline);
        };
        // Both triggers hold a push or a pull request back.
        if let Ok(checked) = &run {
            let outcome = match checked {
                Checked::WorkingCopy(o) => o,
                Checked::Commit(run) => &run.outcome,
            };
            count_if_held(&repo, &head, &outcome.report, outcome.exit_code);
        }
        match run {
            Ok(Checked::WorkingCopy(o)) => {
                let summary = RunSummary {
                    exit_code: o.exit_code,
                    unchecked: o.report.lets_push_through(),
                    warned: worth_a_word(&o.report),
                    digest: digest_for_push(&o.report, out, &o.notes),
                };
                offer_later(&repo, &o.report, out == OutputMode::Agent);
                // Without a word to say, a green run stays silent.
                if summary.warned || summary.exit_code != 0 {
                    crate::main_branch::shown(&repo, &summary.digest);
                }
                let failed = o
                    .report
                    .checks
                    .iter()
                    .any(|c| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut));
                if let Some(key) = key.filter(|_| failed && !summary.holds(o.mode)) {
                    crate::pipeline::shared::leave_for_gits_hook(&repo, &key, &o.report.id.0);
                }
                Ok(summary)
            }
            Ok(Checked::Commit(run)) => {
                // Also a failed one: the pull request says so then.
                let sent = match crate::verify::save_for_sending(&repo, &head, &run) {
                    Ok(true) => crate::verify::outbox::start_sender(&repo, &head, remote),
                    Ok(false) => Ok(()),
                    Err(e) => Err(format!("{e:#}")),
                };
                if let Err(cause) = sent {
                    log_error("verify", cwd, "submit", &cause);
                }
                let o = &run.outcome;
                let mut digest = render(&o.report, out, &o.notes, false);
                // A push that is held needs only what to fix.
                let remarks = match o.exit_code {
                    0 => crate::verify::remarks(&run),
                    _ => Vec::new(),
                };
                for line in &remarks {
                    digest.push_str(line);
                    digest.push('\n');
                }
                let warned = worth_a_word(&o.report) || !remarks.is_empty();
                offer_later(&repo, &o.report, out == OutputMode::Agent);
                Ok(RunSummary {
                    exit_code: o.exit_code,
                    unchecked: o.report.lets_push_through(),
                    warned,
                    digest,
                })
            }
            Err(e) => match e.downcast_ref::<PipelineError>() {
                Some(PipelineError::NoChecks | PipelineError::NoCommits) => Ok(RunSummary {
                    exit_code: 0,
                    digest: String::new(),
                    warned: false,
                    unchecked: false,
                }),
                _ => Err(why_not(&e)),
            },
        }
    }

    fn start_detached_inner(
        &self,
        cwd: Option<&Path>,
        trigger: Trigger,
        remote: Option<&str>,
    ) -> Result<String, BackendError> {
        let repo = repo_to_check(cwd)?.ok_or("not a git repository")?;
        let verified = signs(&repo).map_err(|e| why_not(&e))?;
        let id = new_run_id();
        let dir = PreciPaths::for_repo(&repo).runs.join(&id);
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(dir.join(PUSHED_FROM), key(&repo.root)))
            .and_then(|()| std::fs::write(dir.join("started"), ""))
            .map_err(|e| e.to_string())?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut cmd = command(exe);
        cmd.arg(if verified { "verify" } else { "run" })
            .args(["--agent", "--run-id", &id])
            .current_dir(&repo.root);
        if !verified || has_approved(&repo).map_err(|e| why_not(&e))? {
            cmd.arg("--approved");
        }
        if !verified {
            // It decides about `clean: true`, too.
            cmd.arg(match trigger {
                Trigger::Push => "--for-push",
                Trigger::Pr => "--for-pr",
            });
        }
        if let Some(remote) = remote.filter(|_| verified) {
            cmd.args(["--remote", remote]);
        }
        repo.hand_over(&mut cmd);
        preci_core::proc::spawn_detached(&mut cmd).map_err(|e| e.to_string())?;
        Ok(id)
    }

    fn stop_status_inner(&self, cwd: Option<&Path>) -> Result<StopStatus, BackendError> {
        let Some(repo) = repo_to_check(cwd)? else {
            return Ok(StopStatus::Nothing);
        };
        if !has_commits(&repo)? {
            return Ok(StopStatus::Nothing);
        }
        // Nothing is left to push, so a run would come too late: whoever only read or answered
        // something isn't asked for one.
        if repo.not_committed().is_ok_and(|files| files.is_empty())
            && preci_agents::signoff::is_pushed(&repo, "HEAD").unwrap_or(false)
        {
            return Ok(StopStatus::Nothing);
        }
        let base = crate::resolve::read(repo.default_branch()).map_err(|e| why_not(&e))?;
        let base = base.unwrap_or_else(|| "HEAD".into());
        let changed = repo.changed_files(&base).map_err(|e| e.to_string())?;
        if changed.is_empty() {
            return Ok(StopStatus::Nothing);
        }
        let resolved = resolve_as(&repo, crate::resolve::resolve, crate::trust::admit_at_stop)?;
        let config = resolved.config;
        if config.checks.is_empty() {
            return match resolved.no_policy {
                Some(missing) if !missing.push_goes_ahead => {
                    Err(BackendError::Unknown(missing.to_string()))
                }
                _ => Ok(StopStatus::Nothing),
            };
        }
        let runs = PreciPaths::for_repo(&repo).runs;
        let green = checked_and_green(&runs, &config);
        // Asking git takes longer than reading the runs.
        let green = if green.is_empty() {
            false
        } else {
            // No run can count then, so to ask for another one would never end.
            let now = repo.files_id().map_err(|e| {
                BackendError::Unchecked(format!(
                    "git could not tell which files are there now, so preci doesn't know whether a passing run is about them ({e}). Run `git status`."
                ))
            })?;
            green.iter().any(|run| run.is_about(&now))
        };
        Ok(if green {
            StopStatus::Green
        } else {
            StopStatus::NeedsRun(config.mode)
        })
    }
}

/// The result of a push. A green one with nothing but tests that were not compared gets one line.
fn digest_for_push(report: &RunReport, out: OutputMode, notes: &[String]) -> String {
    if out == OutputMode::Human
        && report.exit_code() == 0
        && let Some(why) = &report.tests_not_compared
        && report.checks_notes == std::slice::from_ref(why)
    {
        let mut rest = report.clone();
        rest.checks_notes.clear();
        if !worth_a_word(&rest) {
            return format!("preci: the checks passed, but {why}\n");
        }
    }
    render(report, out, notes, false)
}

/// Whether a green run still has to be shown: a guard finding, shared checks that did not run or
/// are an old copy, a change to the checks that does not count, a check that runs what another one,
/// which is off, would run, or that no check at all runs on this computer.
fn worth_a_word(report: &RunReport) -> bool {
    let hosted = CheckStatus::Skipped(SkipReason::RemoteOnly);
    let nothing_here = report.checks.iter().all(|c| c.status == hosted);
    (nothing_here && !report.checks.is_empty())
        || !report.guard.is_empty()
        || report.shared_missing.is_some()
        || report.checks_change.is_some()
        || !report.checks_notes.is_empty()
        || !report.own_notes.is_empty()
        || report.off.iter().any(|off| !off.again.is_empty())
}

/// The checks of `config` that `report` says nothing about. A check that the run skipped is in
/// the report with its reason (paths untouched, another system, hosted only), so it is covered.
fn missing_checks<'a>(report: &RunReport, config: &'a Config) -> Vec<&'a str> {
    config
        .checks
        .keys()
        .map(String::as_str)
        .filter(|name| !report.checks.iter().any(|c| c.name == *name))
        .collect()
}

/// The newest run of exactly the files of `commit`, else the newest one, and the config that decides
/// whether signoff may take it: [`preci_agents::signoff::why_not`].
pub(crate) fn run_of(repo: &Repo, commit: &str) -> Result<Option<(RunReport, Config)>, String> {
    let paths = PreciPaths::for_repo(repo);
    if !paths.index_db.is_file() {
        return Ok(None);
    }
    let files = repo.tree_of(commit).map_err(|e| e.to_string())?;
    let mut runs = preci_index::Index::open(&paths.index_db)
        .and_then(|ix| ix.recent_reports(50))
        .map_err(|e| format!("{e:#}"))?;
    if runs.is_empty() {
        return Ok(None);
    }
    let same = |run: &RunReport| files.is_some() && run.tree == files;
    let run = runs.swap_remove(runs.iter().position(same).unwrap_or(0));
    let config = resolve_for_push(repo).map_err(|e| format!("{e:#}"))?.config;
    Ok(Some((run, config)))
}

/// The passing runs that cover every check of `config`. A run of only some checks
/// (`preci run --only`) does not count.
fn checked_and_green(runs: &Path, config: &Config) -> Vec<RunReport> {
    let Ok(entries) = std::fs::read_dir(runs) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let dir = e.path();
            let code = std::fs::read_to_string(dir.join("done")).ok()?;
            if !matches!(code.trim(), "0" | "1" | "2") || dir.join("error.txt").exists() {
                return None;
            }
            let report: RunReport =
                serde_json::from_slice(&std::fs::read(dir.join("report.json")).ok()?).ok()?;
            // Another run would not help: a person has to approve something, or the base is broken.
            if code.trim() != "0" && !report.only_old() {
                return None;
            }
            missing_checks(&report, config).is_empty().then_some(report)
        })
        .collect()
}

/// For `mode: async`: wait for the run the blocking hook just started, and wake the agent
/// (exit 2) when it fails. Editing meanwhile is what the mode is for, so a run whose checks passed
/// on files that have changed since is only mentioned.
///
/// `call` is the agent's id of the tool call. Without one, the newest run that a push of this
/// worktree started counts. The folder of runs is shared by all worktrees.
fn rewake(
    cwd: Option<&Path>,
    trigger: Trigger,
    since: SystemTime,
    call: Option<&str>,
) -> HookResponse {
    let go = || -> Result<HookResponse, String> {
        match CliBackend.mode(cwd, trigger) {
            Ok(Some(applies)) if applies.mode == Mode::Async => {}
            // The blocking hook reports a config problem.
            Ok(_)
            | Err(
                BackendError::Config(_) | BackendError::Unknown(_) | BackendError::Unchecked(_),
            ) => {
                return Ok(HookResponse::pass());
            }
            Err(BackendError::Internal(cause)) => return Err(cause),
        }
        let repo = repo_at(cwd)?.ok_or("not a git repository")?;
        let runs = PreciPaths::for_repo(&repo).runs;
        let cutoff = since - Duration::from_secs(5);
        let deadline = Instant::now() + RUN_TIMEOUT;
        // The blocking hook creates the run; give it time to appear.
        let find_until = Instant::now() + Duration::from_secs(60);
        let dir = loop {
            let found = match call {
                Some(call) => run_with(&runs, CALL, call, SystemTime::UNIX_EPOCH),
                None => run_with(&runs, PUSHED_FROM, &key(&repo.root), cutoff),
            };
            if let Some(d) = found {
                break d;
            }
            if Instant::now() > find_until {
                return Ok(HookResponse::pass());
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        while !dir.join("done").exists() {
            if crate::alive::is_gone(&dir) {
                return Err("the background run was stopped".into());
            }
            if Instant::now() > deadline {
                return Err("timed out waiting for the background run".into());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let code: i32 = std::fs::read_to_string(dir.join("done"))
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or(1);
        if code == 0 || dir.join("error.txt").exists() {
            return Ok(HookResponse::pass());
        }
        let report: RunReport = serde_json::from_slice(
            &std::fs::read(dir.join("report.json")).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let failed = report
            .checks
            .iter()
            .any(|c| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut));
        if let Some(what) = report.changed_during_run.summary()
            && !failed
            && !report.guard_blocked()
        {
            // Claude Code hands this over with the next turn; only exit 2 wakes the agent.
            return Ok(HookResponse::context(
                "PreToolUse",
                &format!(
                    "preci: {} in the background (run {}), but {what} meanwhile, so the result does not cover the code as it is now. Nothing failed. The next push is checked again, or run `preci run`.",
                    report.checks_summary(),
                    report.id.0
                ),
            ));
        }
        Ok(HookResponse::block(render(
            &report,
            OutputMode::Agent,
            &[],
            false,
        )))
    };
    go().unwrap_or_else(HookResponse::fail_open)
}

/// In the folder of a run that a push started: the worktree, as [`key`] names it.
const PUSHED_FROM: &str = "pushed-from";
/// In the same folder: the agent's id of the tool call with the push.
const CALL: &str = "tool-call";

/// The newest run since `cutoff` whose `file` holds `text`.
fn run_with(runs: &Path, file: &str, text: &str, cutoff: SystemTime) -> Option<PathBuf> {
    std::fs::read_dir(runs)
        .ok()?
        .flatten()
        .filter(|e| std::fs::read_to_string(e.path().join(file)).is_ok_and(|t| t == text))
        .filter_map(|e| {
            let t = std::fs::metadata(e.path().join("started"))
                .ok()?
                .modified()
                .ok()?;
            (t >= cutoff).then(|| (t, e.path()))
        })
        .max()
        .map(|(_, p)| p)
}

#[cfg(test)]
mod tests {
    use super::{Finished, append_capped, without_report};

    #[test]
    fn without_a_report_a_known_failure_holds_the_push() {
        let names = |all: &[&str]| all.iter().map(|n| (*n).to_string()).collect::<Vec<_>>();
        let checks = || names(&["lint", "unit", "e2e"]);
        let nothing = without_report(checks(), &Finished::default(), None, "over 25 minutes");
        assert!(nothing.unchecked, "{}", nothing.digest);
        assert!(nothing.digest.contains("Not finished: lint, unit, e2e."));
        assert!(nothing.digest.contains("The push goes ahead"));

        let required = without_report(checks(), &Finished::default(), Some("e2e"), "x");
        assert!(!required.unchecked, "{}", required.digest);
        let says = "The push is held: the shared rules require e2e.";
        assert!(required.digest.contains(says), "{}", required.digest);

        let mut finished = Finished {
            all: names(&["lint"]),
            failed: vec![],
        };
        let some = without_report(checks(), &finished, None, "over 25 minutes");
        assert!(some.unchecked && some.digest.contains("Not finished: unit, e2e."));

        finished.all.push("unit".into());
        finished.failed.push("unit".into());
        let held = without_report(checks(), &finished, None, "over 25 minutes");
        assert!(!held.unchecked, "{}", held.digest);
        assert!(held.digest.contains("failed: unit."), "{}", held.digest);
        assert!(
            held.digest.contains("Not finished: e2e."),
            "{}",
            held.digest
        );
        assert!(held.digest.contains("The push is held."), "{}", held.digest);
    }

    #[test]
    fn the_error_log_drops_its_oldest_half_at_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hook-errors.log");
        for i in 0..40 {
            append_capped(&path, &format!("line {i:03} xxxxxxxxxx\n"), 200);
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.len() <= 200 + 40, "{}", text.len());
        assert!(text.ends_with("line 039 xxxxxxxxxx\n"));
        assert!(text.lines().all(|l| l.starts_with("line ")), "{text}");
        assert!(!text.contains("line 000"));
    }
}
