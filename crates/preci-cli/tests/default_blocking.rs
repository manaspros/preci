//! What the hooks do for a user who never edited a config: with no `.preci.yml`, and with the
//! file `preci init` writes, a failing check blocks the push and a guard finding only warns.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fixture, write_program};
use serde_json::{Value, json};

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

/// A test file with a check in it, and the same one with the test switched off.
const TEST_ON: &str = "it('adds', () => { expect(1 + 1).toBe(2); });\n";
const TEST_SKIPPED: &str = "it.skip('adds', () => { expect(1 + 1).toBe(2); });\n";

#[derive(Clone, Copy, Debug)]
enum Setup {
    /// No `.preci.yml`: preci finds the step of the workflow by itself.
    NoFile,
    /// The file `preci init --yes` writes.
    InitFile,
    /// The init file with these lines in place of its `mode` and `guard`.
    Settings(&'static str),
}

#[derive(Clone, Copy, Debug)]
enum Hook {
    Claude,
    Codex,
    Git,
}

const HOOKS: [Hook; 3] = [Hook::Claude, Hook::Codex, Hook::Git];

struct Env {
    fx: FixtureRepo,
    config: tempfile::TempDir,
    _remote: tempfile::TempDir,
}

fn git(dir: &Path, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The ref line git sends the pre-push hook for the first push of `feat`: a new branch on the
/// remote, so the remote sha is all zeros.
fn pushed_refs(dir: &Path) -> String {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("run git");
    assert!(out.status.success(), "{out:?}");
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let zero = "0".repeat(head.len());
    format!("refs/heads/feat {head} refs/heads/feat {zero}\n")
}

impl Env {
    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    fn write_ci(&self, exit: i32) {
        self.write_tool(&["boom"], exit);
    }

    /// The tool of the step, for `sh` and for `cmd`. It says these lines and ends.
    fn write_tool(&self, says: &[&str], exit: i32) {
        let lines = |end: &str, quote: &str| -> String {
            let lines = says.iter().map(|l| format!("echo {quote}{l}{quote}{end}"));
            lines.collect()
        };
        write_program(
            self.dir().join("bin/actionlint"),
            format!("#!/bin/sh\n{}exit {exit}\n", lines("\n", "'")),
        );
        self.fx.write(
            "bin/actionlint.cmd",
            &format!("@echo off\r\n{}exit /b {exit}\r\n", lines("\r\n", "")),
        );
    }

    /// The workflow, with one step.
    fn write_step(&self, run: &str) {
        self.fx.write(
            ".github/workflows/ci.yml",
            &format!("on: push\njobs:\n  ci:\n    steps:\n      - run: {run}\n"),
        );
    }

    fn commit(&self, message: &str) {
        git(self.dir(), &["add", "-A"]);
        git(self.dir(), &["commit", "-q", "-m", message]);
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = preci_testkit::preci_command();
        // A tool that preci knows, with an exit code that the test chooses.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let bin = [self.dir().join("bin")].into_iter();
        let path = std::env::join_paths(bin.chain(std::env::split_paths(&path))).unwrap();
        cmd.env("PATH", path);
        cmd.args(args)
            .current_dir(self.dir())
            .env("PRECI_CONFIG_DIR", self.config.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for v in AGENT_ENV {
            cmd.env_remove(v);
        }
        cmd
    }

    fn preci(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run preci")
    }

    /// What the hook answers to a `git push`: exit code, stdout, stderr.
    fn push(&self, hook: Hook) -> (i32, String, String) {
        let args: &[&str] = match hook {
            Hook::Claude => &["hook", "claude", "pre-tool-use"],
            Hook::Codex => &["hook", "codex", "pre-tool-use"],
            Hook::Git => &["hook", "git", "pre-push", "origin", "url"],
        };
        // Git sends a ref list; the agents send JSON.
        let stdin = match hook {
            Hook::Git => pushed_refs(self.dir()),
            _ => json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "tool_input": {"command": "git push origin feat"},
                "cwd": self.dir().to_string_lossy(),
            })
            .to_string(),
        };
        let mut child = self.command(args).spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

/// A green `main` on a remote, then a `feat` branch that is one commit ahead.
fn env(setup: Setup) -> Env {
    let env = Env {
        fx: fixture("empty"),
        config: tempfile::tempdir().unwrap(),
        _remote: tempfile::tempdir().unwrap(),
    };
    env.write_ci(0);
    env.write_step("actionlint");
    env.fx.write("src/sum.test.js", TEST_ON);
    if !matches!(setup, Setup::NoFile) {
        let out = env.preci(&["init", "--yes"]);
        assert!(out.status.success(), "{out:?}");
    }
    if let Setup::Settings(lines) = setup {
        let path = env.dir().join(".preci.yml");
        let kept: String = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with("mode:") && !l.starts_with("guard:"))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(&path, format!("{kept}{lines}\n")).unwrap();
    }
    env.commit("checks");
    let remote = env._remote.path();
    git(remote, &["init", "-q", "--bare", "-b", "main"]);
    git(
        env.dir(),
        &["remote", "add", "origin", &remote.to_string_lossy()],
    );
    git(env.dir(), &["push", "-q", "-u", "origin", "main"]);
    git(env.dir(), &["checkout", "-q", "-b", "feat"]);
    env.fx.write("notes.txt", "work\n");
    env.commit("work");
    env
}

fn failing(setup: Setup) -> Env {
    let env = env(setup);
    env.write_ci(1);
    env.commit("break");
    env
}

fn skipped_test(setup: Setup) -> Env {
    let env = env(setup);
    env.fx.write("src/sum.test.js", TEST_SKIPPED);
    env.commit("skip");
    env
}

fn blocked(hook: Hook) -> i32 {
    // Git blocks on any non-zero code; the agents' contract is exactly 2.
    match hook {
        Hook::Git => 1,
        _ => 2,
    }
}

/// What reaches the agent (or the terminal) when a hook does not block.
fn shown(hook: Hook, stdout: &str, stderr: &str) -> String {
    match hook {
        Hook::Git => stderr.to_string(),
        _ => {
            let v: Value = serde_json::from_str(stdout.trim())
                .unwrap_or_else(|e| panic!("{e}: {stdout:?} {stderr:?}"));
            v["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .to_string()
        }
    }
}

#[test]
fn a_failing_push_is_blocked_by_every_hook_with_default_settings() {
    for setup in [Setup::NoFile, Setup::InitFile] {
        let env = failing(setup);
        for hook in HOOKS {
            let (code, stdout, stderr) = env.push(hook);
            assert_eq!(code, blocked(hook), "{setup:?} {hook:?}: {stdout}{stderr}");
            assert!(
                stderr.starts_with("preci ✗"),
                "{setup:?} {hook:?}: {stderr}"
            );
        }
    }
}

#[test]
fn a_guard_finding_alone_warns_and_passes_with_default_settings() {
    for setup in [Setup::NoFile, Setup::InitFile] {
        let env = skipped_test(setup);
        for hook in HOOKS {
            let (code, stdout, stderr) = env.push(hook);
            assert_eq!(code, 0, "{setup:?} {hook:?}: {stdout}{stderr}");
            let text = shown(hook, &stdout, &stderr);
            assert!(
                text.contains("sum.test.js") && text.contains('⚠'),
                "{setup:?} {hook:?}: {text}"
            );
            assert!(text.starts_with("preci ✓"), "{setup:?} {hook:?}: {text}");
        }
    }
}

#[test]
fn a_clean_green_push_stays_silent() {
    let env = env(Setup::NoFile);
    for hook in HOOKS {
        assert_eq!(
            env.push(hook),
            (0, String::new(), String::new()),
            "{hook:?}"
        );
    }
}

#[test]
fn mode_warn_still_lets_a_failing_push_through() {
    let env = failing(Setup::Settings("mode: warn"));
    for hook in HOOKS {
        let (code, stdout, stderr) = env.push(hook);
        assert_eq!(code, 0, "{hook:?}: {stdout}{stderr}");
        let text = shown(hook, &stdout, &stderr);
        assert!(text.starts_with("preci ✗"), "{hook:?}: {text}");
    }
}

#[test]
fn mode_block_without_guard_still_blocks_on_a_guard_flag() {
    let env = skipped_test(Setup::Settings("mode: block"));
    let run = env.preci(&["run", "--agent"]);
    assert_eq!(run.status.code(), Some(2), "{run:?}");
    for hook in HOOKS {
        let (code, stdout, stderr) = env.push(hook);
        assert_eq!(code, blocked(hook), "{hook:?}: {stdout}{stderr}");
    }
}

#[test]
fn guard_block_under_mode_warn_blocks_on_the_guard_only() {
    let settings = Setup::Settings("mode: warn\nguard: block");
    let flagged = skipped_test(settings);
    let red = failing(settings);
    for hook in HOOKS {
        let (code, stdout, stderr) = flagged.push(hook);
        assert_eq!(code, blocked(hook), "{hook:?}: {stdout}{stderr}");
        let (code, stdout, stderr) = red.push(hook);
        assert_eq!(code, 0, "{hook:?}: {stdout}{stderr}");
    }
}

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_warning_guard_is_never_described_as_blocking() {
    let env = skipped_test(Setup::InitFile);
    let run = env.preci(&["run", "--json"]);
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    let report: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(report["guard_mode"], "warn", "{report}");
    let id = report["id"].as_str().unwrap();

    let digest = text(&env.preci(&["digest", id, "--agent"]));
    assert!(
        digest.starts_with("preci ✓ 1 check passed, ⚠ 1 guard warning"),
        "{digest}"
    );
    let explain = text(&env.preci(&["explain", id]));
    assert!(explain.contains("does not block"), "{explain}");
    assert!(!explain.contains("preci approve r_"), "{explain}");

    let status = text(&env.preci(&["status"]));
    assert!(status.contains("mode: block"), "{status}");
    assert!(status.contains("guard: warn"), "{status}");
    assert!(status.contains("passed"), "{status}");
    let status: Value = serde_json::from_slice(&env.preci(&["status", "--json"]).stdout).unwrap();
    assert_eq!(status["guard"], "warn", "{status}");

    let doctor = text(&env.preci(&["doctor"]));
    assert!(
        doctor.contains("a failing check blocks the push")
            && doctor.contains("a guard finding only warns"),
        "{doctor}"
    );
}

#[test]
fn a_blocking_guard_says_that_it_blocked() {
    let env = skipped_test(Setup::Settings("mode: block"));
    let run = env.preci(&["run", "--json"]);
    let report: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(report["guard_mode"], "block", "{report}");
    let id = report["id"].as_str().unwrap();

    let digest = text(&env.preci(&["digest", id, "--agent"]));
    assert!(
        digest.starts_with("preci ✗ blocked by 1 guard flag, 1 check passed"),
        "{digest}"
    );
    let mut human = env.command(&["digest", id]);
    let human = text(&human.env("PRECI_HUMAN", "1").output().unwrap());
    assert!(human.contains("✗ blocked by 1 guard flag"), "{human}");
    let explain = text(&env.preci(&["explain", id]));
    assert!(
        explain.contains(&format!("preci approve {id}")),
        "{explain}"
    );
}

#[test]
fn the_note_about_detected_checks_says_what_blocks() {
    let env = env(Setup::NoFile);
    let mut cmd = env.command(&["run"]);
    let out = text(&cmd.env("PRECI_HUMAN", "1").output().unwrap());
    assert!(
        out.contains("a failing check blocks the push, a guard finding only warns"),
        "{out}"
    );
}

/// The digest must name `program`, not blame the code, and end with a command to run.
fn assert_could_not_start(digest: &str, program: &str, check: &str) {
    assert!(
        digest.starts_with("preci ✗ 1 of 1 check could not start"),
        "{digest}"
    );
    assert!(digest.contains(&format!("`{program}`")), "{digest}");
    assert!(digest.contains("not installed"), "{digest}");
    assert!(!digest.contains("NEW"), "{digest}");
    assert!(!digest.contains("failed"), "{digest}");
    let last = digest.trim_end().lines().last().unwrap();
    let next = format!("preci run --only {check}");
    assert!(last.ends_with(&next), "{digest}");
}

#[test]
fn a_detected_check_whose_program_is_missing_says_so() {
    // What the step calls is not installed: the shell exits 127. It has to be a tool that preci
    // knows, or preci would not run the step unasked.
    let env = env(Setup::NoFile);
    env.write_step("zizmor .");
    env.commit("tool");
    for hook in HOOKS {
        let (code, stdout, stderr) = env.push(hook);
        // A check that did not run has not passed, so the push still waits for it.
        assert_eq!(code, blocked(hook), "{hook:?}: {stdout}{stderr}");
        if !matches!(hook, Hook::Git) {
            assert_could_not_start(&stderr, "zizmor", "ci/zizmor");
        }
        assert!(stderr.contains("zizmor"), "{hook:?}: {stderr}");
        assert!(stderr.contains("could not start"), "{hook:?}: {stderr}");
    }
    let report: Value = serde_json::from_slice(&env.preci(&["run", "--json"]).stdout).unwrap();
    assert_eq!(
        report["checks"][0]["not_started"]["program"], "zizmor",
        "{report}"
    );
    let explain = text(&env.preci(&["explain", "ci/zizmor"]));
    assert!(
        explain.contains("could not start") && explain.contains("Next: preci run --only ci/zizmor"),
        "{explain}"
    );
}

#[test]
fn a_check_command_that_does_not_exist_says_so() {
    for run in [
        "run: [\"preci-no-such-tool\"]",
        "run: \"preci-no-such-tool --all\"\n    shell: true",
    ] {
        let env = env(Setup::NoFile);
        env.fx.write(
            ".preci.yml",
            &format!("version: 1\nguard: warn\nchecks:\n  ci:\n    {run}\n"),
        );
        let out = env.preci(&["run", "--agent"]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_could_not_start(&text(&out), "preci-no-such-tool", "ci");
        let mut human = env.command(&["run"]);
        let human = text(&human.env("PRECI_HUMAN", "1").output().unwrap());
        assert!(human.contains("ci  could not start"), "{human}");
        assert!(human.trim_end().ends_with("preci run --only ci"), "{human}");
    }
}

#[test]
fn a_missing_working_folder_is_not_called_a_missing_program() {
    let env = env(Setup::NoFile);
    env.fx.write(
        ".preci.yml",
        "version: 1\nguard: warn\nchecks:\n  ci:\n    run: [\"git\", \"--version\"]\n    cwd: no/such/folder\n",
    );
    let digest = text(&env.preci(&["run", "--agent"]));
    assert!(digest.contains("could not start"), "{digest}");
    assert!(digest.contains("no/such/folder"), "{digest}");
    assert!(!digest.contains("not installed"), "{digest}");
    assert!(!env.dir().join("no").exists(), "the folder was created");
}

#[test]
fn a_real_failure_that_mentions_a_missing_command_is_still_a_failure() {
    let env = env(Setup::NoFile);
    env.write_tool(
        &["sh: 1: vitest: not found", "AssertionError: expected 1"],
        1,
    );
    env.commit("red");
    let digest = text(&env.preci(&["run", "--agent"]));
    assert!(digest.contains("1 of 1 check failed"), "{digest}");
}
