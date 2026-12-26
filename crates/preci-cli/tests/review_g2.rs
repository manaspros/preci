//! The recheck of review G, through the real binary: other ways to turn a failing check green, and
//! what the push after a long run takes over.

#![cfg(debug_assertions)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture, write_program};
use serde_json::Value;

const HANG: Duration = Duration::from_secs(120);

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
        write_program(&hook, script);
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

/// Fails with this output the first time and passes the second time.
fn fails_once(log: &str, exit: i32) -> Place {
    let script =
        format!("if [ -f DIR/once ]; then exit 0; fi; touch DIR/once; cat DIR/log; exit {exit}");
    let place = Place::new(
        "",
        &format!(
            "  unit:\n    rerun_failed: 0\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"
        ),
    );
    std::fs::write(place.file("log"), log).unwrap();
    place
}

/// The computer has 12 of 16 GB free, and `rerun_failed: 0` says that nothing runs again.
fn turns_green(log: &str, exit: i32) -> bool {
    let place = fails_once(log, exit);
    let out = place.preci(&["run", "--json"]).output().unwrap();
    out.status.success()
}

#[track_caller]
fn none_turns_green(cases: &[(&str, &str, i32)]) {
    let green: Vec<&str> = std::thread::scope(|s| {
        let runs: Vec<_> = cases
            .iter()
            .map(|(what, log, exit)| (*what, s.spawn(move || turns_green(log, *exit))))
            .collect();
        runs.into_iter()
            .filter_map(|(what, run)| run.join().unwrap().then_some(what))
            .collect()
    });
    assert!(
        green.is_empty(),
        "a failing check became a pass: {green:#?}"
    );
}

#[test]
fn a_failure_in_words_that_preci_does_not_know_is_not_turned_green() {
    none_turns_green(&[
        ("TAP", "MemoryError\nnot ok 2 - adds\n", 1),
        (
            "go build",
            "MemoryError\n./main.go:5:2: declared and not used: x\n",
            1,
        ),
        (
            "flake8",
            "MemoryError\na.py:1:1: F401 'os' imported but unused\n",
            1,
        ),
        ("a script", "MemoryError\nwrong sum: 5 instead of 4\n", 1),
        ("a formatter", "MemoryError\nWould reformat: a.py\n", 1),
    ]);
}

#[test]
fn a_crash_or_a_kill_is_not_turned_green() {
    none_turns_green(&[
        (
            "a crash",
            "MemoryError\nSegmentation fault (core dumped)\n",
            139,
        ),
        ("killed by its own time limit", "still waiting\n", 137),
    ]);
}

/// The test is about running out of memory. It fails, because the text is wrong.
#[test]
fn a_failing_test_about_memory_is_not_turned_green() {
    let cargo = "running 1 test\ntest says_so ... FAILED\n\nfailures:\n\n---- says_so stdout ----\n\nthread 'says_so' panicked at src/lib.rs:7:5:\nwrong text: memory allocation of 8 bytes failed\n\nfailures:\n    says_so\n\ntest result: FAILED. 0 passed; 1 failed\n";
    none_turns_green(&[("cargo test", cargo, 101)]);
}

/// The checks take longer than the agent's tool waits, and the guard holds the push. After the
/// approval the next push goes through.
#[test]
fn an_approval_counts_for_the_push_after_a_long_run() {
    let slow = "  build:\n    run: [TOOL, \"--sleep-ms\", \"8000\"]\n";
    let place = Place::new("guard: block\n", slow);
    place.git(&["push", "-q", "--no-verify", "-u", "origin", "main"]);
    place
        .fx
        .write("a.test.js", "test.skip('adds', () => {});\n");
    place.commit("skip a test");
    let push = |patience: &str| {
        let mut cmd = place.git_cmd(&["push", "origin", "main"]);
        cmd.env("PRECI_AGENT_TIMEOUT", patience).output().unwrap()
    };
    let first = push("4s");
    assert!(
        all(&first).contains("goes on in the background"),
        "{}",
        all(&first)
    );
    let wait = place.preci(&["wait"]).output().unwrap();
    assert_eq!(wait.status.code(), Some(2), "{}", all(&wait));
    let text = all(&wait);
    let id = text
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .find(|w| w.starts_with("r_"))
        .unwrap();
    let mut approve = place.preci(&["approve", id]);
    let out = approve
        .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", all(&out));
    // On a busy computer even a cached run can take longer than the first patience.
    let second = push("5m");
    assert!(second.status.success(), "{}", all(&second));
}

