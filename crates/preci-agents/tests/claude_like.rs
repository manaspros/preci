//! The agents with hooks like Claude Code's: what is installed, how a payload is read, and what
//! each one gets as an answer. All homes are temporary folders.

use std::fs;
use std::path::{Path, PathBuf};

use preci_agents::claude::hook::{HookResponse, match_pre_tool_use};
use preci_agents::claude_like::{ALL, Like, LikePart, by_name};
use preci_agents::{InstallCtx, Part, apply, remove};
use serde_json::{Value, json};

struct World {
    dir: tempfile::TempDir,
    ctx: InstallCtx,
}

impl World {
    fn new(exe: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        let ctx = InstallCtx {
            home: dir.path().join("home"),
            config_dir: dir.path().join("config"),
            preci_exe: PathBuf::from(exe),
            repo: None,
        };
        World { dir, ctx }
    }

    fn part(&self, name: &str) -> LikePart {
        LikePart::new(like(name))
            .with_folder(self.dir.path().join(name))
            .windows(false)
    }

    fn write(&self, file: &str, text: &str) {
        let file = self.dir.path().join(file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.dir.path().join(file)).unwrap()
    }

    fn json(&self, file: &str) -> Value {
        serde_json::from_str(&self.read(file)).unwrap()
    }
}

fn like(name: &str) -> &'static Like {
    by_name(name).unwrap()
}

const EXE: &str = "/opt/preci/preci";

#[test]
fn each_agent_gets_its_hooks_where_it_reads_them() {
    let line = |name: &str, event: &str| {
        json!({"type": "command", "command": format!("\"{EXE}\" hook {name} {event}"),
               "timeout": 1560})
    };
    let exec = |event: &str| {
        json!({"type": "command", "command": EXE, "args": ["hook", "qwen", event],
               "timeout": 1_560_000})
    };
    for (name, file, expected) in [
        (
            "grok",
            "grok/hooks/preci.json",
            json!({"hooks": {"PreToolUse": [
                {"matcher": "Bash", "hooks": [line("grok", "pre-tool-use")]}]}}),
        ),
        (
            "droid",
            "droid/hooks.json",
            json!({"PreToolUse": [
                       {"matcher": "Execute", "hooks": [line("droid", "pre-tool-use")]}],
                   "Stop": [{"hooks": [line("droid", "stop")]}]}),
        ),
        (
            "devin",
            "devin/config.json",
            json!({"hooks": {
                "PreToolUse": [{"matcher": "^exec$", "hooks": [line("devin", "pre-tool-use")]}],
                "Stop": [{"hooks": [line("devin", "stop")]}]}}),
        ),
        (
            "qwen",
            "qwen/settings.json",
            json!({"hooks": {
                "PreToolUse": [
                    {"matcher": "^run_shell_command$", "hooks": [exec("pre-tool-use")]}],
                "Stop": [{"hooks": [exec("stop")]}]}}),
        ),
    ] {
        let w = World::new(EXE);
        // Twice is the same as once.
        for _ in 0..2 {
            apply(&[&w.part(name)], &w.ctx, false).unwrap();
        }
        assert_eq!(w.json(file), expected, "{name}");
        remove(name, &w.ctx).unwrap();
        assert!(!w.dir.path().join(file).exists(), "{name}: made by preci");
    }
}

#[test]
fn the_files_of_the_user_come_back_byte_for_byte() {
    for (name, file, text) in [
        (
            "droid",
            "droid/hooks.json",
            "{\r\n    \"PreToolUse\": [{\"matcher\": \"Edit\", \"hooks\": []}]\r\n}\r\n",
        ),
        (
            "devin",
            "devin/config.json",
            "{\"agent\":{\"model\":\"x\"},\"hooks\":{\"Stop\":[{\"hooks\":[]}]}}",
        ),
        ("qwen", "qwen/settings.json", "{\n\t\"ui\": {}\n}\n"),
    ] {
        let w = World::new(EXE);
        w.write(file, text);
        apply(&[&w.part(name)], &w.ctx, false).unwrap();
        assert!(w.read(file).contains("pre-tool-use"), "{name}");
        remove(name, &w.ctx).unwrap();
        assert_eq!(w.read(file), text, "{name}");
    }
}

