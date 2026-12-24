//! Review of installing, adopting and removing: what is not preci's stays as it is. All homes are
//! temporary folders, and no program is started.

use std::fs;
use std::path::{Path, PathBuf};

use preci_agents::claude::ClaudePart;
use preci_agents::codex::CodexPart;
use preci_agents::copilot::CopilotPart;
use preci_agents::cursor::CursorPart;
use preci_agents::githook::{GitHookPart, script};
use preci_agents::mcp::McpPart;
use preci_agents::{ApplyOpts, InstallCtx, Part, RemoveOpts, apply_with, remove_in};
use preci_testkit::fixture;
use serde_json::{Value, json};

struct World {
    dir: tempfile::TempDir,
    ctx: InstallCtx,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let ctx = InstallCtx {
            home,
            config_dir: dir.path().join("config"),
            preci_exe: PathBuf::from("/opt/preci/preci"),
            repo: None,
        };
        World { dir, ctx }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.ctx.home.join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let file = self.file(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.file(name)).unwrap_or_default()
    }

    fn json(&self, name: &str) -> Value {
        serde_json::from_str(&self.read(name)).unwrap_or_default()
    }

    /// Each agent's part, in this world.
    fn part(&self, name: &str) -> Box<dyn Part> {
        match name {
            "claude" => Box::new(ClaudePart::new(false).mcp(false)),
            "codex" => Box::new(
                CodexPart::new()
                    .with_codex_home(self.file(".codex"))
                    .windows(false),
            ),
            "copilot" => Box::new(CopilotPart::new().with_copilot_home(self.file(".copilot"))),
            "cursor" => Box::new(
                CursorPart::new()
                    .with_cursor_home(self.file(".cursor"))
                    .windows(false),
            ),
            other => panic!("{other}"),
        }
    }

    /// As `preci add <name>`: the notes, or the refusal.
    fn add(&self, name: &str) -> Result<Vec<String>, String> {
        self.install(&*self.part(name))
    }

    fn install(&self, part: &dyn Part) -> Result<Vec<String>, String> {
        apply_with(&[part], &self.ctx, ApplyOpts::default())
            .map(|c| c.notes)
            .map_err(|e| e.to_string())
    }

    /// As `preci remove <name>`, which also looks for what has no record.
    fn remove(&self, name: &str) {
        let opts = RemoveOpts {
            planned: self.part(name).plan(&self.ctx).unwrap(),
            ..RemoveOpts::default()
        };
        let _ = remove_in(name, &self.ctx, &opts);
    }

    fn lose_the_record(&self) {
        let _ = fs::remove_dir_all(self.dir.path().join("config"));
    }
}

const CURSOR_HOOK: &str = "hook cursor before-shell-execution";

/// The hook files with one event and a command line of the user's in it.
fn chained(program: &str) -> [(&'static str, &'static str, String); 2] {
    let own = |args: &str| format!("/home/me/bin/log-it.sh && {program} {args}");
    [
        (
            "cursor",
            ".cursor/hooks.json",
            json!({"version": 1, "hooks": {"beforeShellExecution": [
                {"command": own(CURSOR_HOOK)}
            ]}})
            .to_string(),
        ),
        (
            "codex",
            ".codex/hooks.json",
            json!({"hooks": {"Stop": [{"hooks": [
                {"type": "command", "command": own("hook codex stop"),
                 "commandWindows": own("hook codex stop")}
            ]}]}})
            .to_string(),
        ),
    ]
}

/// A command line that does something of the user's and then calls preci isn't preci's to delete.
#[test]
fn a_removal_keeps_a_command_that_also_does_something_else() {
    let mut lost = vec![];
    for (part, file, text) in chained("/opt/preci/preci") {
        let w = World::new();
        w.write(file, &text);
        w.remove(part);
        if !w.read(file).contains("log-it.sh") {
            lost.push(part);
        }
    }
    assert!(lost.is_empty(), "gone with a removal: {lost:?}");
}

#[test]
fn an_installation_keeps_a_command_that_also_does_something_else() {
    let mut lost = vec![];
    // preci was somewhere else when the user wrote the line.
    for (part, file, text) in chained("/old/preci") {
        let w = World::new();
        w.write(file, &text);
        w.add(part).unwrap();
        if !w.read(file).contains("log-it.sh") {
            lost.push(part);
        }
    }
    assert!(lost.is_empty(), "gone with an installation: {lost:?}");
}

const SKILL: &str = ".claude/skills/preci/SKILL.md";

#[test]
fn a_skill_of_the_users_is_not_replaced_without_a_word() {
    let w = World::new();
    w.write(SKILL, "my own notes about preci\n");
    let notes = w.add("claude").unwrap();
    assert!(
        w.read(SKILL).contains("my own notes") || !notes.is_empty(),
        "replaced, and nothing says so"
    );
}

/// The skill was the user's before preci, and was edited again afterwards.
#[test]
fn what_was_there_before_preci_is_never_lost() {
    let w = World::new();
    w.write(SKILL, "my own notes about preci\n");
    w.add("claude").unwrap();
    let edited = format!("{}one more line\n", w.read(SKILL));
    w.write(SKILL, &edited);
    w.remove("claude");
    let kept = |dir: &Path| -> bool {
        let mut open = vec![dir.to_path_buf()];
        while let Some(path) = open.pop() {
            if path.is_dir() {
                open.extend(fs::read_dir(path).unwrap().map(|e| e.unwrap().path()));
            } else if String::from_utf8_lossy(&fs::read(path).unwrap()).contains("my own notes") {
                return true;
            }
        }
        false
    };
    assert!(kept(w.dir.path()), "the user's text is nowhere any more");
}

