//! Claude Code adapter: trigger matching, install/remove of settings, hook decisions.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use preci_agents::claude::hook::{
    Applies, BackendError, FAIL_OPEN_MESSAGE, Goes, HookBackend, HookResponse, LeftOut, Matched,
    RunSummary, StopStatus, Verdict, guarded, guarded_push, may_push, pre_tool_use,
    pre_tool_use_in_claude, stop,
};
use preci_agents::claude::{ClaudePart, Shell, find_trigger, is_trigger};
use preci_agents::{InstallCtx, apply, remove};
use preci_core::config::{Mode, Trigger};
use serde_json::{Value, json};

/// Another hook can put a program of its own in front of a command, as rtk does. A push that is
/// missed goes out unchecked and says nothing, so what is unknown counts as running the rest.
#[test]
fn a_push_behind_any_program_is_a_push() {
    for cmd in [
        "rtk git push",
        "rtk git status -sb; rtk git push",
        "/usr/local/bin/some-wrapper --quiet git push origin main",
        "timeout 60 git push",
        "timeout -k 5 60 git -C ../other push",
        "npx some-tool git push",
        "winpty C:\\tools\\git.exe push",
    ] {
        assert_eq!(is_trigger(cmd), Some(Trigger::Push), "{cmd}");
    }
    assert_eq!(is_trigger("rtk gh pr create --fill"), Some(Trigger::Pr));
    let found = find_trigger("rtk git -C ../other push up main", Shell::Posix).unwrap();
    assert_eq!(found.dir.as_deref(), Some("../other"));
    assert_eq!(found.remote.as_deref(), Some("up"));
    assert!(!found.alone);

    for cmd in [
        "echo git push",
        "rtk echo git push",
        "printf %s git push",
        "grep -rn git push docs",
        "rtk grep -rn git push docs",
        "rtk git status",
        "rtk git log --grep push",
        "timeout 60 git fetch",
        "git commit -m git push",
        "git log --grep git push",
        "gh issue list --search git push",
        "which git push",
    ] {
        assert_eq!(is_trigger(cmd), None, "{cmd}");
    }
}

#[test]
fn matches_push_variants() {
    for cmd in [
        "git push",
        "git -C \"my dir\" push origin x",
        "git -c a=b push",
        "npm test && git push",
        "git push; echo done",
        "echo hi | git push",
        "FOO=1 git push origin main",
        "git --no-pager push --force",
        "(cd x && git push)",
        "bash -c 'git push'",
        "git.exe push",
    ] {
        assert_eq!(is_trigger(cmd), Some(Trigger::Push), "{cmd}");
    }
    for cmd in [
        "gh pr create --fill",
        "gh pr create",
        "cd x; gh -R a/b pr create -t hi",
    ] {
        assert_eq!(is_trigger(cmd), Some(Trigger::Pr), "{cmd}");
    }
    for cmd in [
        "git pushd",
        "echo \"git push\"",
        "git status",
        "git commit -m 'git push'",
        "gh pr view",
        "ls",
        "",
        "git -C",
    ] {
        assert_eq!(is_trigger(cmd), None, "{cmd}");
    }
}

struct Env {
    _dir: tempfile::TempDir,
    ctx: InstallCtx,
    settings: PathBuf,
    claude: PathBuf,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(".claude")).unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let claude = fake_claude(&bin);
    let preci_exe = dir.path().join("bin").join("preci.exe");
    Env {
        settings: home.join(".claude").join("settings.json"),
        ctx: InstallCtx {
            home,
            config_dir: dir.path().join("cfg"),
            preci_exe,
            repo: None,
        },
        claude,
        _dir: dir,
    }
}

#[cfg(windows)]
fn fake_claude(bin: &Path) -> PathBuf {
    let p = bin.join("claude.cmd");
    fs::write(&p, "@exit /b 0\r\n").unwrap();
    p
}

#[cfg(unix)]
fn fake_claude(bin: &Path) -> PathBuf {
    let p = bin.join("claude");
    preci_testkit::write_program(&p, "#!/bin/sh\nexit 0\n");
    p
}

const USER_SETTINGS: &str = "{\n    \"theme\": \"dark\",\n    \"hooks\": {\n        \"PreToolUse\": [\n            {\"matcher\": \"Edit\", \"hooks\": [{\"type\": \"command\", \"command\": \"fmt\"}]}\n        ],\n        \"PostToolUse\": [\n            {\"matcher\": \"Write\", \"hooks\": []}\n        ]\n    }\n}\n";

