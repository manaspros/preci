//! preci with agents other than Claude Code and Codex, through the real binary. All homes are
//! throwaway folders.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fixture};
use serde_json::Value;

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
    assert_eq!(skill(&w), (true, serde_json::json!(["gemini"])));
}