/// The user added a line to preci's hook, and the record is gone.
#[test]
fn a_line_in_the_git_hook_is_not_dropped_without_a_word() {
    let fx = fixture("empty");
    let mut w = World::new();
    w.ctx.repo = Some(fx.repo.clone());
    let file = fx.repo.common_dir.join("hooks").join("pre-push");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let text = script(&w.ctx.preci_exe).replace("exec ", "./my-own-check.sh || exit 1\nexec ");
    fs::write(&file, &text).unwrap();
    let notes = w.install(&GitHookPart::new()).unwrap();
    assert!(
        fs::read_to_string(&file).unwrap().contains("my-own-check") || !notes.is_empty(),
        "dropped, and nothing says so"
    );
}

/// `mcp` and `codex` share one server. The user has set a variable on it.
#[test]
fn a_setting_on_the_shared_server_stays_while_a_part_needs_it() {
    let w = World::new();
    let theirs = "[mcp_servers.preci]\ncommand = \"/opt/preci/preci\"\nargs = [\"mcp\"]\nenv = { LEVEL = \"debug\" }\n";
    w.write(".codex/config.toml", theirs);
    w.add("codex").unwrap();
    w.install(&McpPart::none().with_codex(Some(w.file(".codex"))))
        .unwrap();
    assert!(w.read(".codex/config.toml").contains("LEVEL"), "control");
    w.remove("codex");
    let left = w.read(".codex/config.toml");
    assert!(left.contains("mcp_servers.preci"), "control: {left}");
    assert!(left.contains("LEVEL"), "{left}");
}

/// Servers named `preci` that aren't preci's, in every file and in every state of the record.
#[test]
fn a_server_of_others_is_never_touched() {
    let servers = [
        json!({"command": "npx", "args": ["preci"]}),
        json!({"command": "npx", "args": ["mcp"]}),
        json!({"url": "https://example.com/preci"}),
        json!({"command": "/opt/preci/preci", "args": ["mcp", "--more"]}),
        json!({"command": "/opt/preci/preci-wrapper", "args": ["mcp"]}),
        json!({"command": "/opt/preci/preci"}),
        json!({}),
        json!("text"),
    ];
    for (part, file) in [
        ("copilot", ".copilot/mcp-config.json"),
        ("cursor", ".cursor/mcp.json"),
    ] {
        for server in &servers {
            let text = json!({"mcpServers": {"other": {"command": "x"}, "preci": server}});
            let text = format!("{text}\n");
            let w = World::new();
            w.write(file, &text);
            assert!(w.add(part).is_err(), "{part}: {server}");
            w.remove(part);
            assert_eq!(w.read(file), text, "{part}, no record");

            // Put there after preci was installed.
            let w = World::new();
            w.add(part).unwrap();
            w.write(file, &text);
            assert!(w.add(part).is_err(), "{part}: {server}");
            w.remove(part);
            assert_eq!(w.read(file), text, "{part}, recorded");

            let w = World::new();
            w.add(part).unwrap();
            w.write(file, &text);
            w.lose_the_record();
            w.remove(part);
            assert_eq!(w.read(file), text, "{part}, record lost");
        }
    }
    let toml = "[mcp_servers.other]\ncommand = \"x\"\n\n[mcp_servers.preci]\ncommand = \"npx\"\nargs = [\"preci\"]\n";
    let w = World::new();
    w.add("codex").unwrap();
    w.write(".codex/config.toml", toml);
    assert!(w.add("codex").is_err());
    w.remove("codex");
    assert_eq!(w.read(".codex/config.toml"), toml);
}

/// The neighbours of preci's entries, also in the same group, with and without a record.
#[test]
fn neighbours_stay_as_they_are() {
    let mine = json!({"type": "command", "command": "mine", "timeout": 5});
    let files = [
        ("claude", ".claude/settings.json", "PreToolUse", true),
        ("codex", ".codex/hooks.json", "PreToolUse", true),
        ("copilot", ".copilot/hooks/preci.json", "PreToolUse", false),
        (
            "cursor",
            ".cursor/hooks.json",
            "beforeShellExecution",
            false,
        ),
    ];
    for (part, file, event, grouped) in files {
        for lost in [false, true] {
            let w = World::new();
            w.add(part).unwrap();
            let mut v = w.json(file);
            v["mine"] = json!([1, {"a": null}]);
            v["hooks"]["Other"] = json!([mine]);
            let entries = v["hooks"][event].as_array_mut().unwrap();
            if grouped {
                for group in entries.iter_mut() {
                    group["hooks"]
                        .as_array_mut()
                        .unwrap()
                        .insert(0, mine.clone());
                }
            }
            entries.insert(0, mine.clone());
            let count = v.to_string().matches("\"mine\"").count();
            w.write(file, &serde_json::to_string_pretty(&v).unwrap());
            if lost {
                w.lose_the_record();
            }
            w.add(part).unwrap();
            w.remove(part);
            let left = w.read(file);
            assert_eq!(left.matches("\"mine\"").count(), count, "{part}: {left}");
            assert_eq!(w.json(file)["mine"], v["mine"], "{part}");
            assert!(!left.contains("/opt/preci"), "{part}: {left}");
        }
    }
}