#[test]
fn settings_roundtrip() {
    let e = env();
    fs::write(&e.settings, USER_SETTINGS).unwrap();
    let part = ClaudePart::with_cli(e.claude.to_string_lossy());
    apply(&[&part], &e.ctx, false).unwrap();
    assert_ne!(fs::read_to_string(&e.settings).unwrap(), USER_SETTINGS);
    assert!(e.ctx.home.join(".claude/skills/preci/SKILL.md").is_file());
    remove("claude", &e.ctx).unwrap();
    assert_eq!(fs::read(&e.settings).unwrap(), USER_SETTINGS.as_bytes());
    assert!(!e.ctx.home.join(".claude/skills/preci/SKILL.md").exists());
}

#[test]
fn roundtrip_when_settings_absent() {
    let e = env();
    let part = ClaudePart::with_cli(e.claude.to_string_lossy());
    apply(&[&part], &e.ctx, false).unwrap();
    assert!(e.settings.is_file());
    remove("claude", &e.ctx).unwrap();
    assert!(!e.settings.exists());
}

#[test]
fn add_preserves_existing_hooks() {
    let e = env();
    fs::write(&e.settings, USER_SETTINGS).unwrap();
    let part = ClaudePart::with_cli(e.claude.to_string_lossy());
    apply(&[&part], &e.ctx, false).unwrap();
    let v: Value = serde_json::from_slice(&fs::read(&e.settings).unwrap()).unwrap();
    assert_eq!(v["theme"], "dark");
    assert_eq!(v["hooks"]["PostToolUse"][0]["matcher"], "Write");
    let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre[0]["matcher"], "Edit");
    assert_eq!(pre[0]["hooks"][0]["command"], "fmt");
    let mine: Vec<&Value> = pre
        .iter()
        .filter(|g| g["matcher"] == "Bash|PowerShell")
        .collect();
    assert_eq!(mine.len(), 2, "a blocking hook and an async re-wake hook");
    let blocking = mine
        .iter()
        .find(|g| g["hooks"][0].get("asyncRewake").is_none())
        .unwrap();
    assert_eq!(blocking["hooks"][0]["timeout"], 1800);
    // exec form: the program and its arguments are separate, so no shell quoting is involved
    let exe = e.ctx.preci_exe.to_string_lossy().into_owned();
    assert_eq!(blocking["hooks"][0]["command"], exe.as_str());
    assert_eq!(
        blocking["hooks"][0]["args"],
        json!(["hook", "claude", "pre-tool-use"])
    );
    let rewake = mine
        .iter()
        .find(|g| g["hooks"][0].get("asyncRewake").is_some())
        .unwrap();
    assert_eq!(rewake["hooks"][0]["asyncRewake"], true);
    assert_eq!(
        rewake["hooks"][0]["args"],
        json!(["hook", "claude", "rewake"])
    );
    assert_eq!(
        v["hooks"]["Stop"][0]["hooks"][0]["args"],
        json!(["hook", "claude", "stop"])
    );
    // applying again does not duplicate
    apply(&[&part], &e.ctx, false).unwrap();
    let v2: Value = serde_json::from_slice(&fs::read(&e.settings).unwrap()).unwrap();
    assert_eq!(v, v2);
}

#[test]
fn plan_does_not_touch_claude_md() {
    let e = env();
    let part = ClaudePart::with_cli("claude");
    let edits = preci_agents::Part::plan(&part, &e.ctx).unwrap();
    for edit in edits {
        let name = edit.file.to_string_lossy().to_lowercase();
        assert!(!name.ends_with("claude.md"), "{name}");
    }
}

// ---- hook decisions with a fake backend ----

struct Fake {
    warned: bool,
    mode: Option<Mode>,
    exit: i32,
    calls: Mutex<Vec<&'static str>>,
    stop: StopStatus,
    fail: bool,
}

