//! Review G of preci on a computer short of memory, through the real binary.

#![cfg(debug_assertions)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::Value;

const HANG: Duration = Duration::from_secs(120);
const FULL_DISK: &str =
    "  build:\n    run: [TOOL, \"--say\", \"No space left on device\", \"--exit\", \"1\"]\n";

/// A repo with a remote and the pre-push hook, on a computer of our own making.
struct Place {
    fx: FixtureRepo,
    extra: tempfile::TempDir,
}

impl Place {
    /// TOOL is the fake tool, DIR a folder outside the repo.
    fn new(top: &str, checks: &str) -> Place {
        let place = Place {
            fx: fixture("empty"),
            extra: tempfile::tempdir().unwrap(),
        };
        place.computer(16_000, 12_000);
        place.config(top, checks);
        place.commit("checks");
        let remote = place.file("remote.git");
        let url = remote.to_string_lossy().into_owned();
        place.git(&["init", "-q", "--bare", "-b", "main", &url]);
        place.git(&["remote", "add", "origin", &url]);
        let hook = place.fx.repo.common_dir.join("hooks/pre-push");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let script = preci_agents::githook::script(&preci_testkit::preci_exe());
        std::fs::write(&hook, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        place
    }

    fn root(&self) -> &Path {
        self.fx.dir.path()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.extra.path().join(name)
    }

    fn config(&self, top: &str, checks: &str) {
        let slashes = |p: &Path| p.to_string_lossy().replace('\\', "/");
        let checks = checks
            .replace("TOOL", &format!("\"{}\"", slashes(&fake_tool_path())))
            .replace("DIR", &slashes(self.extra.path()));
        let text = format!("version: 1\nmode: block\n{top}checks:\n{checks}");
        self.fx.write(".preci.yml", &text);
    }

    fn computer(&self, total_mb: u64, left_mb: u64) {
        // In one step: a check that runs reads it all the time.
        let new = self.file("computer.new");
        std::fs::write(&new, format!("{total_mb} {left_mb} 8")).unwrap();
        until("the file can be replaced", || {
            std::fs::rename(&new, self.file("computer")).is_ok()
        });
    }

    fn with_env(&self, mut cmd: Command) -> Command {
        cmd.env("PRECI_TEST_MACHINE", self.file("computer"))
            .env("NO_COLOR", "1")
            .stdin(Stdio::null());
        for v in [
            "CLAUDECODE",
            "CODEX_SANDBOX",
            "CURSOR_AGENT",
            "COPILOT_AGENT",
            "PRECI_HUMAN",
            "PRECI_AGENT_TIMEOUT",
        ] {
            cmd.env_remove(v);
        }
        cmd
    }

    fn preci(&self, args: &[&str]) -> Command {
        let mut cmd = self.with_env(preci_testkit::preci_command());
        cmd.args(args).current_dir(self.root());
        cmd
    }

    fn git_cmd(&self, args: &[&str]) -> Command {
        let mut cmd = self.with_env(preci_testkit::sandboxed("git"));
        cmd.current_dir(self.root())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args);
        cmd
    }