/// The check adds to a file all the time and would do so for a minute.
#[test]
fn a_killed_agent_takes_its_background_run_along() {
    let place = Place::new(
        "",
        "  slow:\n    run: [TOOL, \"--beat\", \"DIR/beat\", \"--sleep-ms\", \"60000\"]\n",
    );
    let beats = || std::fs::metadata(place.file("beat")).map_or(0, |m| m.len());
    let mut run = place.preci(&["run", "--agent"]);
    let run = piped({
        run.env("PRECI_AGENT_TIMEOUT", "5m");
        run
    });
    until("the check runs", || beats() > 0);
    let mut run = run;
    run.kill().unwrap();
    run.wait().unwrap();
    std::thread::sleep(Duration::from_secs(5));
    let before = beats();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(before, beats(), "the check still runs");
}

// ---- what stays of the second try ----

/// Fails once in a way that preci reads as a lack of memory, in a test that its report names. The
/// second try writes the report file again, and there nothing has failed.
fn one_test_lacks_memory(reruns: u32) -> Place {
    let script = "if [ -f DIR/once ]; then cp DIR/good out.xml; exit 0; fi; touch DIR/once; cp DIR/bad out.xml; echo MemoryError; exit 1";
    let place = Place::new(
        "",
        &format!(
            "  unit:\n    kind: test\n    rerun_failed: {reruns}\n    report: {{ format: junit, path: out.xml }}\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"
        ),
    );
    place.fx.write(".gitignore", "out.xml\n");
    place.commit("ignore the report");
    let suite = |inner: &str| {
        format!(
            "<testsuites><testsuite name=\"s\" tests=\"1\"><testcase classname=\"t\" name=\"test_big\">{inner}</testcase></testsuite></testsuites>\n"
        )
    };
    std::fs::write(place.file("good"), suite("")).unwrap();
    let bad = suite("<failure message=\"MemoryError\">MemoryError</failure>");
    std::fs::write(place.file("bad"), bad).unwrap();
    place
}

#[test]
fn the_failure_that_stands_names_the_test_and_gives_a_hint() {
    let place = one_test_lacks_memory(0);
    let out = place.preci(&["run", "--agent"]).output().unwrap();
    let text = all(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("test_big"), "{text}");
    assert!(text.contains("may have run out of memory"), "{text}");
    assert!(!text.contains("NOT CHECKED"), "{text}");
    assert!(
        String::from_utf8_lossy(&out.stdout).chars().count() <= 1600,
        "{text}"
    );
}

#[test]
fn with_reruns_it_is_flaky_and_says_so() {
    let place = one_test_lacks_memory(1);
    let out = place.preci(&["run", "--json"]).output().unwrap();
    let r = report(&out);
    assert!(out.status.success(), "{r}");
    assert_eq!(r["checks"][0]["failures"][0]["novelty"], "flaky", "{r}");
}

/// The first try failed with room for all, the second one on a computer that is at its end.
#[test]
fn a_shortage_of_the_second_try_does_not_excuse_the_first() {
    let script = "echo MemoryError; if [ -f DIR/once ]; then cp DIR/low DIR/low.new; mv -f DIR/low.new DIR/computer; sleep 1; exit 1; fi; touch DIR/once; exit 1";
    let place = Place::new(
        "",
        &format!(
            "  unit:\n    rerun_failed: 0\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"
        ),
    );
    std::fs::write(place.file("low"), "16000 300 8").unwrap();
    let out = place.git_cmd(&["push", "origin", "main"]).output().unwrap();
    assert!(!out.status.success(), "{}", all(&out));
}

