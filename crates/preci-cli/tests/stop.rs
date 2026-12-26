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

fn quoted(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap()
}

/// A repo with one check, of which `check` says the rest.
fn repo_of(check: &str) -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        &format!("version: 1\nchecks:\n  away:\n    {check}\n"),
    );
    for args in [&["add", "-A"][..], &["commit", "-q", "-m", "checks"]] {
        let mut git = preci_testkit::sandboxed("git");
        let done = git.args(args).current_dir(fx.dir.path()).status();
        assert!(done.unwrap().success());
    }
    fx
}

fn repo_with(away: &str, pids: &Path) -> FixtureRepo {
    repo_of(&format!(
        "run: [{}, --spawn-child-sleep-ms, \"600000\", --child-away, {away}, --pid-file, {}, --sleep-ms, \"120000\"]",
        quoted(&fake_tool_path()),
        quoted(pids),
    ))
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

/// The same rules in the shell that stops the checks of a killed preci: a person's browser that a
/// check opened lives on, one that a test drives does not.
#[cfg(unix)]
#[test]
fn a_killed_preci_leaves_a_persons_browser() {
    for driven in [false, true] {
        let extra = tempfile::tempdir().unwrap();
        let file = extra.path().join("pids");
        let firefox = extra.path().join("firefox");
        std::fs::copy(fake_tool_path(), &firefox).unwrap();
        let headless = if driven { ", --child-headless" } else { "" };
        let run = format!(
            "[{}, --spawn-child-sleep-ms, \"600000\", --child-away, session, --pid-file, {}, --sleep-ms, \"120000\"{headless}]",
            quoted(&firefox),
            quoted(&file),
        );
        let fx = repo_of(&format!("run: {run}"));
        killed(&fx, extra.path(), || !pids(&file).is_empty());
        for pid in pids(&file) {
            if driven {
                wait_until(&format!("{pid} ends"), GONE, || !alive(&pid));
            } else {
                std::thread::sleep(Duration::from_secs(10));
                assert!(alive(&pid), "{pid} was ended");
                kill(&pid);
            }
        }
    }
}

/// An app of our own, opened as `open` opens any: launchd is its parent.
#[cfg(target_os = "macos")]
#[test]
fn a_killed_preci_leaves_an_app_that_the_check_opened() {
    let extra = tempfile::tempdir().unwrap();
    let app = extra.path().join("Stand In.app");
    let programs = app.join("Contents/MacOS");
    std::fs::create_dir_all(&programs).unwrap();
    std::fs::copy(fake_tool_path(), programs.join("stand-in")).unwrap();
    let plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
        <key>CFBundleExecutable</key><string>stand-in</string>\
        <key>CFBundleIdentifier</key><string>dev.preci.stand-in-2</string>\
        <key>CFBundlePackageType</key><string>APPL</string></dict></plist>";
    std::fs::write(app.join("Contents/Info.plist"), plist).unwrap();
    let open = format!(
        "open -n -a '{}' --args --sleep-ms 120000; sleep 100",
        app.display()
    );
    let fx = repo_of(&format!(
        "shell: true\n    run: [{}]",
        serde_json::to_string(&open).unwrap()
    ));
    let opened = || {
        let found = Command::new("pgrep")
            // The number is this test's own: the other app tests run beside it.
            .args(["-f", "Contents/MacOS/stand-in --sleep-ms 120000"])
            .output()
            .unwrap();
        let found = String::from_utf8_lossy(&found.stdout);
        found.lines().map(str::to_string).collect::<Vec<_>>()
    };
    killed(&fx, extra.path(), || !opened().is_empty());
    std::thread::sleep(Duration::from_secs(10));
    let all = opened();
    assert!(!all.is_empty(), "the app was ended");
    all.iter().for_each(|pid| kill(pid));
}

/// Start `preci run`, wait until the check runs, and kill preci.
#[cfg(unix)]
fn killed(fx: &FixtureRepo, extra: &Path, running: impl Fn() -> bool) {
    let mut cmd = preci_testkit::preci_command();
    cmd.arg("run")
        .current_dir(fx.dir.path())
        .env("PRECI_HOME", extra.join("home"))
        .env("PRECI_HUMAN", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut preci = cmd.spawn().unwrap();
    wait_until("the check runs", HANG, running);
    preci.kill().unwrap();
    preci.wait().unwrap();
}

#[cfg(unix)]
fn kill(pid: &str) {
    let _ = Command::new("kill").args(["-9", pid]).status();
}

/// The same for a killed preci: Python in a framework's bundle is no app of a person.
#[cfg(target_os = "macos")]
#[test]
fn a_killed_preci_ends_an_orphan_in_a_framework_bundle() {
    let extra = tempfile::tempdir().unwrap();
    let file = extra.path().join("pids");
    let programs = extra
        .path()
        .join("Python.framework/Versions/3.13/Resources/Python.app/Contents/MacOS");
    std::fs::create_dir_all(&programs).unwrap();
    std::fs::copy(fake_tool_path(), programs.join("Python")).unwrap();
    let run = format!(
        "run: [{}, --spawn-child-sleep-ms, \"600000\", --child-away, orphan, --pid-file, {}, --sleep-ms, \"120000\"]",
        quoted(&programs.join("Python")),
        quoted(&file),
    );
    let fx = repo_of(&run);
    killed(&fx, extra.path(), || !pids(&file).is_empty());
    for pid in pids(&file) {
        wait_until(&format!("{pid} ends"), GONE, || !alive(&pid));
    }
}

/// The same for a killed preci and an app whose program is a script that starts the real one.
#[cfg(target_os = "macos")]
#[test]
fn a_killed_preci_leaves_a_script_app() {
    use std::os::unix::fs::PermissionsExt;
    let extra = tempfile::tempdir().unwrap();
    let app = extra.path().join("Stand In.app");
    let programs = app.join("Contents/MacOS");
    std::fs::create_dir_all(&programs).unwrap();
    std::fs::copy(fake_tool_path(), programs.join("real-thing")).unwrap();
    let start = programs.join("stand-in");
    let script = "#!/bin/sh\n\"$(dirname \"$0\")/real-thing\" \"$@\"\n";
    std::fs::write(&start, script).unwrap();
    std::fs::set_permissions(&start, std::fs::Permissions::from_mode(0o755)).unwrap();
    let plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
        <key>CFBundleExecutable</key><string>stand-in</string>\
        <key>CFBundleIdentifier</key><string>dev.preci.stand-in-4</string>\
        <key>CFBundlePackageType</key><string>APPL</string></dict></plist>";
    std::fs::write(app.join("Contents/Info.plist"), plist).unwrap();
    let open = format!(
        "open -n -a '{}' --args --sleep-ms 120003; sleep 100",
        app.display()
    );
    let fx = repo_of(&format!(
        "shell: true\n    run: [{}]",
        serde_json::to_string(&open).unwrap()
    ));
    let opened = || {
        let found = Command::new("pgrep")
            .args(["-f", "MacOS/real-thing --sleep-ms 120003"])
            .output()
            .unwrap();
        let found = String::from_utf8_lossy(&found.stdout);
        found.lines().map(str::to_string).collect::<Vec<_>>()
    };
    killed(&fx, extra.path(), || !opened().is_empty());
    std::thread::sleep(Duration::from_secs(10));
    let all = opened();
    assert!(!all.is_empty(), "the app was ended");
    all.iter().for_each(|pid| kill(pid));
}