/// An event in Droid's `hooks.json` switches off the same event in its `settings.json`.
#[test]
fn droid_hooks_of_the_user_in_the_settings_stay_on() {
    let w = World::new(EXE);
    let mine = json!({"hooks": {"PreToolUse": [{"matcher": "Edit", "hooks": []}]}});
    w.write("droid/settings.json", &mine.to_string());
    for _ in 0..2 {
        apply(&[&w.part("droid")], &w.ctx, false).unwrap();
    }
    let settings = w.json("droid/settings.json");
    assert_eq!(
        settings["hooks"]["PreToolUse"].as_array().unwrap().len(),
        2,
        "{settings}"
    );
    let own = w.json("droid/hooks.json");
    assert!(own.get("PreToolUse").is_none(), "{own}");
    assert_eq!(own["Stop"].as_array().unwrap().len(), 1);
    remove("droid", &w.ctx).unwrap();
    assert_eq!(w.read("droid/settings.json"), mine.to_string());
    assert!(!w.dir.path().join("droid/hooks.json").exists());
}

#[test]
fn on_windows_a_path_that_needs_quotes_is_refused_except_without_a_shell() {
    let w = World::new("C:\\Program Files\\preci\\preci.exe");
    for like in &ALL {
        let part = w.part(like.name).windows(true);
        let got = part.plan(&w.ctx);
        if like.name == "qwen" {
            assert!(got.is_ok());
            continue;
        }
        let said = got.unwrap_err().to_string();
        let next = format!("then run `preci add {}`.", like.name);
        assert!(said.ends_with(&next), "{said}");
    }
    let w = World::new("C:\\tools\\preci.exe");
    apply(&[&w.part("droid").windows(true)], &w.ctx, false).unwrap();
    assert_eq!(
        w.json("droid/hooks.json")["Stop"][0]["hooks"][0]["command"],
        "C:/tools/preci.exe hook droid stop"
    );
}

fn no_env(_: &str) -> Option<String> {
    None
}

#[test]
fn the_payload_of_each_agent_is_read() {
    let input = json!({"command": "git push"});
    for (name, payload) in [
        (
            "grok",
            json!({"hookEventName": "PreToolUse", "cwd": "/repo", "toolName": "bash",
                   "toolInput": input}),
        ),
        (
            "droid",
            json!({"tool_name": "Execute", "cwd": "/repo", "tool_input": input}),
        ),
        (
            "devin",
            json!({"tool_name": "exec", "tool_input": input, "session_id": "s"}),
        ),
        (
            "qwen",
            json!({"tool_name": "run_shell_command", "cwd": "/repo", "tool_input": input}),
        ),
    ] {
        let env = |var: &str| (var == "DEVIN_PROJECT_DIR").then(|| "/repo".to_string());
        let claude = like(name).claude_payload(&payload.to_string(), &env);
        let m = match_pre_tool_use(&claude).unwrap_or_else(|| panic!("{name}: {claude}"));
        assert_eq!(m.cwd.as_deref(), Some(Path::new("/repo")), "{name}");
    }
}

#[test]
fn what_is_no_push_or_no_json_matches_nothing() {
    for like in &ALL {
        for stdin in [
            "",
            "not json",
            "[]",
            "{\"tool_input\": 3}",
            "{\"tool_input\": {\"command\": \"git status\"}}",
        ] {
            let claude = like.claude_payload(stdin, &no_env);
            assert_eq!(match_pre_tool_use(&claude), None, "{}: {stdin}", like.name);
        }
    }
}

#[cfg(windows)]
#[test]
fn backslashes_in_a_command_stay() {
    let stdin = json!({"tool_input": {"command": "cd \"C:\\my work\\\"; git push"}});
    for like in &ALL {
        let claude = like.claude_payload(&stdin.to_string(), &no_env);
        let m = match_pre_tool_use(&claude).unwrap();
        assert_eq!(m.cwd.unwrap(), Path::new("C:\\my work\\"), "{}", like.name);
    }
}

