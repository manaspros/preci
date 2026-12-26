//! preci with agents other than Claude Code and Codex, through the real binary. All homes are
//! throwaway folders.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fixture};
use serde_json::{Value, json};

struct World {
    home: tempfile::TempDir,
    fx: FixtureRepo,
}

/// PATH without a folder that has the command of an agent.
fn path_without_agents() -> std::ffi::OsString {
    let agents = [
        "claude", "codex", "copilot", "cursor", "gemini", "opencode", "amp", "grok", "droid",
        "devin", "qwen",
    ];
    let has_one = |dir: &PathBuf| {
        agents.iter().any(|name| {
            let endings = ["", ".exe", ".cmd", ".bat", ".ps1"];
            endings
                .iter()
                .any(|e| dir.join(format!("{name}{e}")).is_file())
        })
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::env::split_paths(&path).filter(|d| !has_one(d))).unwrap()
}

fn all(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

impl World {
    fn new() -> World {
        World {
            home: tempfile::tempdir().unwrap(),
            fx: fixture("empty"),
        }
    }

    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    fn home(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = preci_testkit::preci_command();
        cmd.args(args)
            .current_dir(self.dir())
            .env("PRECI_HOME", self.home.path())
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("PRECI_CONFIG_DIR", self.home("preci-config"))
            .env("PATH", path_without_agents())
            .stdin(Stdio::null());
        for name in ["CODEX_HOME", "COPILOT_HOME", "CLAUDE_CONFIG_DIR"] {
            cmd.env_remove(name);
        }
        cmd
    }

    fn preci(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.preci(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", all(&out));
        all(&out)
    }
}

// ---- the skill --------------------------------------------------------------------------

#[test]
fn the_skill_is_added_shown_and_removed() {
    let w = World::new();
    let file = w.home(".agents/skills/preci/SKILL.md");
    let said = w.ok(&["add", "skill"]);
    assert!(file.is_file());
    assert!(said.contains("put this into AGENTS.md"), "{said}");
    assert!(said.contains("Run `preci run --agent`"), "{said}");
    assert!(!w.dir().join("AGENTS.md").exists());
    assert!(w.ok(&["status"]).contains("skill: 1 edit"));
    assert!(!w.ok(&["status"]).contains("problem: skill"));
    w.ok(&["remove", "skill"]);
    assert!(!w.home(".agents").exists());
}

#[test]
fn a_skill_of_someone_else_is_left_alone() {
    let w = World::new();
    let file = w.home(".agents/skills/preci/SKILL.md");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "mine").unwrap();
    let out = w.preci(&["add", "skill"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        all(&out).trim_end().ends_with("`preci add skill`."),
        "{}",
        all(&out)
    );
    let v: Value = serde_json::from_slice(&w.preci(&["setup", "--agent"]).stdout).unwrap();
    let parts = v["parts"].as_array().unwrap();
    let skill = parts.iter().find(|p| p["part"] == "skill").unwrap();
    assert_eq!(skill["installed"], false, "{skill}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
}

/// Several agents read both skill folders, so an old text in one of them is a problem.
#[test]
fn a_skill_of_an_older_preci_is_renewed() {
    let w = World::new();
    w.ok(&["add", "skill"]);
    let file = w.home(".agents/skills/preci/SKILL.md");
    let now = fs::read_to_string(&file).unwrap();
    fs::write(&file, "old text").unwrap();
    let record = w.home("preci-config/preci/installed.json");
    let mut v: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    let text = v
        .to_string()
        .replace(&serde_json::to_string(&now).unwrap(), "\"old text\"");
    v = serde_json::from_str(&text).unwrap();
    fs::write(&record, v.to_string()).unwrap();

    let said = w.ok(&["status"]);
    assert!(said.contains("from another version of preci"), "{said}");
    w.preci(&["doctor", "--fix"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), now);
    assert!(!w.ok(&["status"]).contains("problem"));
}

#[test]
fn setup_recommends_the_skill_when_an_agent_reads_it() {
    let skill = |w: &World| {
        let v: Value = serde_json::from_slice(&w.preci(&["setup", "--agent"]).stdout).unwrap();
        let there = v["recommended"]
            .as_array()
            .unwrap()
            .contains(&"skill".into());
        (there, v["found"]["agents"].clone())
    };
    let w = World::new();
    assert!(!skill(&w).0);
    fs::create_dir_all(w.home(".claude")).unwrap();
    assert!(!skill(&w).0, "Claude Code has its own");
    fs::create_dir_all(w.home(".gemini")).unwrap();
    assert_eq!(skill(&w), (true, json!(["gemini"])));
}

// ---- the hooks --------------------------------------------------------------------------

impl World {
    /// Make the repo one whose only check fails.
    fn failing(self) -> World {
        self.failing_with("block")
    }

    fn failing_with(self, mode: &str) -> World {
        let tool = preci_testkit::fake_tool_path();
        let tool = serde_json::to_string(&tool.to_string_lossy().replace('\\', "/")).unwrap();
        let config = format!(
            "version: 1\nmode: {mode}\nchecks:\n  fake:\n    run: [{tool}, \"--exit\", \"1\"]\n"
        );
        self.fx.write(".preci.yml", &config);
        for args in [&["add", "-A"][..], &["commit", "-q", "-m", "checks"]] {
            let out = preci_testkit::sandboxed("git")
                .arg("-C")
                .arg(self.dir())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", preci_testkit::told(&out));
        }
        self
    }

    fn hook(&self, args: &[&str], stdin: &Value) -> Output {
        self.hook_with(args, stdin, &[])
    }

    fn hook_with(&self, args: &[&str], stdin: &Value, env: &[(&str, &str)]) -> Output {
        self.hook_to(Stdio::piped(), args, stdin, env)
    }

    fn hook_to(&self, stdout: Stdio, args: &[&str], stdin: &Value, env: &[(&str, &str)]) -> Output {
        use std::io::Write;
        let mut cmd = self.cmd(&[&["hook"], args].concat());
        cmd.envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let text = stdin.to_string();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// How many runs the repo has had.
    fn runs(&self) -> usize {
        let dir = self.fx.repo.common_dir.join("preci/runs");
        std::fs::read_dir(dir).map_or(0, Iterator::count)
    }
}

fn json_of(out: &Output) -> Value {
    preci_testkit::json_of(out)
}

#[test]
fn cursor_is_told_at_the_end_of_a_turn() {
    let w = World::new().failing();
    w.fx.write("new.txt", "a change");
    let mut stdin = json!({"status": "completed", "loop_count": 0, "workspace_roots": [w.dir()]});
    let said = json_of(&w.hook(&["cursor", "stop"], &stdin));
    let text = said["followup_message"].as_str().unwrap();
    assert!(text.contains("preci run --agent"), "{text}");
    stdin["loop_count"] = 1.into();
    assert_eq!(json_of(&w.hook(&["cursor", "stop"], &stdin)), json!({}));
}

/// Nobody reads the other end of this pipe any more.
fn closed_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer.into()
}

/// These agents read the no on stdout. Exit code 2 is a no as well.
#[test]
fn a_no_that_cannot_be_written_still_holds_the_push() {
    let w = World::new().failing();
    let claude =
        json!({"tool_name": "Bash", "tool_input": {"command": "git push"}, "cwd": w.dir()});
    let grok = json!({"hookEventName": "PreToolUse", "toolName": "bash",
                      "toolInput": {"command": "git push"}, "cwd": w.dir()});
    let cursor = json!({"command": "git push", "cwd": w.dir()});
    for (hook, stdin) in [
        (["claude", "pre-tool-use"], &claude),
        (["codex", "pre-tool-use"], &claude),
        (["copilot", "pre-tool-use"], &claude),
        (["cursor", "before-shell-execution"], &cursor),
        (["grok", "pre-tool-use"], &grok),
    ] {
        let out = w.hook_to(closed_pipe(), &hook, stdin, &[]);
        let said = preci_testkit::told(&out);
        assert_eq!(out.status.code(), Some(2), "{hook:?}: {said}");
        assert!(said.contains("fake"), "{hook:?}: {said}");
    }
    // git holds a push at any code but 0.
    let out = w.hook_to(
        closed_pipe(),
        &["git", "pre-push", "origin", "x"],
        &json!(""),
        &[],
    );
    let said = preci_testkit::told(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("fake"), "{said}");
}

/// At exit code 1 the agent goes on, and the person sees the message.
#[test]
fn another_answer_that_cannot_be_written_is_an_error_and_holds_nothing() {
    let w = World::new().failing_with("warn");
    let push = json!({"tool_name": "Bash", "tool_input": {"command": "git push"}, "cwd": w.dir()});
    let cursor = json!({"command": "git push", "cwd": w.dir()});
    for (hook, stdin) in [
        (["claude", "pre-tool-use"], &push),
        (["cursor", "before-shell-execution"], &cursor),
    ] {
        let out = w.hook_to(closed_pipe(), &hook, stdin, &[]);
        let said = preci_testkit::told(&out);
        assert_eq!(out.status.code(), Some(1), "{hook:?}: {said}");
        assert!(said.contains("could not write"), "{hook:?}: {said}");
        assert!(said.contains("Run `preci digest`"), "{hook:?}: {said}");
    }
}

/// The app loads Claude Code's hooks, too.
#[test]
fn in_cursor_the_claude_hook_leaves_the_push_to_the_one_of_cursor() {
    let w = World::new().failing();
    let push = json!({"tool_name": "Bash", "tool_input": {"command": "git push"},
                      "cwd": w.dir(), "cursor_version": "3.1"});
    let claude = ["claude", "pre-tool-use"];
    // Without a hook of its own there, this one is better than none.
    assert_eq!(w.hook(&claude, &push).status.code(), Some(2));
    assert_eq!(w.runs(), 1);
    w.ok(&["add", "cursor"]);
    assert_eq!(w.hook(&claude, &push).status.code(), Some(0));
    assert_eq!(w.runs(), 1, "nothing is checked twice");
    let mut elsewhere = push.clone();
    elsewhere.as_object_mut().unwrap().remove("cursor_version");
    assert_eq!(w.hook(&claude, &elsewhere).status.code(), Some(2));
}

/// An entry that does nothing must not keep Claude Code's hook from checking.
#[test]
fn a_dead_hook_of_cursor_stops_nobody_else() {
    let w = World::new().failing();
    w.fx.write("new.txt", "a change");
    w.ok(&["add", "cursor"]);
    let file = w.home(".cursor/hooks.json");
    let whole: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let stdin = json!({"tool_name": "Bash", "tool_input": {"command": "git push"},
                       "cwd": w.dir(), "cursor_version": "3.1"});
    let code = |event: &str| w.hook(&["claude", event], &stdin).status.code();
    assert_eq!((code("pre-tool-use"), code("stop")), (Some(0), Some(0)));

    let mut only_stop = whole.clone();
    let hooks = only_stop["hooks"].as_object_mut().unwrap();
    hooks.remove("beforeShellExecution");
    fs::write(&file, only_stop.to_string()).unwrap();
    assert_eq!((code("pre-tool-use"), code("stop")), (Some(2), Some(0)));

    let gone = whole.to_string().replace("preci.exe hook", "gone.exe hook");
    let gone = gone.replace("preci\\\" hook", "gone\\\" hook");
    assert_ne!(gone, whole.to_string());
    fs::write(&file, gone).unwrap();
    assert_eq!((code("pre-tool-use"), code("stop")), (Some(2), Some(2)));
}

/// Grok Build in the terminal loads the hooks of the app and of Claude Code.
#[test]
fn in_the_terminal_the_hooks_of_others_check_only_without_its_own() {
    let w = World::new().failing();
    let push = json!({"hookEventName": "PreToolUse", "toolName": "bash",
                      "toolInput": {"command": "git push"}, "cwd": w.dir()});
    let hooks = [
        ["claude", "pre-tool-use"],
        ["cursor", "before-shell-execution"],
    ];
    for hook in hooks {
        let v = json_of(&w.hook(&hook, &push));
        assert_eq!(v["decision"], "deny", "{hook:?}");
        assert!(v["reason"].as_str().unwrap().contains("fake"), "{v}");
    }
    let runs = w.runs();
    w.ok(&["add", "grok"]);
    // What a hook says at the end of a turn is ignored there.
    for hook in hooks.into_iter().chain([["claude", "stop"]]) {
        let out = w.hook(&hook, &push);
        assert_eq!((out.status.code(), all(&out)), (Some(0), String::new()));
    }
    assert_eq!(w.runs(), runs, "nothing is checked twice");
}

/// Codex calls PowerShell `Bash`. As a POSIX command this one has an open quote.
#[cfg(windows)]
#[test]
fn a_windows_path_in_a_command_leads_to_the_right_repo() {
    let w = World::new().failing();
    let away = tempfile::tempdir().unwrap();
    let dir = w.dir().to_string_lossy().replace('/', "\\");
    for command in [
        format!("cd \"{dir}\\\"; git push"),
        format!("Set-Location {dir}; git push"),
        format!("git -C {dir} push"),
    ] {
        let push = json!({"tool_name": "Bash", "tool_input": {"command": command},
                          "cwd": away.path()});
        let codex = w.hook(&["codex", "pre-tool-use"], &push);
        assert_eq!(codex.status.code(), Some(2), "{command}: {}", all(&codex));
        let copilot = json_of(&w.hook(&["copilot", "pre-tool-use"], &push));
        assert_eq!(copilot["permissionDecision"], "deny", "{command}");
    }
}

// ---- the agents with hooks like Claude Code's -------------------------------------------

/// Each name with the file that preci writes, below the home folder.
fn files() -> [(&'static str, &'static str); 4] {
    let devin = if cfg!(windows) {
        "AppData/Roaming/devin/config.json"
    } else {
        ".config/devin/config.json"
    };
    [
        ("grok", ".grok/hooks/preci.json"),
        ("droid", ".factory/hooks.json"),
        ("devin", devin),
        ("qwen", ".qwen/settings.json"),
    ]
}

#[test]
fn each_is_a_part_that_comes_and_goes() {
    let w = World::new();
    for (name, file) in files() {
        let said = w.ok(&["add", name]);
        assert!(said.contains("beta: not yet tried"), "{said}");
        assert!(w.home(file).is_file(), "{name}");
        let status = w.ok(&["status"]);
        assert!(status.contains(&format!("{name} (beta): ")), "{status}");
        assert!(!status.contains(&format!("problem: {name}")), "{status}");
        fs::remove_file(w.home(file)).unwrap();
        assert!(w.ok(&["status"]).contains(&format!("problem: {name}")));
        w.ok(&["add", name]);
        w.ok(&["remove", name]);
        assert!(!w.home(file).exists(), "{name}");
    }
}

#[test]
fn setup_names_them_when_found_and_never_picks_them() {
    let w = World::new();
    for (name, file) in files() {
        let folder = w.home(file);
        let folder = folder.parent().unwrap();
        fs::create_dir_all(folder).unwrap();
        let v = json_of(&w.preci(&["setup", "--agent"]));
        let agents = v["found"]["agents"].as_array().unwrap();
        assert!(agents.contains(&name.into()), "{name}: {agents:?}");
        assert!(!v["recommended"].as_array().unwrap().contains(&name.into()));
        let parts = v["parts"].as_array().unwrap();
        let part = parts.iter().find(|p| p["part"] == name).unwrap();
        assert!(part["why"].as_str().unwrap().contains("beta"), "{part}");
    }
}

#[test]
fn each_agent_is_stopped_and_told_why() {
    let w = World::new().failing();
    let dir = w.dir().to_string_lossy().into_owned();
    let input = json!({"command": "git push"});
    for (name, stdin) in [
        (
            "grok",
            json!({"hookEventName": "PreToolUse", "toolName": "bash", "toolInput": input,
                   "cwd": dir}),
        ),
        (
            "droid",
            json!({"tool_name": "Execute", "tool_input": input, "cwd": dir}),
        ),
        ("devin", json!({"tool_name": "exec", "tool_input": input})),
        (
            "qwen",
            json!({"tool_name": "run_shell_command", "tool_input": input, "cwd": dir}),
        ),
    ] {
        let env = [("DEVIN_PROJECT_DIR", dir.as_str())];
        let out = w.hook_with(&[name, "pre-tool-use"], &stdin, &env);
        let why = if name == "grok" {
            assert_eq!(out.status.code(), Some(0));
            let v = json_of(&out);
            assert_eq!(v["decision"], "deny");
            v["reason"].to_string()
        } else {
            assert_eq!(out.status.code(), Some(2), "{name}: {}", all(&out));
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        assert!(why.contains("fake"), "{name}: {why}");

        // A crash of preci says nothing about the checks. Another command is not held.
        let crash = [env[0], ("PRECI_FORCE_PANIC", "1")];
        let out = w.hook_with(&[name, "pre-tool-use"], &stdin, &crash);
        let code = if name == "grok" { 0 } else { 2 };
        assert_eq!(out.status.code(), Some(code), "{name}");
        assert!(
            all(&out).contains("so this was blocked"),
            "{name}: {}",
            all(&out)
        );
        let ls = json!({"tool_input": {"command": "ls"}, "toolInput": {"command": "ls"}});
        let out = w.hook_with(&[name, "pre-tool-use"], &ls, &env);
        assert_eq!((out.status.code(), all(&out)), (Some(0), String::new()));
    }
}

#[test]
fn a_blocked_stop_never_becomes_a_loop() {
    let w = World::new().failing();
    w.fx.write("new.txt", "a change");
    let dir = w.dir().to_string_lossy().into_owned();
    let env = [("DEVIN_PROJECT_DIR", dir.as_str())];
    let code = |name: &str, stdin: Value| w.hook_with(&[name, "stop"], &stdin, &env).status.code();
    for name in ["droid", "qwen"] {
        let stop = |active: bool| json!({"cwd": dir, "stop_hook_active": active});
        assert_eq!(code(name, stop(false)), Some(2), "{name}");
        assert_eq!(code(name, stop(true)), Some(0), "{name}");
    }
    // Devin's field is not explained well enough, so preci counts itself: once in each turn.
    let turn = |prompt: &str| json!({"session_id": "s", "prompt_id": prompt});
    assert_eq!(code("devin", turn("a")), Some(2));
    assert_eq!(code("devin", turn("b")), Some(2));
    assert_eq!(code("devin", turn("a")), Some(0));
    assert_eq!(code("devin", turn("b")), Some(0));
    assert_eq!(code("devin", json!({"session_id": "s"})), Some(0));
}

/// Devin loads Claude Code's hooks, too.
#[test]
fn in_devin_the_claude_hook_leaves_the_end_of_the_turn_to_the_one_of_devin() {
    let w = World::new().failing();
    w.fx.write("new.txt", "a change");
    let stop = json!({"session_id": "s", "prompt_id": "p", "stop_hook_active": false});
    let claude = ["claude", "stop"];
    assert_eq!(w.hook(&claude, &stop).status.code(), Some(2));
    // Nothing else ends a chain of blocked stops there.
    assert_eq!(w.hook(&claude, &stop).status.code(), Some(0));
    w.ok(&["add", "devin"]);
    let mut next = stop.clone();
    next["prompt_id"] = "q".into();
    assert_eq!(w.hook(&claude, &next).status.code(), Some(0));
    let mut own = stop.clone();
    own["cwd"] = w.dir().to_string_lossy().into_owned().into();
    assert_eq!(w.hook(&claude, &own).status.code(), Some(2), "Claude Code");
}

#[test]
fn in_devin_the_claude_hook_checks_a_push_when_it_is_the_only_one() {
    let w = World::new().failing();
    let dir = w.dir().to_string_lossy().into_owned();
    let env = [("DEVIN_PROJECT_DIR", dir.as_str())];
    let push = json!({"session_id": "s", "prompt_id": "p", "tool_name": "exec",
                      "tool_input": {"command": "git push"}});
    let claude = ["claude", "pre-tool-use"];
    let out = w.hook_with(&claude, &push, &env);
    assert_eq!(out.status.code(), Some(2), "{}", all(&out));
    w.ok(&["add", "devin"]);
    let out = w.hook_with(&claude, &push, &env);
    assert_eq!((out.status.code(), all(&out)), (Some(0), String::new()));
}

#[test]
fn status_says_when_droid_runs_no_hooks() {
    let w = World::new();
    w.ok(&["add", "droid"]);
    assert!(!w.ok(&["status"]).contains("problem: droid"));
    let local = w.home(".factory/settings.local.json");
    fs::write(&local, r#"{"hooks": {"hooksDisabled": true}}"#).unwrap();
    let said = w.ok(&["status"]);
    assert!(said.contains("problem: droid"), "{said}");
    assert!(said.contains("hooksDisabled"), "{said}");
}

/// Nobody wakes these agents later, so nobody may promise it.
#[test]
fn checks_in_the_background_come_with_the_command_that_waits() {
    let w = World::new().failing_with("async");
    let dir = w.dir().to_string_lossy().into_owned();
    let push = json!({"tool_input": {"command": "git push"}, "tool_name": "Bash", "cwd": dir});
    for name in ["codex", "grok", "droid", "devin", "qwen"] {
        let said = all(&w.hook(&[name, "pre-tool-use"], &push));
        assert!(said.contains("`preci wait r_"), "{name}: {said}");
        assert!(!said.contains("will be told"), "{name}: {said}");
    }
}