impl Fake {
    fn new(mode: Option<Mode>, exit: i32) -> Fake {
        Fake {
            warned: false,
            mode,
            exit,
            calls: Mutex::new(vec![]),
            stop: StopStatus::Nothing,
            fail: false,
        }
    }
    fn called(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

impl HookBackend for Fake {
    fn mode(&self, _: Option<&Path>, _: Trigger) -> Result<Option<Applies>, BackendError> {
        self.calls.lock().unwrap().push("mode");
        if self.fail {
            return Err("boom".into());
        }
        Ok(self.mode.map(Applies::from))
    }
    fn run(&self, _: Option<&Path>, _: Trigger) -> Result<RunSummary, BackendError> {
        self.calls.lock().unwrap().push("run");
        Ok(RunSummary {
            exit_code: self.exit,
            digest: "preci ✗ 1 of 1 checks failed\n".into(),
            warned: self.warned,
            unchecked: false,
        })
    }
    fn start_detached(&self, _: Option<&Path>, _: Trigger) -> Result<String, BackendError> {
        self.calls.lock().unwrap().push("detach");
        Ok("r_abc".into())
    }
    fn stop_status(&self, _: Option<&Path>) -> Result<StopStatus, BackendError> {
        self.calls.lock().unwrap().push("stop_status");
        Ok(self.stop)
    }
}

fn payload(tool: &str, command: &str) -> String {
    json!({"tool_name": tool, "tool_input": {"command": command}, "cwd": "."}).to_string()
}

#[test]
fn non_trigger_never_reaches_the_backend() {
    let b = Fake::new(Some(Mode::Block), 1);
    for p in [
        payload("Bash", "ls"),
        payload("Edit", "git push"),
        "not json".into(),
        String::new(),
        "{}".into(),
    ] {
        let r = pre_tool_use(&p, &b);
        assert_eq!(r.exit_code, 0);
        assert!(r.stderr.is_empty());
    }
    assert!(b.called().is_empty());
}

#[test]
fn block_mode_failure_exits_2_with_digest() {
    let b = Fake::new(Some(Mode::Block), 1);
    let r = pre_tool_use(&payload("Bash", "git push"), &b);
    assert_eq!(r.exit_code, 2);
    assert!(r.stderr.starts_with("preci ✗"), "{}", r.stderr);
    let r = pre_tool_use(&payload("PowerShell", "git push; echo"), &b);
    assert_eq!(r.exit_code, 2);
}

#[test]
fn green_and_warn_do_not_block() {
    let green = Fake::new(Some(Mode::Block), 0);
    assert_eq!(
        pre_tool_use(&payload("Bash", "git push"), &green).exit_code,
        0
    );
    let warn = Fake::new(Some(Mode::Warn), 1);
    let r = pre_tool_use(&payload("Bash", "git push"), &warn);
    assert_eq!(r.exit_code, 0);
    assert!(r.stdout.contains("preci ✗"), "{}", r.stdout);
    let none = Fake::new(None, 1);
    assert_eq!(
        pre_tool_use(&payload("Bash", "git push"), &none).exit_code,
        0
    );
    assert_eq!(none.called(), vec!["mode"]);
}

#[test]
fn async_mode_detaches_and_exits_0() {
    let b = Fake::new(Some(Mode::Async), 1);
    let r = pre_tool_use(&payload("Bash", "git push"), &b);
    assert_eq!(r.exit_code, 0);
    assert_eq!(b.called(), vec!["mode", "detach"]);
    assert!(r.stdout.contains("r_abc"), "{}", r.stdout);
}

/// Only Claude Code can be woken when the checks are done.
#[test]
fn async_mode_promises_a_word_later_only_where_one_comes() {
    let b = Fake::new(Some(Mode::Async), 1);
    let push = payload("Bash", "git push");
    let woken = pre_tool_use_in_claude(&push, &b).stdout;
    assert!(woken.contains("you will be told"), "{woken}");
    let other = pre_tool_use(&push, &b).stdout;
    assert!(!other.contains("will be told"), "{other}");
    assert!(other.contains("`preci wait r_abc`"), "{other}");
}

#[test]
fn an_error_of_preci_holds_a_push() {
    let mut b = Fake::new(Some(Mode::Block), 1);
    b.fail = true;
    let r = pre_tool_use(&payload("Bash", "git push"), &b);
    assert_eq!(r.exit_code, 2);
    assert_eq!(
        r.stderr,
        "preci: nothing could be checked, so this was blocked. boom. Push again. If it happens again, run `preci doctor`.\n"
    );
    assert_eq!(r.cause.as_deref(), Some("boom"));
}

#[test]
fn a_push_goes_ahead_only_for_a_reason() {
    let applies = |errors_pass| {
        Ok(Some(Applies {
            mode: Mode::Block,
            errors_pass,
        }))
    };
    let no_exception = || Ok(None);
    let passed = |_| Ok(Verdict::goes(Goes::Checked, ""));
    let broken = |_| Err(BackendError::Internal("git log failed".into()));
    let asked = |_| panic!("the first error decides");

    assert_eq!(
        may_push(applies(false), no_exception, passed).goes,
        Some(Goes::Checked)
    );
    assert_eq!(
        may_push(Ok(None), no_exception, asked).goes,
        Some(Goes::NotUsed)
    );
    let ci_only = may_push(applies(false), || Ok(Some("only CI".into())), asked);
    assert_eq!(
        (ci_only.goes, ci_only.text.as_str()),
        (Some(Goes::Decided), "only CI")
    );
    let decided = may_push(
        Err(BackendError::Unchecked("why".into())),
        no_exception,
        asked,
    );
    assert_eq!(decided.goes, Some(Goes::Decided));
    assert_eq!(decided.text, "preci: nothing was checked. why\n");

    let config = || Err(BackendError::Config("line 2".into()));
    assert_eq!(may_push(config(), no_exception, asked).goes, None);
    // This push may be what repairs it.
    assert_eq!(
        may_push(config(), || Ok(Some("CI".into())), asked).goes,
        Some(Goes::Decided)
    );
    for unknown in [BackendError::Unknown("git".into()), "boom".into()] {
        let held = may_push(Err(unknown), || panic!("not asked"), asked);
        assert_eq!((held.goes, held.stuck), (None, true));
    }
    assert_eq!(
        may_push(applies(false), || Err("boom".into()), asked).goes,
        None
    );
    let held = may_push(applies(false), no_exception, broken);
    assert_eq!((held.goes, held.stuck), (None, true));
    let let_through = may_push(applies(true), no_exception, broken);
    assert_eq!(let_through.goes, Some(Goes::Decided));
    assert!(let_through.text.starts_with("preci: nothing was checked."));
}

#[test]
fn a_push_is_held_by_a_panic_and_by_a_timeout() {
    let r = guarded_push(Duration::from_secs(5), || panic!("kaboom"));
    assert_eq!(r.exit_code, 2);
    assert!(r.stderr.contains("so this was blocked"), "{}", r.stderr);
    assert!(r.cause.unwrap().contains("kaboom"));
    let r = guarded_push(Duration::from_millis(50), || {
        std::thread::sleep(Duration::from_secs(5));
        HookResponse::pass()
    });
    assert_eq!(r.exit_code, 2);
}

/// Hooks that decide about no push.
#[test]
fn guarded_catches_panics_and_timeouts() {
    let r = guarded(Duration::from_secs(5), || panic!("kaboom"));
    assert_eq!(r.exit_code, 0);
    assert!(r.stderr.contains(FAIL_OPEN_MESSAGE));
    let r = guarded(Duration::from_millis(50), || {
        std::thread::sleep(Duration::from_secs(5));
        unreachable!()
    });
    assert_eq!(r.exit_code, 0);
    assert!(r.stderr.contains("not blocking"));
}

#[test]
fn stop_hook_blocks_only_in_block_mode() {
    let mut b = Fake::new(Some(Mode::Block), 0);
    b.stop = StopStatus::NeedsRun(Mode::Block);
    let r = stop("{\"cwd\": \".\"}", &b);
    assert_eq!(r.exit_code, 2);
    assert!(r.stderr.contains("preci run"), "{}", r.stderr);
    // already continuing because of a stop hook: print nothing, never loop
    let r = stop("{\"stop_hook_active\": true}", &b);
    assert_eq!(
        (r.exit_code, r.stdout.as_str(), r.stderr.as_str()),
        (0, "", "")
    );
    for mode in [Mode::Warn, Mode::Async] {
        b.stop = StopStatus::NeedsRun(mode);
        let r = stop("{}", &b);
        assert_eq!(r.exit_code, 0);
        assert!(r.stderr.is_empty());
        let v: Value = serde_json::from_str(r.stdout.trim()).unwrap();
        let out = v.as_object().unwrap();
        assert_eq!(out.len(), 1, "{v}");
        let h = v["hookSpecificOutput"].as_object().unwrap();
        assert_eq!(h.len(), 2, "{v}");
        assert_eq!(h["hookEventName"], "Stop");
        let ctx = h["additionalContext"].as_str().unwrap();
        assert!(ctx.contains("preci run") && !ctx.contains('\n'), "{ctx}");
        assert!(stop("{\"stop_hook_active\": true}", &b).stdout.is_empty());
    }
    b.stop = StopStatus::Green;
    let r = stop("{}", &b);
    assert_eq!((r.exit_code, r.stdout.is_empty()), (0, true));
}

#[test]
fn context_output_names_its_event_and_decides_nothing() {
    let warn = Fake::new(Some(Mode::Warn), 1);
    let r = pre_tool_use(&payload("Bash", "git push"), &warn);
    let v: Value = serde_json::from_str(r.stdout.trim()).unwrap();
    let h = v["hookSpecificOutput"].as_object().unwrap();
    assert_eq!(h["hookEventName"], "PreToolUse");
    assert!(h.contains_key("additionalContext"));
    assert!(!h.contains_key("permissionDecision"));
    let asyn = Fake::new(Some(Mode::Async), 1);
    let r = pre_tool_use(&payload("Bash", "git push"), &asyn);
    let v: Value = serde_json::from_str(r.stdout.trim()).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert!(v["hookSpecificOutput"].get("permissionDecision").is_none());
}

#[test]
fn fail_open_carries_a_cause() {
    let r = guarded(Duration::from_secs(5), || panic!("kaboom"));
    assert!(
        r.cause.as_deref().unwrap().contains("kaboom"),
        "{:?}",
        r.cause
    );
    let r = guarded(Duration::from_millis(30), || {
        std::thread::sleep(Duration::from_secs(3));
        HookResponse::pass()
    });
    assert!(r.cause.as_deref().unwrap().contains("timed out"));
    let mut b = Fake::new(Some(Mode::Block), 1);
    b.fail = true;
    let r = pre_tool_use(&payload("Bash", "git push"), &b);
    assert_eq!(r.cause.as_deref(), Some("boom"));
}

#[test]
fn git_dash_c_points_the_run_at_that_directory() {
    let m = find_trigger("git -C ../other push", Shell::Posix).unwrap();
    assert_eq!(m.dir.as_deref(), Some("../other"));
    assert_eq!(find_trigger("git push", Shell::Posix).unwrap().dir, None);
    let b = Fake::new(Some(Mode::Block), 0);
    let p =
        json!({"tool_name": "Bash", "tool_input": {"command": "git -C sub push"}, "cwd": "/repo"})
            .to_string();
    let matched = preci_agents::claude::hook::match_pre_tool_use(&p).unwrap();
    assert_eq!(matched.cwd, Some(PathBuf::from("/repo").join("sub")));
    let _ = b;
}

#[test]
fn matches_shell_syntax_variants() {
    for cmd in [
        "if true; then git push; fi",
        "while false; do git push; done",
        "! git push",
        "{ git push; }",
        "time git push",
        "echo `git push`",
        "echo \"$(git push)\"",
        "echo $(git push)",
        "echo x | xargs git push",
        "sudo git push",
        "sudo -u bob git push",
        "env -i git push",
        "env -i FOO=1 git push",
        "eval \"git push\"",
        "echo ok && eval 'gh pr create --fill'",
        "nohup git push &",
    ] {
        assert!(is_trigger(cmd).is_some(), "{cmd}");
    }
    for cmd in [
        "echo '`git push`'",
        "echo '$(git push)'",
        "echo \"`git status`\"",
        "eval \"git status\"",
        "sudo -u bob ls",
        "if git status; then echo hi; fi",
    ] {
        assert_eq!(is_trigger(cmd), None, "{cmd}");
    }
    // In PowerShell a backtick is an escape, not a command substitution.
    assert!(find_trigger("echo `git push`", Shell::PowerShell).is_none());
    assert!(find_trigger("echo \"$(git push)\"", Shell::PowerShell).is_some());
    assert!(find_trigger("git push; echo", Shell::PowerShell).is_some());
}

#[test]
fn mcp_is_registered_with_stdio_transport_and_scope() {
    let e = env();
    let part = ClaudePart::with_cli("claude");
    let edits = preci_agents::Part::plan(&part, &e.ctx).unwrap();
    let argv = edits
        .iter()
        .find_map(|ed| match &ed.kind {
            preci_agents::EditKind::Command { argv, undo } => Some((argv.clone(), undo.clone())),
            _ => None,
        })
        .unwrap();
    let exe = e.ctx.preci_exe.to_string_lossy().into_owned();
    assert_eq!(
        argv.0,
        [
            "claude",
            "mcp",
            "add",
            "--transport",
            "stdio",
            "--scope",
            "user",
            "preci",
            "--",
            exe.as_str(),
            "mcp"
        ]
    );
    assert_eq!(
        argv.1,
        ["claude", "mcp", "remove", "preci", "--scope", "user"]
    );
    // without the CLI the hooks and skill still install, and the MCP command is left out
    let part = ClaudePart::with_cli("claude").mcp(false);
    let edits = preci_agents::Part::plan(&part, &e.ctx).unwrap();
    assert!(
        edits
            .iter()
            .all(|ed| !matches!(ed.kind, preci_agents::EditKind::Command { .. }))
    );
    assert_eq!(edits.len(), 4);
}

#[test]
fn invalid_settings_json_is_refused_and_left_alone() {
    let e = env();
    let bad = "{ // a comment\n \"theme\": \"dark\", }\n";
    fs::write(&e.settings, bad).unwrap();
    let part = ClaudePart::with_cli(e.claude.to_string_lossy());
    let err = apply(&[&part], &e.ctx, false).unwrap_err().to_string();
    assert!(err.contains("not valid JSON"), "{err}");
    assert_eq!(fs::read_to_string(&e.settings).unwrap(), bad);
}

#[test]
fn the_push_remote_is_the_first_plain_word_after_push() {
    let remote = |c: &str| find_trigger(c, Shell::Posix).unwrap().remote;
    assert_eq!(remote("git push"), None);
    assert_eq!(remote("git push origin main"), Some("origin".into()));
    assert_eq!(remote("git push -u upstream HEAD"), Some("upstream".into()));
    assert_eq!(
        remote("git -C sub push --force-with-lease=x origin main"),
        Some("origin".into())
    );
    assert_eq!(
        remote("git push -o ci.skip --tags fork"),
        Some("fork".into()),
        "-o takes a value"
    );
    assert_eq!(remote("git push --repo=other"), Some("other".into()));
    assert_eq!(remote("git push --repo other main"), Some("other".into()));
    assert_eq!(remote("gh pr create"), None);
}

/// A green run of files that are not all in the commit.
struct Uncommitted {
    mode: Mode,
    holds: bool,
}

impl HookBackend for Uncommitted {
    fn mode(&self, _: Option<&Path>, _: Trigger) -> Result<Option<Applies>, BackendError> {
        Ok(Some(self.mode.into()))
    }
    fn run(&self, _: Option<&Path>, _: Trigger) -> Result<RunSummary, BackendError> {
        Ok(RunSummary {
            exit_code: 0,
            digest: "all green\n".into(),
            warned: false,
            unchecked: false,
        })
    }
    fn start_detached(&self, _: Option<&Path>, _: Trigger) -> Result<String, BackendError> {
        Ok("r_abc".into())
    }
    fn stop_status(&self, _: Option<&Path>) -> Result<StopStatus, BackendError> {
        Ok(StopStatus::Nothing)
    }
    fn left_out(&self, _: Option<&Path>, _: &[String]) -> Result<Option<LeftOut>, BackendError> {
        Ok(Some(LeftOut {
            text: "a.txt is not committed\n".into(),
            holds: self.holds,
        }))
    }
    fn after_green_push(&self, _: Option<&Path>, _: &Matched) -> Result<Option<String>, String> {
        assert!(!self.holds, "a push that is held is not signed off");
        Ok(None)
    }
}

#[test]
fn a_push_without_the_fix_that_made_it_green_is_held() {
    let answer = |mode, holds, command: &str| {
        pre_tool_use(&payload("Bash", command), &Uncommitted { mode, holds })
    };
    let r = answer(Mode::Block, true, "git push origin main");
    assert_eq!(r.exit_code, 2);
    assert_eq!(r.stderr, "a.txt is not committed\n");
    // Only said: `warn` holds nothing, and neither does other work.
    for (mode, holds) in [(Mode::Warn, true), (Mode::Block, false)] {
        let r = answer(mode, holds, "git push origin main");
        assert_eq!((r.exit_code, r.stderr.as_str()), (0, ""));
        assert!(r.stdout.contains("a.txt is not committed"), "{}", r.stdout);
        assert!(!r.stdout.contains("all green"), "{}", r.stdout);
    }
}

#[test]
fn a_commit_before_the_push_may_still_take_the_fix_along() {
    let b = Uncommitted {
        mode: Mode::Block,
        holds: false,
    };
    let r = pre_tool_use(
        &payload("Bash", "git commit -am fmt && git push origin main"),
        &b,
    );
    assert_eq!((r.exit_code, r.stdout.as_str()), (0, ""));
}

/// Records what the hook asked of it, and answers a green run.
struct Greens {
    mode: Mode,
    calls: Mutex<Vec<String>>,
    exit: i32,
}

impl HookBackend for Greens {
    fn mode(&self, _: Option<&Path>, _: Trigger) -> Result<Option<Applies>, BackendError> {
        Ok(Some(self.mode.into()))
    }
    fn run(&self, _: Option<&Path>, _: Trigger) -> Result<RunSummary, BackendError> {
        self.calls.lock().unwrap().push("run".into());
        Ok(RunSummary {
            exit_code: self.exit,
            digest: "d".into(),
            warned: false,
            unchecked: false,
        })
    }
    fn start_detached(&self, _: Option<&Path>, _: Trigger) -> Result<String, BackendError> {
        self.calls.lock().unwrap().push("detach".into());
        Ok("r_abc".into())
    }
    fn stop_status(&self, _: Option<&Path>) -> Result<StopStatus, BackendError> {
        Ok(StopStatus::Nothing)
    }
    fn after_green_push(&self, _: Option<&Path>, push: &Matched) -> Result<Option<String>, String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("green:{}", push.remote.as_deref().unwrap_or("-")));
        Ok(None)
    }
}

