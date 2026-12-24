//! A detached child must not hold the hook's output pipes open.
//!
//! A host that reads a hook's stdout/stderr to EOF (Node's `close` event) would otherwise wait
//! for the child. On Windows a child inherits the parent's inheritable handles unless preci
//! clears them (`preci_core::proc::spawn_detached`), so these tests read both pipes to EOF while
//! the background work is still running.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::json;

/// How long the pipes get to reach EOF, counted from the moment preci has exited, so a slow
/// machine does not count against it. The background check cannot finish before the test opens
/// its gate (and gives up after 60 s on its own), so a pipe still open at the end of this window
/// is held by the child.
const PIPE_CLOSE: Duration = Duration::from_secs(30);

/// Only stops a hung test; nothing is measured against it.
const HANG: Duration = Duration::from_secs(600);

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

fn git(dir: &Path, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}");
}

/// `p` as a double-quoted YAML/JSON string with forward slashes.
fn quoted(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap()
}

/// A repo whose one check keeps running until the file `gate` exists, then passes. The test
/// opens the gate when it has finished looking, so "still running" never depends on a stopwatch.
fn slow_repo(mode: &str, gate: &Path) -> FixtureRepo {
    let fx = fixture("empty");
    let tool = quoted(&fake_tool_path());
    let gate = quoted(gate);
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nmode: {mode}\nchecks:\n  fake:\n    run: [{tool}, \"--wait-for-file\", {gate}, \"--exit\", \"0\"]\n"
        ),
    );
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    fx
}

/// Run `cmd` with piped stdout and stderr, feed it `stdin`, wait for it to exit and read both
/// pipes to EOF. Panics if EOF does not arrive within [`PIPE_CLOSE`] of the exit, which is what
/// a pipe held by a child looks like.
fn run_and_close_pipes(mut cmd: Command, stdin: &str) -> (String, String) {
    for v in AGENT_ENV {
        cmd.env_remove(v);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let tx2 = tx.clone();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send((0, s));
    });
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        let _ = tx2.send((1, s));
    });
    // First wait for preci itself, however slow; only then does an open pipe mean a holder.
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < HANG, "preci never exited");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut got = [String::new(), String::new()];
    for _ in 0..2 {
        let (i, s) = rx.recv_timeout(PIPE_CLOSE).unwrap_or_else(|_| {
            panic!("a pipe was still open {PIPE_CLOSE:?} after preci exited: a child inherited it")
        });
        got[i] = s;
    }
    let [o, e] = got;
    (o, e)
}

/// The folder of the one run this repo has.
fn only_run(fx: &FixtureRepo) -> PathBuf {
    let runs = fx.repo.common_dir.join("preci").join("runs");
    let dirs: Vec<PathBuf> = std::fs::read_dir(&runs)
        .expect("a run was started")
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    dirs[0].clone()
}

/// The background run is still going now, and it was alive all along: it has no verdict while
/// its check is held on the gate, and it passes once the gate opens. (A run that died at once
/// would have closed the pipes too, and never gets a verdict.)
fn assert_still_running_then_passes(fx: &FixtureRepo, gate: &Path) {
    let done = only_run(fx).join("done");
    assert!(
        !done.exists(),
        "the run finished before its gate was opened"
    );
    std::fs::write(gate, "").unwrap();
    let started = Instant::now();
    loop {
        if let Ok(code) = std::fs::read_to_string(&done) {
            assert_eq!(code.trim(), "0", "the background run did not pass");
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "the background run never finished: it died before the gate opened"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn run_detach_does_not_hold_the_callers_pipes() {
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("open");
    let fx = slow_repo("warn", &gate);
    let mut cmd = preci_testkit::preci_command();
    cmd.args(["run", "--detach"]).current_dir(fx.dir.path());
    let (out, _) = run_and_close_pipes(cmd, "");
    // EOF arrived while the background work was still running.
    assert_still_running_then_passes(&fx, &gate);
    assert!(out.trim().starts_with("r_"), "prints the run id: {out:?}");
}

#[test]
fn async_mode_hook_does_not_hold_the_hosts_pipes() {
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("open");
    let fx = slow_repo("async", &gate);
    let payload = json!({
        "tool_name": "Bash",
        "tool_input": {"command": "git push origin main"},
        "cwd": fx.dir.path(),
    })
    .to_string();
    let mut cmd = preci_testkit::preci_command();
    cmd.args(["hook", "claude", "pre-tool-use"])
        .current_dir(fx.dir.path());
    let (out, _) = run_and_close_pipes(cmd, &payload);
    assert_still_running_then_passes(&fx, &gate);
    assert!(
        out.contains("started the checks in the background"),
        "{out}"
    );
}