/// The second try has to be alone, and another run goes on for longer than anyone waits.
#[test]
fn a_second_try_without_a_turn_does_not_excuse_the_first() {
    let script = "echo MemoryError; exit 1";
    let place = Place::new(
        "",
        &format!(
            "  long:\n    run: [TOOL, \"--touch-file\", \"DIR/up\", \"--sleep-ms\", \"60000\"]\n  unit:\n    rerun_failed: 0\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"
        ),
    );
    let mut owner = piped(place.preci(&["run", "--only", "long"]));
    until("the long check runs", || place.file("up").exists());
    let mut run = place.preci(&["run", "--only", "unit"]);
    let run = piped({
        run.env("PRECI_TEST_WAIT_MS", "5000");
        run
    });
    let runs = place.fx.repo.common_dir.join("preci/runs");
    until("the first try is over", || {
        let runs = std::fs::read_dir(&runs).into_iter().flatten().flatten();
        runs.into_iter()
            .any(|run| run.path().join("unit.first.log").exists())
    });
    place.computer(16_000, 300);
    let out = run.wait_with_output().unwrap();
    owner.kill().unwrap();
    owner.wait().unwrap();
    let text = all(&out);
    assert!(!out.status.success(), "{text}");
    assert!(!text.contains("NOT CHECKED"), "{text}");
    assert!(text.contains("may have run out of memory"), "{text}");
}

/// Node ends itself at the limit of its heap. With a larger one the computer runs out. That is no
/// result: no pass, no bug of the code, and nothing goes ahead.
#[test]
fn what_fits_neither_heap_nor_computer_is_not_enough_memory() {
    let script = "if [ -f DIR/once ]; then cp DIR/low DIR/low.new; mv -f DIR/low.new DIR/computer; sleep 1; exit 137; fi; touch DIR/once; echo 'FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory'; exit 134";
    let place = Place::new(
        "",
        &format!(
            "  types:\n    rerun_failed: 0\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"
        ),
    );
    std::fs::write(place.file("low"), "16000 300 8").unwrap();
    let out = place.git_cmd(&["push", "origin", "main"]).output().unwrap();
    let text = all(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("not enough memory"), "{text}");
    assert!(text.contains("does not fit the memory here"), "{text}");
    assert!(!text.contains("may have run out"), "{text}");
}

/// The second try had room for its heap and went over the `memory` of the check: a larger container
/// would change nothing, and preci must say which limit it was.
#[test]
fn a_second_try_over_its_own_limit_is_blamed_on_that_limit() {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    let script = format!(
        "if [ -f DIR/once ]; then exec '{tool}' --allocate-mb 500 --sleep-ms 3000; fi; touch DIR/once; echo 'FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory'; exit 134"
    );
    let place = Place::new(
        "",
        &format!(
            "  types:\n    rerun_failed: 0\n    memory: 300MB\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"
        ),
    );
    let out = place.git_cmd(&["push", "origin", "main"]).output().unwrap();
    let text = all(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("its own limit of 300 MB"), "{text}");
    assert!(!text.contains("does not fit the memory here"), "{text}");
}

/// Only Node's own end at its heap makes a failure one without a result. Other words about memory
/// in the first try don't, also when the second one is short.
#[test]
fn other_words_about_memory_leave_the_first_failure_standing() {
    let script = "echo MemoryError; if [ -f DIR/once ]; then cp DIR/low DIR/low.new; mv -f DIR/low.new DIR/computer; sleep 1; exit 137; fi; touch DIR/once; exit 134";
    let place = Place::new(
        "",
        &format!(
            "  unit:\n    rerun_failed: 0\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"
        ),
    );
    std::fs::write(place.file("low"), "16000 300 8").unwrap();
    let out = place.git_cmd(&["push", "origin", "main"]).output().unwrap();
    let text = all(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("may have run out of memory"), "{text}");
    assert!(!text.contains("does not fit the memory here"), "{text}");
}