#[test]
fn a_green_push_run_calls_after_green_push_with_the_remote() {
    for mode in [Mode::Block, Mode::Warn] {
        let b = Greens {
            mode,
            calls: Mutex::default(),
            exit: 0,
        };
        let r = pre_tool_use(&payload("Bash", "git push origin main"), &b);
        assert_eq!(r.exit_code, 0);
        assert_eq!(*b.calls.lock().unwrap(), ["run", "green:origin"]);
    }
}

#[test]
fn red_runs_prs_and_async_never_call_after_green_push() {
    let red = Greens {
        mode: Mode::Warn,
        calls: Mutex::default(),
        exit: 1,
    };
    pre_tool_use(&payload("Bash", "git push origin main"), &red);
    assert_eq!(*red.calls.lock().unwrap(), ["run"]);

    let pr = Greens {
        mode: Mode::Block,
        calls: Mutex::default(),
        exit: 0,
    };
    pre_tool_use(&payload("Bash", "gh pr create"), &pr);
    assert_eq!(*pr.calls.lock().unwrap(), ["run"]);

    let asy = Greens {
        mode: Mode::Async,
        calls: Mutex::default(),
        exit: 0,
    };
    pre_tool_use(&payload("Bash", "git push"), &asy);
    assert_eq!(*asy.calls.lock().unwrap(), ["detach"]);
}

