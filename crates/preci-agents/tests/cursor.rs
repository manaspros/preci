//! Cursor adapter (beta): hook output and install/remove.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use preci_agents::claude::hook::{
    Applies, BackendError, HookBackend, HookResponse, RunSummary, StopStatus, guarded,
    guarded_push, pre_tool_use, stop,
};
use preci_agents::cursor::{CursorPart, claude_payload, claude_stop_payload, finish, finish_stop};
use preci_agents::{InstallCtx, Part, apply, remove};
use preci_core::config::{Mode, Trigger};
use serde_json::{Value, json};

#[derive(Clone, Copy)]
enum Behave {
    Fail,
    Pass,
    Panic,
}

struct Backend(Behave);

impl HookBackend for Backend {
    fn mode(&self, _: Option<&Path>, _: Trigger) -> Result<Option<Applies>, BackendError> {
        if matches!(self.0, Behave::Panic) {
            panic!("boom");
        }
        Ok(Some(Mode::Block.into()))
    }
    fn run(&self, _: Option<&Path>, _: Trigger) -> Result<RunSummary, BackendError> {
        let fail = matches!(self.0, Behave::Fail);
        Ok(RunSummary {
            exit_code: i32::from(fail),
            digest: if fail {
                "NEW failure: tests::a".into()
            } else {
                String::new()
            },
            warned: false,
            unchecked: false,
        })
    }
    fn start_detached(&self, _: Option<&Path>, _: Trigger) -> Result<String, BackendError> {
        Ok("r_1".into())
    }
    fn stop_status(&self, _: Option<&Path>) -> Result<StopStatus, BackendError> {
        Ok(match self.0 {
            Behave::Fail => StopStatus::NeedsRun(Mode::Block),
            Behave::Pass => StopStatus::Nothing,
            Behave::Panic => panic!("boom"),
        })
    }
}

fn payload(command: &str) -> String {
    json!({"hook_event_name": "beforeShellExecution", "command": command,
           "cwd": "", "workspace_roots": ["/repo"]})
    .to_string()
}

fn hook(stdin: &str, behave: Behave) -> HookResponse {
    let claude = claude_payload(stdin);
    finish(guarded_push(Duration::from_secs(30), move || {
        pre_tool_use(&claude, &Backend(behave))
    }))
}

#[test]
fn cursor_push_with_failure_denies_with_digest() {
    let r = hook(&payload("git push"), Behave::Fail);
    assert_eq!(r.exit_code, 0);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(v["permission"], "deny");
    assert!(
        v["agent_message"]
            .as_str()
            .unwrap()
            .contains("NEW failure: tests::a")
    );
    assert!(v["user_message"].as_str().unwrap().contains("preci"));
}

#[test]
fn cursor_payload_uses_the_workspace_root_when_cwd_is_empty() {
    let v: Value = serde_json::from_str(&claude_payload(&payload("git push"))).unwrap();
    assert_eq!(v["cwd"], "/repo");
    assert_eq!(v["tool_input"]["command"], "git push");
}

#[test]
fn cursor_always_prints_valid_json() {
    let cases = [
        (payload("git push"), Behave::Pass),
        (payload("git push"), Behave::Fail),
        (payload("git status"), Behave::Fail),
        ("not json".to_string(), Behave::Fail),
        (String::new(), Behave::Fail),
        (payload("git push"), Behave::Panic),
    ];
    for (i, (stdin, behave)) in cases.into_iter().enumerate() {
        let r = hook(&stdin, behave);
        assert_eq!(r.exit_code, 0, "case {i}");
        let v: Value = serde_json::from_str(&r.stdout).unwrap();
        // Checks that failed, and a crash.
        let expected = if [1, 5].contains(&i) { "deny" } else { "allow" };
        assert_eq!(v["permission"], expected, "case {i}");
    }
}

#[test]
fn cursor_is_asked_for_a_run_once_when_a_turn_is_done() {
    let answer = |status: &str, loops: u64, behave: Behave| {
        let stdin = json!({"status": status, "loop_count": loops, "workspace_roots": ["/repo"]});
        let claude = claude_stop_payload(&stdin.to_string());
        let r = finish_stop(guarded(Duration::from_secs(30), move || {
            stop(&claude, &Backend(behave))
        }));
        assert_eq!(r.exit_code, 0);
        serde_json::from_str::<Value>(&r.stdout).unwrap()
    };
    let asked = answer("completed", 0, Behave::Fail);
    let text = asked["followup_message"].as_str().unwrap();
    assert!(text.contains("preci run --agent"), "{text}");
    for quiet in [
        answer("completed", 1, Behave::Fail),
        answer("aborted", 0, Behave::Fail),
        answer("error", 0, Behave::Fail),
        answer("completed", 0, Behave::Pass),
        answer("completed", 0, Behave::Panic),
    ] {
        assert_eq!(quiet, json!({}));
    }
    let nonsense: Value = serde_json::from_str(&claude_stop_payload("nonsense")).unwrap();
    assert_eq!(nonsense["stop_hook_active"], true);
}

