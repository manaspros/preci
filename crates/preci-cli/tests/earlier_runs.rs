//! Which earlier runs count as "the checks passed" for the Stop hook and for signoff.

use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::json;

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("run git")
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `run:` value of a check that exits `code`.
fn exits(code: i32) -> String {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    format!("[{}, \"--exit\", \"{code}\"]", json!(tool))
}

/// Run preci in `dir` and return (exit code, stdout, stderr).
fn preci(dir: &Path, cfg: &Path, args: &[&str], stdin: &str) -> (i32, String, String) {
    let mut cmd = preci_testkit::preci_command();
    cmd.args(args)
        .current_dir(dir)
        .env("PRECI_CONFIG_DIR", cfg)
        .env("PRECI_TEST_POLL_MS", "100")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for v in [
        "CLAUDECODE",
        "CODEX_SANDBOX",
        "CURSOR_AGENT",
        "COPILOT_AGENT",
        "PRECI_HUMAN",
    ] {
        cmd.env_remove(v);
    }
    let mut child = cmd.spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn push_payload(dir: &Path, command: &str) -> String {
    json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": dir}).to_string()
}

struct World {
    fx: FixtureRepo,
    cfg: tempfile::TempDir,
}

/// A branch `feat` with one new file, in a repo whose `main` has `checks`.
fn world(checks: &str) -> World {
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        &format!("version: 1\nmode: block\nchecks:\n{checks}"),
    );
    git_ok(fx.dir.path(), &["add", "-A"]);
    git_ok(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    git_ok(fx.dir.path(), &["checkout", "-q", "-b", "feat"]);
    fx.write("new.txt", "change\n");
    git_ok(fx.dir.path(), &["add", "-A"]);
    git_ok(fx.dir.path(), &["commit", "-q", "-m", "change"]);
    World {
        fx,
        cfg: tempfile::tempdir().unwrap(),
    }
}

impl World {
    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }
    fn preci(&self, args: &[&str]) -> (i32, String, String) {
        preci(self.dir(), self.cfg.path(), args, "{}")
    }
    fn stop(&self) -> i32 {
        self.preci(&["hook", "claude", "stop"]).0
    }
}

fn check(name: &str, code: i32, extra: &str) -> String {
    format!("  {name}:\n    run: {}\n{extra}", exits(code))
}

#[test]
fn stop_accepts_the_run_after_signoff_amended_the_commit() {
    let w = world(&check("ok", 0, ""));
    let remote = tempfile::tempdir().unwrap();
    git_ok(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
    let url = remote.path().to_string_lossy().into_owned();
    git_ok(w.dir(), &["remote", "add", "origin", &url]);
    git_ok(w.dir(), &["push", "-q", "origin", "main"]);
    assert_eq!(w.preci(&["add", "signoff"]).0, 0);
    let command = "git push origin feat";
    let (code, _, err) = preci(
        w.dir(),
        w.cfg.path(),
        &["hook", "claude", "pre-tool-use"],
        &push_payload(w.dir(), command),
    );
    assert_eq!(code, 0, "{err}");
    let log = git(w.dir(), &["log", "-1", "--format=%B"]);
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("Preci-Verified:"),
        "signoff must have amended HEAD"
    );
    git_ok(w.dir(), &["push", "-q", "origin", "feat"]);
    let (code, _, err) = w.preci(&["hook", "claude", "stop"]);
    assert_eq!(code, 0, "{err}");
}

#[test]
fn stop_rejects_a_run_of_a_commit_with_other_files() {
    let w = world(&check("ok", 0, ""));
    assert_eq!(w.preci(&["run"]).0, 0);
    assert_eq!(w.stop(), 0);
    w.fx.write("second.txt", "x");
    git_ok(w.dir(), &["add", "-A"]);
    git_ok(w.dir(), &["commit", "-q", "-m", "second"]);
    // Deleting leaves no file whose time could give the change away.
    git_ok(w.dir(), &["rm", "-q", "second.txt", "new.txt"]);
    w.fx.write(".keep", "");
    git_ok(w.dir(), &["add", "-A"]);
    git_ok(w.dir(), &["commit", "-q", "-m", "gone"]);
    assert_eq!(w.stop(), 2);
}

#[test]
fn a_partial_run_does_not_satisfy_the_stop_hook() {
    let w = world(&(check("ok", 0, "") + &check("bad", 1, "")));
    assert_eq!(w.preci(&["run"]).0, 1);
    assert_eq!(w.stop(), 2);
    assert_eq!(w.preci(&["run", "--only", "ok"]).0, 0);
    assert_eq!(w.stop(), 2, "`bad` still fails");
}

#[test]
fn checks_skipped_for_a_reason_count_as_covered() {
    let w = world(
        &(check("ok", 0, "")
            + &check("docs", 1, "    paths: [\"docs/**\"]\n")
            + &check("hosted", 1, "    where: remote\n")),
    );
    assert_eq!(w.preci(&["run"]).0, 0);
    assert_eq!(w.stop(), 0);
}

#[test]
fn signoff_does_not_vouch_for_a_partial_run() {
    let w = world(&(check("ok", 0, "") + &check("bad", 1, "")));
    assert_eq!(w.preci(&["run", "--only", "ok"]).0, 0);
    let (code, out, err) = w.preci(&["signoff", "--post"]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(err.contains("bad") && err.contains("preci run"), "{err}");
}