#[test]
fn a_no_reaches_each_agent_in_its_own_form() {
    for like in &ALL {
        let r = like.finish(HookResponse::block("NEW failure: tests::a\n".into()));
        if like.name == "grok" {
            let v: Value = serde_json::from_str(&r.stdout).unwrap();
            assert_eq!(v["decision"], "deny");
            assert_eq!(v["reason"], "NEW failure: tests::a");
            assert_eq!(r.exit_code, 0);
        } else {
            assert_eq!((r.exit_code, r.stdout.as_str()), (2, ""), "{}", like.name);
            assert!(r.stderr.contains("NEW failure"));
        }
    }
}

#[test]
fn a_note_goes_where_the_agent_can_read_it() {
    let note = || HookResponse::context("PreToolUse", "a warning");
    let told = |name: &str| like(name).finish(note());
    assert_eq!(told("droid"), note());
    let qwen: Value = serde_json::from_str(&told("qwen").stdout).unwrap();
    assert_eq!(qwen["hookSpecificOutput"]["permissionDecision"], "allow");
    assert_eq!(qwen["hookSpecificOutput"]["additionalContext"], "a warning");
    for name in ["grok", "devin"] {
        let r = told(name);
        assert_eq!((r.stdout.as_str(), r.stderr.as_str()), ("", "a warning\n"));
    }
    for like in &ALL {
        assert_eq!(like.finish(HookResponse::pass()), HookResponse::pass());
        let broken = like.finish(HookResponse::fail_open("boom"));
        assert_eq!((broken.exit_code, broken.stdout.as_str()), (0, ""));
    }
}

#[test]
fn only_devin_needs_its_stops_counted() {
    let stdin = json!({"session_id": "s", "prompt_id": "p"}).to_string();
    for like in &ALL {
        let turn = like.turn(&stdin);
        assert_eq!(turn.is_some(), like.name == "devin", "{}", like.name);
    }
    let devin = like("devin");
    assert_eq!(devin.turn(&stdin).unwrap(), "s p");
    assert_eq!(devin.turn("{\"session_id\": \"s\"}").unwrap(), "");
    assert_eq!(devin.turn("nonsense").unwrap(), "");
}

#[test]
fn they_are_marked_beta() {
    for like in &ALL {
        let part = LikePart::new(like);
        assert_eq!(part.name(), like.name);
        assert!(part.describe().contains("(beta)"), "{}", like.name);
    }
}

/// What can't be read may have hooks that a new `hooks.json` would switch off.
#[test]
fn droid_settings_that_cannot_be_read_are_not_worked_around() {
    let w = World::new(EXE);
    w.write("droid/settings.json", "{ // mine\n}");
    let said = apply(&[&w.part("droid")], &w.ctx, false).unwrap_err();
    let said = said.to_string();
    assert!(said.contains("settings.json"), "{said}");
    assert!(said.ends_with("then run `preci add droid`."), "{said}");
    assert!(!w.dir.path().join("droid/hooks.json").exists());
}

/// Droid reads the old place only while the new file isn't there.
#[test]
fn droid_hooks_in_the_old_place_stay_on() {
    let w = World::new(EXE);
    let old = "droid/hooks/hooks.json";
    let mine = json!({"PostToolUse": [{"matcher": "Edit", "hooks": []}]}).to_string();
    w.write(old, &mine);
    apply(&[&w.part("droid")], &w.ctx, false).unwrap();
    assert!(!w.dir.path().join("droid/hooks.json").exists());
    assert!(w.read(old).contains("hook droid pre-tool-use"));
    remove("droid", &w.ctx).unwrap();
    assert_eq!(w.read(old), mine);
}

#[test]
fn droid_can_have_all_hooks_turned_off() {
    let w = World::new(EXE);
    let folder = w.dir.path().join("droid");
    let off = || like("droid").switched_off(&folder);
    assert_eq!(off(), None);
    let switch = |on: bool| json!({"hooks": {"hooksDisabled": on}}).to_string();
    w.write("droid/settings.json", &switch(true));
    assert_eq!(off(), Some(folder.join("settings.json")));
    w.write(
        "droid/hooks.json",
        &json!({"hooksDisabled": false}).to_string(),
    );
    assert_eq!(off(), None, "the higher file decides");
    w.write("droid/settings.local.json", &switch(true));
    assert_eq!(off(), Some(folder.join("settings.local.json")));
    assert_eq!(like("qwen").switched_off(&folder), None);
}