#[test]
fn a_green_run_with_guard_warnings_shows_the_digest_and_does_not_block() {
    let mut b = Fake::new(Some(Mode::Block), 0);
    b.warned = true;
    let r = pre_tool_use(&payload("Bash", "git push"), &b);
    assert_eq!((r.exit_code, r.stderr.as_str()), (0, ""));
    assert!(r.stdout.contains("additionalContext"), "{}", r.stdout);
}

#[test]
fn a_guard_block_stops_the_push_whatever_the_mode() {
    for mode in [Mode::Block, Mode::Warn] {
        let b = Fake::new(Some(mode), 2);
        assert_eq!(pre_tool_use(&payload("Bash", "git push"), &b).exit_code, 2);
    }
}

#[test]
fn a_push_names_the_local_refs_it_sends() {
    let sources = |c: &str| find_trigger(c, Shell::Posix).unwrap().sources;
    assert!(sources("git push").is_empty());
    assert!(sources("git push origin").is_empty());
    assert_eq!(sources("git push -u origin feat"), ["feat"]);
    assert_eq!(
        sources("git push origin main +other:renamed"),
        ["main", "other"]
    );
    assert_eq!(sources("git push origin tag v1"), ["v1"]);
    assert_eq!(sources("git push origin main 2>&1 | tail"), ["main"]);
    assert_eq!(sources("git push origin main > log"), ["main"]);
    assert!(sources("git push origin --delete other").is_empty());
    assert!(sources("git push origin :other").is_empty());
}

