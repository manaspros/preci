//! preci was stopped after it changed something and before it wrote that down. The next run has to
//! finish the job, and `preci remove` has to take out what is there.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

struct World {
    dir: tempfile::TempDir,
}

fn text(out: &Output) -> String {
    let (o, e) = (&out.stdout, &out.stderr);
    format!(
        "{}{}",
        String::from_utf8_lossy(o),
        String::from_utf8_lossy(e)
    )
}

/// What a folder holds: every file with its text.
fn tree(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut found = vec![];
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(tree(&path));
        } else {
            let text = fs::read(&path).unwrap();
            found.push((path, String::from_utf8_lossy(&text).into_owned()));
        }
    }
    found.sort();
    found
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        for name in ["home", "work", "bin"] {
            fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let git = preci_testkit::sandboxed("git")
            .args(["init", "-q"])
            .current_dir(dir.path().join("work"))
            .status();
        assert!(git.unwrap().success());
        World { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn preci(&self, args: &[&str]) -> Output {
        let mut path = vec![self.path("bin")];
        path.extend(
            std::env::split_paths(&std::env::var_os("PATH").unwrap()).filter(|d| {
                let has = |n: &str| d.join(n).is_file();
                !["claude", "claude.exe", "claude.cmd"].into_iter().any(has)
            }),
        );
        let home = self.path("home");
        preci_testkit::preci_command()
            .args(args)
            .current_dir(self.path("work"))
            .env("PRECI_HOME", &home)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("PRECI_CONFIG_DIR", self.path("config"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("CODEX_HOME", home.join(".codex"))
            .env("COPILOT_HOME", home.join(".copilot"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .output()
            .unwrap()
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let out = self.preci(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out));
        text(&out)
    }

    fn lose_the_record(&self) {
        fs::remove_file(self.path("config").join("preci").join("installed.json")).unwrap();
    }

    /// A `claude` that says the server is there already, whatever its config file says.
    fn stubborn_claude(&self) {
        let said = "MCP server preci already exists in user config";
        #[cfg(windows)]
        fs::write(
            self.path("bin/claude.cmd"),
            format!("@echo off\r\necho {said}>&2\r\nexit /b 1\r\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = self.path("bin/claude");
            fs::write(&file, format!("#!/bin/sh\necho '{said}' >&2\nexit 1\n")).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

#[test]
fn an_add_without_a_record_finishes_and_can_be_undone() {
    for part in ["codex", "copilot", "cursor", "git-hook", "signoff", "ci"] {
        let w = World::new();
        let before = (tree(&w.path("home")), tree(&w.path("work")));
        w.ok(&["add", part]);
        let once = (tree(&w.path("home")), tree(&w.path("work")));
        w.lose_the_record();
        w.ok(&["add", part]);
        let twice = (tree(&w.path("home")), tree(&w.path("work")));
        assert_eq!(twice, once, "{part}: nothing is there a second time");
        w.ok(&["remove", part]);
        let after = (tree(&w.path("home")), tree(&w.path("work")));
        assert_eq!(after, before, "{part}: nothing is left");
    }
}

#[test]
fn a_part_without_a_record_can_be_removed() {
    for part in ["codex", "copilot", "cursor", "git-hook"] {
        let w = World::new();
        w.ok(&["add", part]);
        w.lose_the_record();
        w.ok(&["remove", part]);
        for (file, text) in tree(&w.path("home")) {
            assert!(
                !text.contains("preci"),
                "{part}: {}: {text}",
                file.display()
            );
        }
        assert!(!w.path("work/.git/hooks/pre-push").exists(), "{part}");
    }
}

#[test]
fn a_hook_with_a_timeout_of_the_users_is_not_doubled() {
    let w = World::new();
    w.ok(&["add", "cursor"]);
    let file = w.path("home/.cursor/hooks.json");
    let mine = fs::read_to_string(&file).unwrap().replace("1560", "99");
    fs::write(&file, &mine).unwrap();
    w.ok(&["add", "cursor"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), mine);
    assert!(!w.ok(&["status"]).contains("problem: cursor"));
    w.ok(&["remove", "cursor"]);
    let left = fs::read_to_string(&file).unwrap_or_default();
    assert!(!left.contains("preci"), "{left}");
}

#[test]
fn a_server_of_somebody_else_is_never_overwritten() {
    for (part, file) in [
        ("copilot", "home/.copilot/mcp-config.json"),
        ("cursor", "home/.cursor/mcp.json"),
    ] {
        let w = World::new();
        let file = w.path(file);
        let theirs = r#"{"mcpServers":{"preci":{"command":"npx","args":["other"]}}}"#;
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, theirs).unwrap();
        let out = w.preci(&["add", part]);
        let said = text(&out);
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("npx other"), "{said}");
        assert!(said.contains(&format!("`preci add {part}`")), "{said}");
        assert_eq!(fs::read_to_string(&file).unwrap(), theirs);
        w.preci(&["remove", part]);
        assert_eq!(fs::read_to_string(&file).unwrap(), theirs);
    }
}

#[test]
fn a_registration_preci_cannot_see_is_named_with_a_command_that_works() {
    let w = World::new();
    w.stubborn_claude();
    let out = w.preci(&["add", "claude"]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        said.contains("`claude mcp remove preci --scope user`"),
        "{said}"
    );
    assert!(said.contains("`preci add claude`"), "{said}");
}