struct Env {
    _dir: tempfile::TempDir,
    ctx: InstallCtx,
    cursor_home: PathBuf,
}

fn env(exe: Option<&str>) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let cursor_home = home.join(".cursor");
    fs::create_dir_all(&cursor_home).unwrap();
    Env {
        ctx: InstallCtx {
            home,
            config_dir: dir.path().join("cfg"),
            preci_exe: exe.map_or_else(|| PathBuf::from("/opt/preci/preci"), PathBuf::from),
            repo: None,
        },
        cursor_home,
        _dir: dir,
    }
}

fn part(e: &Env, windows: bool) -> CursorPart {
    CursorPart::new()
        .with_cursor_home(&e.cursor_home)
        .windows(windows)
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

const HOOKS: &str = "{\n    \"version\": 1,\n    \"hooks\": {\n        \"beforeShellExecution\": [\n            {\"command\": \"lint\"}\n        ]\n    }\n}\n";
const MCP: &str = "{\"mcpServers\":{\"other\":{\"command\":\"npx\"}}}";

#[test]
fn cursor_add_then_remove_restores_bytes() {
    let e = env(None);
    let hooks = e.cursor_home.join("hooks.json");
    let mcp = e.cursor_home.join("mcp.json");
    fs::write(&hooks, HOOKS).unwrap();
    fs::write(&mcp, MCP).unwrap();

    apply(&[&part(&e, false)], &e.ctx, false).unwrap();
    apply(&[&part(&e, false)], &e.ctx, false).unwrap();

    let v = read_json(&hooks);
    let entries = v["hooks"]["beforeShellExecution"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "user's hook plus one of preci's");
    assert_eq!(entries[1]["matcher"], "git|gh");
    assert_eq!(entries[1]["timeout"], 1560);
    assert!(entries[1].get("failClosed").is_none());
    assert_eq!(
        entries[1]["command"],
        "\"/opt/preci/preci\" hook cursor before-shell-execution"
    );
    assert_eq!(
        v["hooks"]["stop"],
        json!([{"command": "\"/opt/preci/preci\" hook cursor stop", "timeout": 60}])
    );
    assert_eq!(
        read_json(&mcp)["mcpServers"]["preci"]["args"],
        json!(["mcp"])
    );

    remove("cursor", &e.ctx).unwrap();
    assert_eq!(fs::read_to_string(&hooks).unwrap(), HOOKS);
    assert_eq!(fs::read_to_string(&mcp).unwrap(), MCP);
}

#[test]
fn cursor_creates_and_deletes_missing_files() {
    let e = env(None);
    apply(&[&part(&e, false)], &e.ctx, false).unwrap();
    assert_eq!(read_json(&e.cursor_home.join("hooks.json"))["version"], 1);
    apply(&[&part(&e, false)], &e.ctx, false).unwrap();
    remove("cursor", &e.ctx).unwrap();
    assert!(!e.cursor_home.join("hooks.json").exists());
    assert!(!e.cursor_home.join("mcp.json").exists());
}

#[test]
fn cursor_remove_keeps_version_for_hooks_the_user_added() {
    let e = env(None);
    let hooks = e.cursor_home.join("hooks.json");
    apply(&[&part(&e, false)], &e.ctx, false).unwrap();
    let mut v = read_json(&hooks);
    v["hooks"]["stop"] = json!([{"command": "mine"}]);
    fs::write(&hooks, serde_json::to_string_pretty(&v).unwrap()).unwrap();

    remove("cursor", &e.ctx).unwrap();
    assert_eq!(
        read_json(&hooks),
        json!({"version": 1, "hooks": {"stop": [{"command": "mine"}]}})
    );
}

#[test]
fn windows_path_with_spaces_is_refused_and_plain_paths_work() {
    let e = env(Some("C:\\Program Files\\preci\\preci.exe"));
    let err = apply(&[&part(&e, true)], &e.ctx, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("without spaces"), "{err}");
    assert!(err.ends_with("`preci add cursor`."), "{err}");
    assert!(!e.cursor_home.join("hooks.json").exists());
    assert!(!e.cursor_home.join("mcp.json").exists());

    let e = env(Some("C:\\tools\\preci\\preci.exe"));
    apply(&[&part(&e, true)], &e.ctx, false).unwrap();
    assert_eq!(
        read_json(&e.cursor_home.join("hooks.json"))["hooks"]["beforeShellExecution"][0]["command"],
        "C:/tools/preci/preci.exe hook cursor before-shell-execution"
    );
}

#[test]
fn cursor_is_marked_beta() {
    let part = CursorPart::new();
    assert_eq!(part.name(), "cursor");
    assert!(part.describe().contains("(beta)"));
}
