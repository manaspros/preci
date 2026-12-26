//! The last recheck of G-1: what a second try may hide, on a computer with room and on one without.

#![cfg(debug_assertions)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture, write_program};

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

fn count(place: &Place, name: &str) -> usize {
    std::fs::read_to_string(place.file(name)).map_or(0, |t| t.lines().count())
}

/// 12 of 16 GB are free. Words and exit codes prove nothing then, whatever the tool.
#[test]
fn no_other_words_or_codes_turn_a_failure_green() {
    let cases = [
        (
            "java",
            "java.lang.OutOfMemoryError: Java heap space\nTests run: 3, Failures: 1\n",
            1,
        ),
        (
            "linker",
            "collect2: fatal error: ld terminated with signal 9 [Killed]\nundefined reference to `f'\n",
            1,
        ),
        (
            "node",
            "FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory\nnot ok 2 - adds\n",
            134,
        ),
        ("rust", "memory allocation of 8 bytes failed\n", 134),
        (
            "windows",
            "The paging file is too small for this operation to complete. (os error 1455)\n",
            1,
        ),
        (
            "disk",
            "write: No space left on device\nnot ok 2 - adds\n",
            1,
        ),
        (
            "node files",
            "Error: ENOSPC: no space left on device, write\n",
            1,
        ),
        ("nothing at all", "", 137),
    ];
    let bad: Vec<String> = std::thread::scope(|s| {
        let runs: Vec<_> = cases
            .iter()
            .map(|(what, log, exit)| {
                s.spawn(move || {
                    let place = fails_once(log, *exit);
                    let out = place.git_cmd(&["push", "origin", "main"]).output().unwrap();
                    let text = all(&out);
                    (out.status.success() || text.contains("NOT CHECKED"))
                        .then(|| format!("{what}: {text}"))
                })
            })
            .collect();
        runs.into_iter().filter_map(|r| r.join().unwrap()).collect()
    });
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The pass of the second try is not kept as a pass of these files.
#[test]
fn the_second_try_leaves_no_pass_behind() {
    let place = fails_once("MemoryError\nnot ok 2 - adds\n", 1);
    let out = place.preci(&["run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    std::fs::remove_file(place.file("once")).unwrap();
    let out = place.preci(&["run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    // And no log or report calls it one.
    let out = place.preci(&["run", "--json"]).output().unwrap();
    assert!(!all(&out).contains("\"cached\""), "{}", all(&out));
}

/// Nor is it one when the computer ran out of memory and the check passed after that.
#[test]
fn a_second_try_for_lack_of_memory_leaves_no_pass_behind() {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    let script = format!(
        "if [ -f DIR/once ]; then exit 0; fi; touch DIR/once; exec {tool} --allocate-mb 260 --sleep-ms 60000"
    );
    let place = Place::new(
        "",
        &format!("  unit:\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"),
    );
    place.computer(16_000, 200);
    let json = |place: &Place| {
        let out = place.preci(&["run", "--json"]).output().unwrap();
        let read = serde_json::from_slice::<serde_json::Value>(&out.stdout);
        read.unwrap_or_else(|_| panic!("{}", all(&out)))["checks"][0].clone()
    };
    let first = json(&place);
    assert_eq!(first["resources"]["retried"], true, "{first}");
    assert_eq!(first["status"], "passed", "{first}");
    place.computer(16_000, 12_000);
    let second = json(&place);
    assert_eq!(second["status"], "passed", "{second}");
}

#[test]
fn nothing_that_depends_on_the_failed_check_runs() {
    let script = "if [ -f DIR/once ]; then exit 0; fi; touch DIR/once; echo MemoryError; exit 1";
    let place = Place::new(
        "",
        &format!(
            "  unit:\n    rerun_failed: 0\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n  after:\n    depends_on: [unit]\n    run: [TOOL, \"--append-to\", \"DIR/after\"]\n"
        ),
    );
    let out = place.preci(&["run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert_eq!(count(&place, "after"), 0, "{}", all(&out));
}

/// No structured report: `rerun_failed` has nothing to run again, and that is no pass.
#[test]
fn reruns_do_not_excuse_what_preci_cannot_read() {
    let script = "if [ -f DIR/once ]; then exit 0; fi; touch DIR/once; echo MemoryError; exit 1";
    let place = Place::new(
        "",
        &format!(
            "  unit:\n    kind: test\n    rerun_failed: 1\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"
        ),
    );
    let out = place.git_cmd(&["push", "origin", "main"]).output().unwrap();
    assert!(!out.status.success(), "{}", all(&out));
}

/// The first try fails while the computer is measured to be at its end, with a problem in words
/// that preci doesn't know. `then` is what the second try does.
fn on_a_short_computer(then: &str) -> Place {
    let low = "cp DIR/low DIR/n; mv -f DIR/n DIR/computer; sleep 2; echo MemoryError; echo not ok 2 - adds; cp DIR/high DIR/n; mv -f DIR/n DIR/computer; exit 1";
    let script = format!("if [ -f DIR/once ]; then {then}; fi; touch DIR/once; {low}");
    let place = Place::new(
        "",
        &format!(
            "  unit:\n    rerun_failed: 0\n    run: [git, \"-c\", \"alias.p=!{script}\", p]\n"
        ),
    );
    std::fs::write(place.file("low"), "16000 300 8").unwrap();
    std::fs::write(place.file("high"), "16000 12000 8").unwrap();
    place
}

const AGAIN: &str = "cp DIR/low DIR/n; mv -f DIR/n DIR/computer; sleep 2; echo MemoryError; echo not ok 2 - adds; cp DIR/high DIR/n; mv -f DIR/n DIR/computer; exit 1";

/// Not checked is never green: not for a run, not in words, and not for the next run.
#[test]
fn a_check_without_a_result_never_looks_green() {
    let place = on_a_short_computer(AGAIN);
    for args in [&["run", "--agent"][..], &["run"], &["run", "--json"]] {
        let out = place.preci(args).output().unwrap();
        let text = all(&out);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {text}");
        assert!(!text.contains('✓'), "{args:?}: {text}");
        assert!(
            text.contains("NOT CHECKED") || text.contains("\"shortage\""),
            "{args:?}: {text}"
        );
    }
    let out = place.git_cmd(&["push", "origin", "main"]).output().unwrap();
    assert!(all(&out).contains("NOT CHECKED"), "{}", all(&out));
}

/// The pass is a normal one. But the first try had failed, and who reads the result has to hear it.
#[test]
fn a_pass_on_the_second_try_is_told_to_people() {
    let place = on_a_short_computer("exit 0");
    let out = place.preci(&["run"]).output().unwrap();
    let text = all(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("runs once more"), "{text}");
}

#[test]
fn a_pass_on_the_second_try_is_told_to_agents() {
    let place = on_a_short_computer("exit 0");
    let out = place.preci(&["run", "--agent"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    assert!(text.contains("ran again"), "{text}");
}