#[test]
fn a_push_stands_alone_when_nothing_before_or_in_it_changes_what_goes_out() {
    let alone = |c: &str| find_trigger(c, Shell::Posix).unwrap().alone;
    for command in [
        "git push",
        "git push -u origin feat",
        "git -C app push",
        "git push 2>&1 | tail -5",
        "git push && echo done",
        "gh pr create --fill",
    ] {
        assert!(alone(command), "{command}");
    }
    for command in [
        "git commit -am x && git push",
        "git push && git commit -am x && git push",
        "cd ../other && git push",
        "bash -c 'git add -A; git push'",
        "git push origin $(make branch)",
        "GIT_DIR=../other/.git git push",
        "git --git-dir ../other/.git push",
        "git push --all",
        "git push --mirror",
        "git push --follow-tags",
        "gh pr create -R acme/other --fill",
    ] {
        assert!(!alone(command), "{command}");
    }
}

/// A run that is no pass and doesn't hold the push: something was already broken, or not checked.
struct NoPass(Uncommitted);

impl HookBackend for NoPass {
    fn mode(&self, cwd: Option<&Path>, trigger: Trigger) -> Result<Option<Applies>, BackendError> {
        self.0.mode(cwd, trigger)
    }
    fn run(&self, _: Option<&Path>, _: Trigger) -> Result<RunSummary, BackendError> {
        Ok(RunSummary {
            exit_code: 1,
            digest: "nothing new found\n".into(),
            warned: false,
            unchecked: true,
        })
    }
    fn start_detached(&self, cwd: Option<&Path>, trigger: Trigger) -> Result<String, BackendError> {
        self.0.start_detached(cwd, trigger)
    }
    fn stop_status(&self, cwd: Option<&Path>) -> Result<StopStatus, BackendError> {
        self.0.stop_status(cwd)
    }
    fn left_out(
        &self,
        cwd: Option<&Path>,
        sources: &[String],
    ) -> Result<Option<LeftOut>, BackendError> {
        self.0.left_out(cwd, sources)
    }
}

