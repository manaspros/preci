//! Copilot CLI adapter: hook output and install/remove.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use preci_agents::claude::hook::{
    Applies, BackendError, HookBackend, HookResponse, RunSummary, StopStatus, guarded,
    guarded_push, pre_tool_use, stop,
};
use preci_agents::copilot::{CopilotPart, claude_payload, finish_pre_tool_use, finish_stop};
use preci_agents::{InstallCtx, apply, remove};
use preci_core::config::{Mode, Trigger};
use serde_json::{Value, json};

#[derive(Clone, Copy)]
enum Behave {
    Fail,
    Pass,
    Error,
    Panic,
    Hang,
}

struct Backend(Behave);

impl HookBackend for Backend {
    fn mode(&self, _: Option<&Path>, _: Trigger) -> Result<Option<Applies>, BackendError> {
        match self.0 {
            Behave::Error => Err("boom".into()),
            Behave::Panic => panic!("boom"),
            Behave::Hang => {
                std::thread::sleep(Duration::from_secs(5));
                Ok(None)
            }
            Behave::Fail | Behave::Pass => Ok(Some(Mode::Block.into())),
        }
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
        match self.0 {
            Behave::Panic => panic!("boom"),
            Behave::Fail => Ok(StopStatus::NeedsRun(Mode::Block)),
            _ => Ok(StopStatus::Green),
        }
    }
}

fn payload(command: &str) -> String {
    json!({"hook_event_name": "PreToolUse", "session_id": "s", "cwd": "/repo",
           "tool_name": "Bash", "tool_input": {"command": command}})
    .to_string()
}

/// The way the CLI calls the adapter: translate, decide under the guard, translate back.
fn hook(stdin: &str, behave: Behave, timeout: Duration) -> HookResponse {
    let claude = claude_payload(stdin);
    finish_pre_tool_use(guarded_push(timeout, move || {
        pre_tool_use(&claude, &Backend(behave))
    }))
}

const LONG: Duration = Duration::from_secs(30);

#[test]
fn copilot_push_with_failure_denies_with_digest() {
    let r = hook(&payload("git push"), Behave::Fail, LONG);
    assert_eq!(r.exit_code, 0);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(v["permissionDecision"], "deny");
    assert!(
        v["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains("NEW failure: tests::a")
    );
}

#[test]
fn copilot_tool_input_as_a_json_string_is_read() {
    let stdin = json!({"tool_name": "Bash", "cwd": "/repo",
                       "tool_input": "{\"command\":\"git push\"}"})
    .to_string();
    let r = hook(&stdin, Behave::Fail, LONG);
    assert!(r.stdout.contains("deny"), "{}", r.stdout);
}

#[test]
fn copilot_non_push_passes_silently() {
    for stdin in [
        payload("ls -la"),
        payload("echo git push"),
        "not json".to_string(),
        json!({"tool_name": "view", "tool_input": {}}).to_string(),
    ] {
        let r = hook(&stdin, Behave::Fail, LONG);
        assert_eq!((r.exit_code, r.stdout.as_str()), (0, ""), "{stdin}");
    }
    let green = hook(&payload("git push"), Behave::Pass, LONG);
    assert_eq!((green.exit_code, green.stdout.as_str()), (0, ""));
}

#[test]
fn copilot_crash_denies_the_push() {
    for (behave, timeout) in [
        (Behave::Panic, LONG),
        (Behave::Error, LONG),
        (Behave::Hang, Duration::from_millis(100)),
    ] {
        let r = hook(&payload("git push"), behave, timeout);
        assert_eq!(r.exit_code, 0);
        assert!(r.stdout.contains("deny"), "{}", r.stdout);
        assert!(r.stdout.contains("so this was blocked"), "{}", r.stdout);
        assert!(r.cause.is_some());
    }
}

#[test]
fn copilot_stop_output() {
    let run = |behave| {
        finish_stop(guarded(LONG, move || {
            stop(&claude_payload("{\"cwd\":\"/repo\"}"), &Backend(behave))
        }))
    };
    let blocked = run(Behave::Fail);
    assert_eq!(blocked.exit_code, 0);
    let v: Value = serde_json::from_str(&blocked.stdout).unwrap();
    assert_eq!(v["decision"], "block");
    assert!(v["reason"].as_str().unwrap().contains("preci run"));
    for behave in [Behave::Pass, Behave::Panic] {
        let r = run(behave);
        assert_eq!((r.exit_code, r.stdout.as_str()), (0, ""));
    }
}

struct Env {
    _dir: tempfile::TempDir,
    ctx: InstallCtx,
    copilot_home: PathBuf,
}

fn env(exe: Option<&str>) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let copilot_home = home.join(".copilot");
    fs::create_dir_all(copilot_home.join("hooks")).unwrap();
    Env {
        ctx: InstallCtx {
            home,
            config_dir: dir.path().join("cfg"),
            preci_exe: exe.map_or_else(|| dir.path().join("bin").join("preci"), PathBuf::from),
            repo: None,
        },
        copilot_home,
        _dir: dir,
    }
}

