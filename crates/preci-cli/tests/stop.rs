//! Ctrl+C on `preci run`, and preci being ended: what a check started goes too, also what has left
//! its process group.

#![cfg(debug_assertions)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};

const HANG: Duration = Duration::from_secs(120);
/// How long what a stopped check started may take to be gone. Far less than it sleeps, or it would
/// pass by ending on its own.
const GONE: Duration = Duration::from_secs(30);

fn repo_with(away: &str, pids: &Path) -> FixtureRepo {
    let fx = fixture("empty");
    let quoted = |p: &Path| serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap();
    let config = format!(
        "version: 1\nchecks:\n  away:\n    run: [{}, --spawn-child-sleep-ms, \"600000\", --child-away, {away}, --pid-file, {}, --sleep-ms, \"120000\"]\n",
        quoted(&fake_tool_path()),
        quoted(pids),
    );
    fx.write(".preci.yml", &config);
    for args in [&["add", "-A"][..], &["commit", "-q", "-m", "checks"]] {
        let mut git = preci_testkit::sandboxed("git");
        let done = git.args(args).current_dir(fx.dir.path()).status();
        assert!(done.unwrap().success());
    }
    fx
}

fn pids(file: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let whole = text.rsplit_once('\n').map_or("", |(whole, _)| whole);
    whole.lines().map(str::to_string).collect()
}

fn alive(pid: &str) -> bool {
    if cfg!(windows) {
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    } else {
        let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
        let stat = String::from_utf8_lossy(&out.unwrap().stdout)
            .trim()
            .to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    }
}

fn wait_until(what: &str, limit: Duration, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < limit, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `signal`: what the terminal or a person sends. Windows has no way to send Ctrl+C to one process
/// only, so there preci is ended.
fn ended_by(signal: &str) {
    for away in ["group", "session", "orphan"] {
        let extra = tempfile::tempdir().unwrap();
        let file = extra.path().join("pids");
        let fx = repo_with(away, &file);
        let mut cmd = preci_testkit::preci_command();
        cmd.arg("run")
            .current_dir(fx.dir.path())
            .env("PRECI_HOME", extra.path().join("home"))
            .env("PRECI_HUMAN", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // A terminal sends Ctrl+C to the whole group in the foreground.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut preci = cmd.spawn().unwrap();
        wait_until("the check runs", HANG, || !pids(&file).is_empty());
        if cfg!(windows) {
            preci.kill().unwrap();
        } else {
            let group = format!("-{}", preci.id());
            let sent = Command::new("kill").args([signal, "--", &group]).status();
            assert!(sent.unwrap().success());
        }
        preci.wait().unwrap();
        for pid in pids(&file) {
            wait_until(&format!("{away}: {pid} ends"), GONE, || !alive(&pid));
        }
    }
}

#[test]
fn ctrl_c_ends_what_left_the_group() {
    ended_by("-INT");
}

#[test]
fn preci_that_is_killed_leaves_nothing_behind() {
    ended_by("-KILL");
}