#[test]
fn a_push_that_goes_ahead_without_a_pass_is_asked_what_it_leaves_out() {
    for holds in [true, false] {
        let backend = NoPass(Uncommitted {
            mode: Mode::Block,
            holds,
        });
        let r = pre_tool_use(&payload("Bash", "git push origin main"), &backend);
        let said = format!("{}{}", r.stdout, r.stderr);
        assert_eq!(r.exit_code, if holds { 2 } else { 0 }, "{said}");
        assert!(said.contains("a.txt is not committed"), "{said}");
        assert!(said.contains("nothing new found"), "{said}");
    }
}

/// A repo without checks: what is said about the push, or why nobody can tell.
struct NoChecks(Result<Option<String>, BackendError>);

impl HookBackend for NoChecks {
    fn mode(&self, _: Option<&Path>, _: Trigger) -> Result<Option<Applies>, BackendError> {
        Ok(None)
    }
    fn nothing_note(&self, _: Option<&Path>, _: Trigger) -> Result<Option<String>, BackendError> {
        self.0.clone()
    }
    fn run(&self, _: Option<&Path>, _: Trigger) -> Result<RunSummary, BackendError> {
        panic!("there is nothing to run")
    }
    fn start_detached(&self, _: Option<&Path>, _: Trigger) -> Result<String, BackendError> {
        panic!("there is nothing to run")
    }
    fn stop_status(&self, _: Option<&Path>) -> Result<StopStatus, BackendError> {
        Ok(StopStatus::Nothing)
    }
}