/// A first run has only the guess, and two workers. That it ran out of memory is no pass: it runs
/// again, alone and with one.
#[test]
fn a_first_run_that_runs_out_of_memory_runs_again_with_one_worker() {
    let script = "if [ -f DIR/once ]; then exit 1; fi; touch DIR/once; echo MemoryError; cp DIR/low DIR/low.new; mv -f DIR/low.new DIR/computer; sleep 1; exit 137";
    let place = Place::new(
        "",
        &format!(
            "  unit:\n    rerun_failed: 0\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"
        ),
    );
    // Two cores.
    std::fs::write(place.file("computer"), "16000 12000 2").unwrap();
    std::fs::write(place.file("low"), "16000 300 2").unwrap();
    let mut run = place.preci(&["run"]);
    let out = run.env("PRECI_HUMAN", "1").output().unwrap();
    let text = all(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("alone, with 1 worker"), "{text}");
}

// ---- a log that the disk has no room for ----

/// `git push` with a check that says `words` and fails, on a full disk with room for `log` bytes
/// of its log.
fn push_without_a_log(words: &str, log: &str) -> Output {
    let place = Place::new(
        "",
        &format!("  build:\n    run: [TOOL, \"--say\", \"{words}\", \"--exit\", \"1\"]\n"),
    );
    let mut cmd = place.git_cmd(&["push", "origin", "main"]);
    cmd.env("PRECI_TEST_DISK_MB", "10")
        .env("PRECI_TEST_LOG_BYTES", log);
    cmd.output().unwrap()
}

#[test]
fn what_the_log_could_not_take_still_counts() {
    let out = push_without_a_log("error: 3 rules are broken", "5");
    assert!(!out.status.success(), "{}", all(&out));
}

/// The tool itself says nothing about the disk.
#[test]
fn a_log_that_could_not_be_written_is_a_full_disk() {
    let out = push_without_a_log("cannot go on", "5");
    let text = all(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("not enough disk space"), "{text}");
}

#[test]
fn a_log_that_could_not_be_created_is_a_full_disk() {
    let out = push_without_a_log("cannot go on", "none");
    let text = all(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("not enough disk space"), "{text}");
}

// ---- the result that a long run leaves for the next push ----

/// A failing check that takes longer than the agent's tool waits. The first push has handed over,
/// and the run is over.
fn after_a_long_run() -> (Place, impl Fn(&Place) -> Output) {
    let place = Place::new(
        "",
        "  build:\n    run: [TOOL, \"--append-to\", \"DIR/starts\", \"--sleep-ms\", \"8000\", \"--exit\", \"1\"]\n",
    );
    let push = |place: &Place| {
        let mut cmd = place.git_cmd(&["push", "origin", "main"]);
        cmd.env("PRECI_AGENT_TIMEOUT", "4s").output().unwrap()
    };
    let first = push(&place);
    assert!(hands_over(&first), "{}", all(&first));
    place.preci(&["wait"]).output().unwrap();
    (place, push)
}

fn hands_over(out: &Output) -> bool {
    all(out).contains("goes on in the background")
}

fn starts(place: &Place) -> usize {
    std::fs::read_to_string(place.file("starts")).map_or(0, |t| t.lines().count())
}

#[test]
fn the_result_of_a_long_run_is_taken_once() {
    let (place, push) = after_a_long_run();
    let second = push(&place);
    assert!(!hands_over(&second), "{}", all(&second));
    assert_eq!(starts(&place), 1);
    let third = push(&place);
    assert!(hands_over(&third), "{}", all(&third));
    until("a new run starts the check", || starts(&place) == 2);
    place.preci(&["wait"]).output().unwrap();
}

/// A run that was killed has no `done`, whatever else it wrote.
#[test]
fn the_result_of_a_killed_run_is_not_taken() {
    let (place, push) = after_a_long_run();
    let runs = place.fx.repo.common_dir.join("preci/runs");
    let mut ended = 0;
    for run in std::fs::read_dir(runs).unwrap().flatten() {
        ended += usize::from(std::fs::remove_file(run.path().join("done")).is_ok());
    }
    assert_eq!(ended, 1);
    let second = push(&place);
    assert!(hands_over(&second), "{}", all(&second));
    until("a new run starts the check", || starts(&place) == 2);
    place.preci(&["wait"]).output().unwrap();
}
