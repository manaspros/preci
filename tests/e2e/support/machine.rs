//! One throwaway computer with preci installed, driven only through its programs.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use preci_testkit::{built_preci, sandboxed};
use serde_json::{Value, json};

/// One throwaway machine: a home, a `bin` on PATH and the installed `preci`.
pub struct Machine {
    pub root: tempfile::TempDir,
    pub preci: PathBuf,
    /// More variables for every command of this machine.
    pub env: Vec<(&'static str, OsString)>,
}

impl Machine {
    pub fn install() -> (Machine, std::time::Duration) {
        let built = built_preci();
        let root = tempfile::tempdir().expect("temp dir");
        for dir in ["bin", "home/.claude", "config"] {
            fs::create_dir_all(root.path().join(dir)).expect("create dirs");
        }
        fs::write(
            root.path().join("gitconfig"),
            "[core]\n\tautocrlf = false\n",
        )
        .expect("write gitconfig");
        stub_claude(&root.path().join("bin"));
        let started = Instant::now();
        let preci = root
            .path()
            .join("bin")
            .join(format!("preci{}", std::env::consts::EXE_SUFFIX));
        fs::copy(built, &preci).expect("install preci");
        let machine = Machine {
            root,
            preci,
            env: Vec::new(),
        };
        (machine, started.elapsed())
    }

    pub fn settings(&self) -> PathBuf {
        self.root.path().join("home/.claude/settings.json")
    }

    /// A command that sees only this machine's home and config.
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let root = self.root.path();
        let home = root.join("home");
        let mut path = vec![root.join("bin")];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let mut cmd = sandboxed(program);
        cmd.env("PATH", std::env::join_paths(path).expect("join PATH"))
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("APPDATA", home.join("AppData/Roaming"))
            .env("LOCALAPPDATA", home.join("AppData/Local"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            // Windows resolves the home folder without these variables, so say them outright.
            .env("PRECI_HOME", &home)
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("PRECI_CONFIG_DIR", root.join("config"))
            .env("GIT_CONFIG_GLOBAL", root.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for var in [
            "CLAUDECODE",
            "CODEX_SANDBOX",
            "CURSOR_AGENT",
            "COPILOT_AGENT",
            "PRECI_HUMAN",
        ] {
            cmd.env_remove(var);
        }
        for (name, value) in &self.env {
            cmd.env(name, value);
        }
        cmd
    }

    pub fn preci(&self, args: &[&str]) -> Output {
        let out = self
            .command(&self.preci)
            .args(args)
            .current_dir(self.root.path())
            .output()
            .expect("run preci");
        assert!(out.status.success(), "preci {args:?}: {out:?}");
        out
    }

    /// `preci add claude`, after a dry run proved it would write only inside this machine.
    pub fn add_claude(&self) {
        let dry = self.preci(&["add", "claude", "--dry-run"]);
        let dry = String::from_utf8_lossy(&dry.stdout).into_owned();
        let targets: Vec<&str> = dry.lines().filter_map(|l| l.strip_prefix("+++ ")).collect();
        assert!(!targets.is_empty(), "the dry run shows no files:\n{dry}");
        for target in targets {
            assert!(
                Path::new(target).starts_with(self.root.path()),
                "preci would write outside the test machine: {target}"
            );
        }
        self.preci(&["add", "claude"]);
    }

    pub fn git(&self, dir: &Path, args: &[&str]) -> Output {
        self.command("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git")
    }

    pub fn git_ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.git(dir, args);
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// What Claude Code does before a Bash tool call: run every installed PreToolUse hook that
    /// matches, with the exact command and arguments in `settings.json`. Returns the digest if
    /// one of them blocked.
    pub fn pre_tool_use(&self, repo: &Path, command: &str) -> Option<String> {
        let settings: Value =
            serde_json::from_slice(&fs::read(self.settings()).expect("settings.json"))
                .expect("settings.json is JSON");
        let payload = json!({
            "session_id": "e2e",
            "hook_event_name": "PreToolUse",
            "cwd": repo.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": {"command": command},
        })
        .to_string();
        let mut ran = 0;
        let mut blocked = None;
        for group in settings["hooks"]["PreToolUse"].as_array().expect("groups") {
            let matcher = group["matcher"].as_str().unwrap_or_default();
            if !matcher.split('|').any(|tool| tool == "Bash") {
                continue;
            }
            for handler in group["hooks"].as_array().expect("handlers") {
                let program = handler["command"].as_str().expect("command");
                assert_eq!(Path::new(program), self.preci, "not the installed binary");
                let args: Vec<&str> = handler["args"]
                    .as_array()
                    .expect("args")
                    .iter()
                    .map(|a| a.as_str().expect("string arg"))
                    .collect();
                let mut child = self
                    .command(program)
                    .args(&args)
                    .env("CLAUDECODE", "1")
                    .current_dir(repo)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("start the hook");
                child
                    .stdin
                    .take()
                    .expect("stdin")
                    .write_all(payload.as_bytes())
                    .expect("send the payload");
                let out = child.wait_with_output().expect("hook finishes");
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                ran += 1;
                match out.status.code() {
                    Some(0) => assert!(!stderr.contains("internal error"), "{stderr}"),
                    Some(2) => blocked = Some(stderr),
                    other => panic!("hook {args:?} exited {other:?}: {stderr}"),
                }
            }
        }
        assert!(ran > 0, "preci installed no Bash hook");
        blocked
    }
}

fn stub_claude(bin: &Path) {
    #[cfg(windows)]
    fs::write(
        bin.join("claude.cmd"),
        "@echo off\r\necho %* >> \"%~dp0claude-calls.txt\"\r\n",
    )
    .expect("write the claude stub");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = bin.join("claude");
        fs::write(
            &path,
            "#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/claude-calls.txt\"\n",
        )
        .expect("write the claude stub");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod the stub");
    }
}