fn part(e: &Env) -> CopilotPart {
    CopilotPart::new().with_copilot_home(&e.copilot_home)
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn copilot_add_then_remove_restores_bytes() {
    let e = env(None);
    let mcp = e.copilot_home.join("mcp-config.json");
    let other = e.copilot_home.join("hooks").join("mine.json");
    let preci = e.copilot_home.join("hooks").join("preci.json");
    let mcp_text =
        "{\r\n    \"mcpServers\": {\r\n        \"other\": {\"type\": \"local\"}\r\n    }\r\n}\r\n";
    let other_text = "{\"version\":1,\"hooks\":{}}";
    fs::write(&mcp, mcp_text).unwrap();
    fs::write(&other, other_text).unwrap();

    apply(&[&part(&e)], &e.ctx, false).unwrap();
    apply(&[&part(&e)], &e.ctx, false).unwrap();

    let v = read_json(&preci);
    assert_eq!(v["version"], 1);
    for (event, sub) in [("PreToolUse", "pre-tool-use"), ("Stop", "stop")] {
        let entries = v["hooks"][event].as_array().unwrap();
        assert_eq!(entries.len(), 1, "no duplicates");
        assert_eq!(entries[0]["type"], "command");
        assert_eq!(entries[0]["exec"], e.ctx.preci_exe.to_str().unwrap());
        assert_eq!(entries[0]["args"], json!(["hook", "copilot", sub]));
        assert_eq!(entries[0]["timeoutSec"], 1560);
        assert!(entries[0].get("command").is_none());
        // Without it preci would start for every tool call.
        let matcher = (event == "PreToolUse").then(|| json!("Bash"));
        assert_eq!(entries[0].get("matcher"), matcher.as_ref());
    }
    let server = read_json(&mcp)["mcpServers"]["preci"].clone();
    assert_eq!(server["type"], "local");
    assert_eq!(server["args"], json!(["mcp"]));
    assert_eq!(server["tools"], json!(["*"]));

    remove("copilot", &e.ctx).unwrap();
    assert_eq!(fs::read_to_string(&mcp).unwrap(), mcp_text);
    assert_eq!(fs::read_to_string(&other).unwrap(), other_text);
    assert!(!preci.exists());
}

#[test]
fn copilot_windows_path_with_spaces_works() {
    let exe = "C:\\Program Files\\preci\\preci.exe";
    let e = env(Some(exe));
    apply(&[&part(&e)], &e.ctx, false).unwrap();
    let v = read_json(&e.copilot_home.join("hooks").join("preci.json"));
    // exec + args starts preci with no shell, so the path needs no quoting.
    assert_eq!(v["hooks"]["PreToolUse"][0]["exec"], exe);
}