    fn git(&self, args: &[&str]) {
        let out = self.git_cmd(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", all(&out));
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    /// `git push`, on a disk with 10 MB left.
    fn push_on_a_full_disk(&self) -> Command {
        let mut cmd = self.git_cmd(&["push", "origin", "main"]);
        cmd.env("PRECI_TEST_DISK_MB", "10");
        cmd
    }

    fn lines(&self, name: &str) -> usize {
        std::fs::read_to_string(self.file(name)).map_or(0, |t| t.lines().count())
    }
}

fn all(out: &Output) -> String {
    format!(
        "[{:?}] {}{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < HANG, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn piped(mut cmd: Command) -> Child {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn report(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", all(out)))
}

/// A check that runs `script` in the shell that git brings along.
fn sh(name: &str, script: &str) -> String {
    format!("  {name}:\n    parser: pytest\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n")
}

// ---- findings ----

/// The next push takes what the run in the background found, also when that is a failure.
#[test]
fn a_long_run_that_fails_holds_the_next_push_without_a_new_run() {
    let place = Place::new(
        "",
        "  build:\n    run: [TOOL, \"--append-to\", \"DIR/starts\", \"--sleep-ms\", \"8000\", \"--exit\", \"1\"]\n",
    );
    let push = || {
        let mut cmd = place.git_cmd(&["push", "origin", "main"]);
        cmd.env("PRECI_AGENT_TIMEOUT", "4s").output().unwrap()
    };
    assert!(all(&push()).contains("goes on in the background"));
    place.preci(&["wait"]).output().unwrap();
    let second = push();
    assert!(!second.status.success(), "{}", all(&second));
    assert!(!all(&second).contains("goes on in the background"));
    assert_eq!(place.lines("starts"), 1);
}

#[test]
fn a_long_run_that_ends_unchecked_lets_the_next_push_through() {
    let place = Place::new(
        "",
        "  build:\n    run: [TOOL, \"--say\", \"No space left on device\", \"--sleep-ms\", \"8000\", \"--exit\", \"1\"]\n",
    );
    let push = || {
        let mut cmd = place.push_on_a_full_disk();
        cmd.env("PRECI_AGENT_TIMEOUT", "4s").output().unwrap()
    };
    let first = push();
    assert!(!first.status.success(), "{}", all(&first));
    let wait = place.preci(&["wait"]).output().unwrap();
    assert!(
        all(&wait).contains("goes ahead unchecked"),
        "{}",
        all(&wait)
    );
    let second = push();
    assert!(second.status.success(), "{}", all(&second));
}

/// On a computer with 12 of 16 GB free.
#[test]
fn a_failing_test_that_prints_a_memory_error_is_not_turned_green() {
    let script = "if [ -f DIR/once ]; then exit 0; fi; touch DIR/once; echo '=== short test summary info ==='; echo 'FAILED t.py::test_sum - assert 1 == 2'; echo MemoryError; exit 1";
    let place = Place::new("", &sh("unit", script));
    let out = place.preci(&["run", "--json"]).output().unwrap();
    let r = report(&out);
    assert!(
        !out.status.success() || r.to_string().contains("test_sum"),
        "a test failed and the report doesn't know of it: {r}"
    );
}

/// A compiler, a linter, any script: preci knows no test name and no file for this failure.
#[test]
fn a_failure_that_preci_cannot_parse_holds_the_push_too() {
    let script = "echo 'cache: No space left on device'; echo 'error: 3 rules are broken'; exit 1";
    let place = Place::new("", &sh("lint", script));
    let out = place.push_on_a_full_disk().output().unwrap();
    assert!(!out.status.success(), "{}", all(&out));
}

/// The first try finds a real problem, the second one ends before it gets that far.
#[test]
fn a_failure_of_the_first_try_still_holds_the_push() {
    let script = "echo MemoryError; if [ -f DIR/once ]; then exit 1; fi; touch DIR/once; echo '=== short test summary info ==='; echo 'FAILED t.py::test_sum - assert 1 == 2'; exit 1";
    let place = Place::new("", &sh("unit", script));
    place.computer(16_000, 300);
    let out = place.git_cmd(&["push", "origin", "main"]).output().unwrap();
    assert!(!out.status.success(), "{}", all(&out));
}

/// After a restart of the computer, or when somebody ended preci. An agent would wait for ever.
#[test]
fn nobody_is_told_to_wait_for_a_killed_run() {
    let place = Place::new(
        "",
        "  slow:\n    run: [TOOL, \"--touch-file\", \"DIR/up\", \"--sleep-ms\", \"60000\"]\n",
    );
    let run = piped(place.preci(&["run"]));
    until("the check runs", || place.file("up").exists());
    stop(run);
    let wait = place.preci(&["wait", "--timeout", "5s"]).output().unwrap();
    assert!(!all(&wait).contains("still going"), "{}", all(&wait));
}

// ---- what no test noticed ----

#[test]
fn a_real_failure_beside_a_full_disk_holds_the_push() {
    let script = "echo '=== short test summary info ==='; echo 'FAILED t.py::test_sum - assert 1 == 2'; echo 'No space left on device'; exit 1";
    let place = Place::new("", &sh("unit", script));
    let out = place.push_on_a_full_disk().output().unwrap();
    assert!(!out.status.success(), "{}", all(&out));
    assert!(all(&out).contains("test_sum"), "{}", all(&out));
}

#[test]
fn a_test_that_failed_for_the_full_disk_does_not() {
    let script = "echo '=== short test summary info ==='; echo 'FAILED t.py::test_save - OSError: No space left on device'; exit 1";
    let place = Place::new("", &sh("unit", script));
    let out = place.push_on_a_full_disk().output().unwrap();
    assert!(out.status.success(), "{}", all(&out));
    assert!(all(&out).contains("NOT CHECKED"), "{}", all(&out));
}

#[test]
fn an_agents_unchecked_push_goes_ahead_from_the_background_too() {
    let place = Place::new("", FULL_DISK);
    let mut push = place.push_on_a_full_disk();
    let out = push.env("PRECI_AGENT_TIMEOUT", "5m").output().unwrap();
    assert!(out.status.success(), "{}", all(&out));
    assert!(all(&out).contains("NOT CHECKED"), "{}", all(&out));
}

#[test]
fn an_edit_cannot_loosen_what_a_push_does_without_memory() {
    let place = Place::new("on_no_resources: block\n", FULL_DISK);
    place.git(&["push", "-q", "--no-verify", "-u", "origin", "main"]);
    place.config("on_no_resources: push\n", FULL_DISK);
    place.commit("let me through");
    let mut run = place.preci(&["run", "--json"]);
    let out = run.env("PRECI_TEST_DISK_MB", "10").output().unwrap();
    assert_eq!(report(&out)["on_no_resources"], "block", "{}", all(&out));
}

/// The computer has room for one check, and a long one runs.
fn beside_a_long_one(left_mb: u64) -> (Place, Child) {
    let place = Place::new(
        "",
        "  long:\n    run: [TOOL, \"--touch-file\", \"DIR/up\", \"--sleep-ms\", \"60000\"]\n  quick:\n    run: [TOOL]\n",
    );
    place.computer(8_000, left_mb);
    let owner = piped(place.preci(&["run", "--only", "long"]));
    until("the long check runs", || place.file("up").exists());
    (place, owner)
}

fn stop(mut run: Child) {
    run.kill().unwrap();
    run.wait().unwrap();
}

#[test]
fn a_mark_made_up_by_hand_does_not_jump_the_line() {
    let (place, owner) = beside_a_long_one(500);
    let out = place
        .preci(&["run", "--only", "quick"])
        .env("PRECI_INSIDE", "1-1")
        .env("PRECI_TEST_WAIT_MS", "1500")
        .output()
        .unwrap();
    stop(owner);
    assert!(all(&out).contains("waiting for memory"), "{}", all(&out));
    assert!(!out.status.success(), "{}", all(&out));
}

#[test]
fn after_the_longest_wait_a_check_starts_when_the_computer_has_room() {
    // Too little next to what the other was promised, enough for this one.
    let (place, owner) = beside_a_long_one(1_750);
    let out = place
        .preci(&["run", "--only", "quick"])
        .env("PRECI_TEST_WAIT_MS", "1500")
        .output()
        .unwrap();
    stop(owner);
    assert!(all(&out).contains("waiting for memory"), "{}", all(&out));
    assert!(out.status.success(), "{}", all(&out));
}

#[test]
fn waiting_for_checks_of_the_same_run_has_no_limit() {
    let place = Place::new(
        "",
        "  a:\n    run: [TOOL, \"--sleep-ms\", \"4000\"]\n  b:\n    run: [TOOL, \"--sleep-ms\", \"4000\"]\n",
    );
    place.computer(8_000, 500);
    let out = place
        .preci(&["run"])
        .env("PRECI_TEST_WAIT_MS", "1500")
        .output()
        .unwrap();
    assert!(all(&out).contains("waiting for memory"), "{}", all(&out));
    assert!(out.status.success(), "{}", all(&out));
}

const GATED: &str = "  slow:\n    env: { FLAVOUR: x }\n    run: [TOOL, \"--append-to\", \"DIR/starts\", \"--wait-for-file\", \"DIR/go\"]\n  other:\n    run: [TOOL]\n";

/// A run whose check has started and waits for the file `go`.
fn first_run(place: &Place) -> Child {
    let mut run = place.preci(&["run", "--json"]);
    // Full, and measured to be. A check that passes doesn't mind.
    run.env("PRECI_TEST_DISK_MB", "10");
    let run = piped(run);
    until("the first run has started its check", || {
        place.lines("starts") == 1
    });
    run
}

#[test]
fn a_run_of_anything_else_takes_no_result() {
    type Change = fn(&Place) -> Command;
    let other: [(&str, Change); 3] = [
        ("other checks", |p| p.preci(&["run", "--only", "slow"])),
        ("another environment", |p| {
            let mut cmd = p.preci(&["run"]);
            cmd.env("FLAVOUR", "y");
            cmd
        }),
        ("files that are not committed", |p| {
            p.fx.write("new.txt", "x");
            p.preci(&["run"])
        }),
    ];
    for (what, change) in other {
        let place = Place::new("", GATED);
        let first = first_run(&place);
        let second = piped(change(&place));
        until(what, || place.lines("starts") == 2);
        std::fs::write(place.file("go"), "").unwrap();
        first.wait_with_output().unwrap();
        second.wait_with_output().unwrap();
    }
}

/// The branch may differ between two worktrees of one commit.
#[test]
fn a_run_with_a_condition_takes_no_result() {
    let when = "  other:\n    when: \"branch == 'main'\"\n";
    let place = Place::new("", &GATED.replace("  other:\n", when));
    let first = first_run(&place);
    let second = piped(place.preci(&["run"]));
    until("the second run starts its check", || {
        place.lines("starts") == 2
    });
    std::fs::write(place.file("go"), "").unwrap();
    first.wait_with_output().unwrap();
    second.wait_with_output().unwrap();
}

/// The second run waits for the first. Then `meanwhile` happens, and the first one ends.
fn starts_of_two_equal_runs(checks: &str, meanwhile: impl Fn(&Place)) -> usize {
    let place = Place::new("", checks);
    let first = first_run(&place);
    let mut second = place.preci(&["run"]);
    second.env("PRECI_TEST_DISK_MB", "10");
    second.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut second = second.spawn().unwrap();
    let mut told = std::io::BufReader::new(second.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("is checking the same commit now") {
        line.clear();
        let read = std::io::BufRead::read_line(&mut told, &mut line).unwrap();
        assert!(read > 0, "it didn't wait");
    }
    meanwhile(&place);
    std::fs::write(place.file("go"), "").unwrap();
    first.wait_with_output().unwrap();
    std::io::copy(&mut told, &mut std::io::sink()).unwrap();
    second.wait().unwrap();
    place.lines("starts")
}

#[test]
fn a_result_is_only_taken_while_the_files_are_the_same() {
    assert_eq!(starts_of_two_equal_runs(GATED, |_| {}), 1);
    let edit = |p: &Place| p.fx.write("new.txt", "x");
    assert_eq!(starts_of_two_equal_runs(GATED, edit), 2);
}

#[test]
fn a_run_without_a_result_is_not_taken() {
    let checks = "  slow:\n    run: [TOOL, \"--append-to\", \"DIR/starts\", \"--wait-for-file\", \"DIR/go\", \"--say\", \"No space left on device\", \"--exit\", \"1\"]\n";
    assert_eq!(starts_of_two_equal_runs(checks, |_| {}), 2);
}

/// 16 GB, so 800 MB is low and 400 MB is the end.
#[test]
fn a_check_is_stopped_before_the_computer_hangs() {
    let place = Place::new(
        "",
        "  hungry:\n    run: [TOOL, \"--allocate-mb\", \"260\", \"--sleep-ms\", \"60000\"]\n",
    );
    place.computer(16_000, 200);
    let out = place.preci(&["run", "--json"]).output().unwrap();
    let r = report(&out);
    let used = &r["checks"][0]["resources"];
    let short = &used["shortage"];
    assert_eq!(short["computer"], true, "{r}");
    assert!(
        short["why"].as_str().unwrap().contains("preci stopped it"),
        "{r}"
    );
    assert!(!short["running"].as_array().unwrap().is_empty(), "{r}");
    assert_eq!(used["retried"], true, "{r}");
}

#[test]
fn a_small_check_and_a_short_dip_stop_nothing() {
    let place = Place::new("", "  calm:\n    run: [TOOL, \"--sleep-ms\", \"6000\"]\n");
    place.computer(16_000, 200);
    let out = place.preci(&["run"]).output().unwrap();
    assert!(out.status.success(), "{}", all(&out));

    let place = Place::new(
        "",
        "  hungry:\n    run: [TOOL, \"--allocate-mb\", \"260\", \"--touch-file\", \"DIR/up\", \"--sleep-ms\", \"5000\"]\n",
    );
    let run = piped(place.preci(&["run", "--json"]));
    until("the check has its memory", || place.file("up").exists());
    std::thread::sleep(Duration::from_millis(700));
    place.computer(16_000, 200);
    std::thread::sleep(Duration::from_millis(1200));
    place.computer(16_000, 12_000);
    let out = run.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", all(&out));
    let r = report(&out);
    assert_ne!(r["checks"][0]["resources"]["retried"], true, "{r}");
}