#[test]
fn a_push_without_any_check_says_so() {
    let push = payload("Bash", "git push");
    let said = pre_tool_use(&push, &NoChecks(Ok(Some("no check here\n".into()))));
    assert_eq!(said.exit_code, 0);
    assert!(said.stdout.contains("no check here"), "{}", said.stdout);
    let chosen = pre_tool_use(&push, &NoChecks(Ok(None)));
    assert_eq!((chosen.exit_code, chosen.stdout.as_str()), (0, ""));
    let unknown = NoChecks(Err(BackendError::Unknown("git".into())));
    assert_eq!(pre_tool_use(&push, &unknown).exit_code, 2);
}

/// A run that fails, with something said before its digest.
struct Offers {
    exit: i32,
    offered: Mutex<Vec<String>>,
}

impl HookBackend for Offers {
    fn mode(&self, _: Option<&Path>, _: Trigger) -> Result<Option<Applies>, BackendError> {
        Ok(Some(Mode::Warn.into()))
    }
    fn run(&self, _: Option<&Path>, _: Trigger) -> Result<RunSummary, BackendError> {
        Ok(RunSummary {
            exit_code: self.exit,
            digest: "digest\n".into(),
            warned: false,
            unchecked: false,
        })
    }
    fn start_detached(&self, _: Option<&Path>, _: Trigger) -> Result<String, BackendError> {
        Ok("r_abc".into())
    }
    fn stop_status(&self, _: Option<&Path>) -> Result<StopStatus, BackendError> {
        Ok(StopStatus::Nothing)
    }
    fn unchecked_note(
        &self,
        _: Option<&Path>,
        _: &[String],
    ) -> Result<Option<String>, BackendError> {
        Ok(Some("note".into()))
    }
    fn under(&self, text: String) -> String {
        self.offered.lock().unwrap().push(text.clone());
        format!("{text}offer\n")
    }
}

#[test]
fn a_line_under_the_result_is_added_after_all_else_and_only_where_the_run_speaks() {
    for (exit, asked) in [(1, vec!["note\ndigest\n"]), (0, vec![])] {
        let b = Offers {
            exit,
            offered: Mutex::default(),
        };
        let r = pre_tool_use(&payload("Bash", "git push origin main"), &b);
        assert_eq!(*b.offered.lock().unwrap(), asked);
        assert_eq!(r.stdout.contains("offer"), exit != 0, "{}", r.stdout);
    }
}

#[test]
fn a_no_on_stdout_is_found_in_the_words_of_each_agent() {
    let answer = |body: serde_json::Value| HookResponse {
        stdout: format!("{body}\n"),
        ..HookResponse::pass()
    };
    let no = Some("why".to_string());
    for body in [
        serde_json::json!({"decision": "block", "reason": "why"}),
        serde_json::json!({"permission": "deny", "agent_message": "why"}),
        serde_json::json!({"permissionDecision": "deny", "permissionDecisionReason": "why"}),
        serde_json::json!({"hookSpecificOutput":
            {"permissionDecision": "deny", "permissionDecisionReason": "why"}}),
    ] {
        assert_eq!(answer(body.clone()).refusal(), no, "{body}");
    }
    let allowed = serde_json::json!({"hookSpecificOutput":
        {"permissionDecision": "allow", "permissionDecisionReason": "why"}});
    assert_eq!(answer(allowed).refusal(), None);
    assert_eq!(HookResponse::context("PreToolUse", "text").refusal(), None);
}
