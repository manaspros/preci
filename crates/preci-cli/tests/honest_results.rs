//! A run must say what it found out and nothing more. Each test is a case where a run once read
//! green without having checked anything, lost its verdict, or blamed the wrong thing.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::{Value, json};

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

struct Env {
    fx: FixtureRepo,
    /// preci's own settings, and files the checks use that are not part of the repo.
    outside: tempfile::TempDir,
}

fn git(dir: &Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn slashed(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

impl Env {
    /// An empty repo on `main` with this `.preci.yml`; nothing is committed yet.
    fn new(checks: &str) -> Env {
        let env = Env {
            fx: fixture("empty"),
            outside: tempfile::tempdir().unwrap(),
        };
        env.fx.write(
            ".preci.yml",
            &format!("version: 1\nmode: block\nguard: warn\nchecks:\n{checks}"),
        );
        env
    }

    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    fn outside(&self, name: &str) -> PathBuf {
        self.outside.path().join(name)
    }

    fn script(&self, body: &str) {
        self.fx.write("bin/ci", &format!("#!/bin/sh\n{body}\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                self.dir().join("bin/ci"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
    }

    fn commit(&self, message: &str) {
        git(self.dir(), &["add", "-A"]);
        git(self.dir(), &["commit", "-q", "-m", message]);
    }

    /// Make the current commit `origin/main`, as a push would.
    fn pushed(&self) {
        git(
            self.dir(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = preci_testkit::preci_command();
        cmd.args(args)
            .current_dir(self.dir())
            .env("PRECI_CONFIG_DIR", self.outside.path())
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

    fn agent_run(&self) -> (i32, String) {
        let out = self.preci(&["run", "--agent"]);
        (out.status.code().unwrap_or(-1), stdout(&out))
    }

    fn human(&self, args: &[&str]) -> String {
        stdout(
            &self
                .command(args)
                .env("PRECI_HUMAN", "1")
                .output()
                .expect("run preci"),
        )
    }

    fn json_run(&self) -> Value {
        let out = self.preci(&["run", "--json"]);
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
    }

    fn with_stdin(&self, args: &[&str], stdin: &str) -> (i32, String, String) {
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
            stdout(&out),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn git_push_hook(&self) -> (i32, String) {
        let (code, _, err) = self.with_stdin(&["hook", "git", "pre-push", "origin", "url"], "");
        (code, err)
    }

    fn claude_hook(&self, event: &str) -> (i32, String) {
        let payload = json!({
            "tool_name": "Bash",
            "tool_input": {"command": "git push origin main"},
            "cwd": self.dir(),
        });
        let (code, _, err) = self.with_stdin(&["hook", "claude", event], &payload.to_string());
        (code, err)
    }

    fn mcp_status(&self) -> String {
        let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"test","version":"0"}}});
        let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"preci_status","arguments":{}}});
        let (_, out, _) = self.with_stdin(&["mcp"], &format!("{init}\n{call}\n"));
        out
    }

    /// Start a run whose check is blocked on [`gated`], do `change` while it is blocked, then
    /// let it finish. Returns what `preci wait` says.
    fn run_while(&self, change: impl FnOnce()) -> (i32, String) {
        let out = self.preci(&["run", "--detach", "--agent"]);
        let id = stdout(&out).trim().to_string();
        let started = self.outside("started");
        let give_up = Instant::now() + Duration::from_secs(120);
        while !started.exists() {
            assert!(Instant::now() < give_up, "the check never started");
            std::thread::sleep(Duration::from_millis(20));
        }
        change();
        std::fs::write(self.outside("gate"), "").unwrap();
        let out = self.preci(&["wait", &id, "--agent", "--timeout", "2m"]);
        (out.status.code().unwrap_or(-1), stdout(&out))
    }

    /// Shell lines that say "started" and then wait for the test to open the gate.
    fn gated(&self) -> String {
        format!(
            "touch '{}'\nn=0\nwhile [ ! -e '{}' ] && [ $n -lt 1200 ]; do sleep 0.1; n=$((n+1)); done",
            slashed(&self.outside("started")),
            slashed(&self.outside("gate"))
        )
    }
}

const CI: &str = "  ci:\n    run: [bin/ci]\n";
const CI_WITH_PATHS: &str = "  ci:\n    run: [bin/ci]\n    paths: [\"src/**\", \"bin/**\"]\n";

// C1: nothing ran, but the run read green.

#[test]
fn a_first_commit_on_main_is_checked_even_with_paths() {
    let env = Env::new(CI_WITH_PATHS);
    env.script("echo 'error: boom'\nexit 1");
    env.commit("red");
    let (code, text) = env.agent_run();
    assert_eq!(code, 1, "{text}");
    assert_eq!(env.git_push_hook().0, 1);
    assert_eq!(env.claude_hook("pre-tool-use").0, 2);

    // A branch made from that commit has the same problem: its base is the commit itself.
    git(env.dir(), &["checkout", "-q", "-b", "feature"]);
    let (code, text) = env.agent_run();
    assert_eq!(code, 1, "{text}");
}

#[test]
fn a_run_with_nothing_to_do_never_says_passed() {
    let env = Env::new(CI_WITH_PATHS);
    env.script("exit 0");
    env.commit("green");
    env.pushed();
    env.fx.write("README.md", "words\n");
    env.commit("docs");

    let (code, agent) = env.agent_run();
    assert_eq!(code, 0, "{agent}");
    let human = env.human(&["run"]);
    let status = stdout(&env.preci(&["status"]));
    let status_json = stdout(&env.preci(&["status", "--json"]));
    let id = env.json_run()["id"].as_str().unwrap().to_string();
    let explain = stdout(&env.preci(&["explain", &id]));
    let explain_check = stdout(&env.preci(&["explain", "ci"]));
    let mcp = env.mcp_status();
    for (what, text) in [
        ("agent", &agent),
        ("human", &human),
        ("status", &status),
        ("explain", &explain),
        ("mcp", &mcp),
    ] {
        assert!(
            text.to_lowercase().contains("nothing needed to run"),
            "{what}: {text}"
        );
    }
    for text in [
        &agent,
        &human,
        &status,
        &status_json,
        &explain,
        &explain_check,
        &mcp,
    ] {
        assert!(!text.contains("passed"), "{text}");
        assert!(!text.contains('✓'), "{text}");
    }
    // It still does not hold the push.
    assert_eq!(env.git_push_hook(), (0, String::new()));
}

#[test]
fn skipped_checks_are_counted_apart_from_passed_ones() {
    let env = Env::new(&format!(
        "{CI_WITH_PATHS}  all:\n    run: [{}]\n",
        serde_json::to_string(&slashed(&fake_tool_path())).unwrap()
    ));
    env.script("exit 0");
    env.commit("green");
    env.pushed();
    env.fx.write("README.md", "words\n");
    env.commit("docs");
    let (code, text) = env.agent_run();
    assert_eq!(code, 0, "{text}");
    assert!(
        text.starts_with("preci ✓ 1 check passed, 1 skipped (run"),
        "{text}"
    );
}

// I2: the files changed while the checks ran.

#[test]
fn a_pass_is_not_stored_for_files_that_were_never_tested() {
    let env = Env::new(CI);
    env.fx.write("state", "bad\n");
    env.script(&format!(
        "{}\ngrep -q good state || {{ echo 'error: bad state'; exit 1; }}",
        env.gated()
    ));
    env.commit("red");

    let (code, text) = env.run_while(|| env.fx.write("state", "good\n"));
    assert_eq!(code, 1, "{text}");
    assert!(text.starts_with("preci ✗"), "{text}");
    assert!(text.contains("changed") && text.contains("state"), "{text}");
    assert!(
        text.trim_end()
            .lines()
            .last()
            .unwrap()
            .contains("preci run"),
        "{text}"
    );
    let status = stdout(&env.preci(&["status"]));
    assert!(status.contains("changed"), "{status}");
    let explain = stdout(&env.preci(&["explain", "ci"]));
    assert!(explain.contains("changed"), "{explain}");
    // It is no evidence for the Stop hook either.
    let (stop, err) = env.claude_hook("stop");
    assert_eq!(stop, 2, "{err}");

    git(env.dir(), &["checkout", "state"]);
    let (code, text) = env.agent_run();
    assert_eq!(code, 1, "the broken files must be checked: {text}");
    assert!(text.contains("bad state"), "{text}");
}

#[test]
fn a_commit_made_during_the_run_is_reported() {
    let env = Env::new(CI);
    env.script(&env.gated());
    env.commit("green");
    let (code, text) = env.run_while(|| {
        env.fx.write("new.txt", "x\n");
        env.commit("another");
    });
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("HEAD moved"), "{text}");
    let (code, text) = env.agent_run();
    assert_eq!(code, 0, "{text}");
}

#[test]
fn a_report_file_the_check_writes_does_not_make_the_run_red() {
    let env = Env::new(CI);
    let counter = slashed(&env.outside("counter"));
    env.script(&format!(
        "echo x >> '{counter}'\ncp '{counter}' coverage.xml"
    ));
    env.commit("green");
    for run in 1..=3 {
        let (code, text) = env.agent_run();
        assert_eq!(code, 0, "run {run}: {text}");
        assert!(text.starts_with("preci ✓ 1 check passed"), "{run}: {text}");
        let count = std::fs::read_to_string(env.outside("counter")).unwrap();
        assert_eq!(count.lines().count(), run, "no pass may be cached");
    }
    let report = env.json_run();
    assert_eq!(
        report["changed_during_run"]["untracked"],
        json!(["coverage.xml"]),
        "{report}"
    );
    let human = env.human(&["digest"]);
    assert!(human.contains("coverage.xml"), "{human}");
}

#[test]
fn a_check_that_reformats_a_tracked_file_is_green_once_nothing_changes() {
    let env = Env::new(CI);
    env.fx.write("code.txt", "messy\n");
    env.script("echo tidy > code.txt");
    env.commit("messy");
    let (code, text) = env.agent_run();
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("code.txt"), "{text}");
    // The second run writes the same bytes again.
    let (code, text) = env.agent_run();
    assert_eq!(code, 0, "{text}");
}

/// A check that writes a tracked report with new bytes each time, and edits `other.txt` too while
/// the file `edit` exists outside the repo.
fn stamped_report() -> Env {
    let env = Env::new(CI);
    let counter = slashed(&env.outside("counter"));
    env.script(&format!(
        "echo x >> '{counter}'\ncp '{counter}' coverage.xml\nif [ -e '{}' ]; then echo edit >> other.txt; fi",
        slashed(&env.outside("edit"))
    ));
    env.fx.write("coverage.xml", "old\n");
    env.fx.write("other.txt", "words\n");
    env.commit("green");
    env
}

#[test]
fn a_tracked_report_the_check_rewrites_is_refused_once() {
    let env = stamped_report();
    let (code, err) = env.git_push_hook();
    assert_eq!(code, 1, "{err}");
    for want in ["coverage.xml", "Run the checks again", "git rm --cached"] {
        assert!(err.contains(want), "no {want}: {err}");
    }
    for push in 2..=3 {
        let (code, err) = env.git_push_hook();
        assert_eq!(code, 0, "push {push}: {err}");
        let count = std::fs::read_to_string(env.outside("counter")).unwrap();
        assert_eq!(count.lines().count(), push, "no pass may be cached");
    }
    let human = env.human(&["run"]);
    assert!(human.contains("✓ 1 check passed"), "{human}");
    assert_eq!(human.matches("coverage.xml").count(), 1, "{human}");
    assert!(human.contains("git rm --cached"), "{human}");
}

#[test]
fn another_tracked_file_edited_in_the_next_run_is_refused_again() {
    let env = stamped_report();
    assert_eq!(env.agent_run().0, 1);
    std::fs::write(env.outside("edit"), "").unwrap();
    let (code, text) = env.agent_run();
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("other.txt"), "{text}");
    std::fs::remove_file(env.outside("edit")).unwrap();
    let (code, text) = env.agent_run();
    assert_eq!(code, 0, "{text}");
}

#[test]
fn a_run_of_other_checks_says_nothing_about_who_writes_a_file() {
    let env = Env::new("  a:\n    run: [git, --version]\n  ci:\n    run: [bin/ci]\n");
    let counter = slashed(&env.outside("counter"));
    env.script(&format!("echo x >> '{counter}'\ncp '{counter}' report"));
    env.fx.write("report", "old\n");
    env.commit("green");
    assert_eq!(env.agent_run().0, 1);
    // `a` alone does not write the file, so it is no evidence against the earlier run.
    let only = env.preci(&["run", "--agent", "--only", "a"]);
    assert_eq!(only.status.code(), Some(0), "{only:?}");
    let (code, text) = env.agent_run();
    assert_eq!(code, 0, "{text}");
}

#[test]
fn an_edit_during_a_background_run_is_information_and_does_not_wake_the_agent() {
    let env = Env::new(CI);
    env.fx.write(
        ".preci.yml",
        &format!("version: 1\nmode: async\nchecks:\n{CI}"),
    );
    env.script("echo more >> notes.txt");
    env.fx.write("notes.txt", "a\n");
    env.commit("green");
    let payload = json!({
        "tool_name": "Bash",
        "tool_input": {"command": "git push origin main"},
        "cwd": env.dir(),
    })
    .to_string();
    let (code, _, err) = env.with_stdin(&["hook", "claude", "pre-tool-use"], &payload);
    assert_eq!(code, 0, "{err}");
    let (code, out, err) = env.with_stdin(&["hook", "claude", "rewake"], &payload);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    let v: Value = serde_json::from_str(out.trim()).expect(&out);
    let told = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(told.contains("notes.txt"), "{told}");
    // The Stop hook still wants a run that saw the final files.
    let (_, out, _) = env.with_stdin(&["hook", "claude", "stop"], &payload);
    assert!(out.contains("have not passed the checks yet"), "{out}");
}

#[test]
fn a_submodule_that_moves_during_the_run_is_reported() {
    let env = Env::new(CI);
    let library = env.outside("library");
    std::fs::create_dir(&library).unwrap();
    git(&library, &["init", "-q", "-b", "main"]);
    git(&library, &["commit", "-q", "--allow-empty", "-m", "one"]);
    git(&library, &["commit", "-q", "--allow-empty", "-m", "two"]);
    git(
        env.dir(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &slashed(&library),
            "lib",
        ],
    );
    env.script(&format!(
        "if [ -e '{}' ]; then git -C lib checkout -q HEAD~1; fi",
        slashed(&env.outside("move"))
    ));
    env.commit("green");
    assert_eq!(env.agent_run().0, 0);
    std::fs::write(env.outside("move"), "").unwrap();
    git(env.dir(), &["commit", "-q", "--allow-empty", "-m", "next"]);
    std::fs::remove_dir_all(env.fx.repo.common_dir.join("preci")).unwrap();
    let (code, text) = env.agent_run();
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("lib changed"), "{text}");
}

const FAILING_JUNIT: &str = r#"<testsuites><testsuite name="s" tests="1" failures="1"><testcase classname="billing" name="rounds cents"><failure message="expected 1 to be 2">trace</failure></testcase></testsuite></testsuites>"#;
const PASSING_JUNIT: &str = r#"<testsuites><testsuite name="s" tests="1"><testcase classname="billing" name="rounds cents"/></testsuite></testsuites>"#;

#[test]
fn a_fix_made_between_two_attempts_is_not_a_flaky_test() {
    let env = Env::new(
        "  ci:\n    kind: test\n    run: [bin/ci]\n    rerun_failed: 1\n    report: { format: junit, path: .preci/out/j.xml }\n",
    );
    env.fx.write("state", "bad\n");
    std::fs::write(env.outside("bad.xml"), FAILING_JUNIT).unwrap();
    std::fs::write(env.outside("good.xml"), PASSING_JUNIT).unwrap();
    // The failing attempt "fixes" the file, as an agent working alongside the run would.
    env.script(&format!(
        "if grep -q good state; then cp '{}' .preci/out/j.xml; exit 0; fi\ncp '{}' .preci/out/j.xml\necho good > state\nexit 1",
        slashed(&env.outside("good.xml")),
        slashed(&env.outside("bad.xml"))
    ));
    env.commit("red");
    let report = env.json_run();
    assert_eq!(report["checks"][0]["status"], "failed", "{report}");
    assert_ne!(
        report["checks"][0]["failures"][0]["novelty"], "flaky",
        "{report}"
    );
    let db = env.fx.repo.common_dir.join("preci").join("index.db");
    let rows: i64 = rusqlite::Connection::open(db)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0, "no outcome belongs to either version of the files");
}

// I3: a verdict is lost to bookkeeping.

/// A check that puts a folder where `file` of the current run has to be written.
fn sabotage(file: &str, exit: i32) -> String {
    format!(
        "for d in .git/preci/runs/*/; do mkdir -p \"${{d}}{file}/x\"; done\necho 'error: boom'\nexit {exit}"
    )
}

#[test]
fn a_failing_run_blocks_even_when_its_files_cannot_be_written() {
    for file in ["done", "report.json", "meta.json"] {
        let env = Env::new(CI);
        env.script(&sabotage(file, 1));
        env.commit("red");
        let (code, err) = env.git_push_hook();
        assert_eq!(code, 1, "{file}: {err}");
        assert!(err.contains("preci ✗ 1 of 1 check failed"), "{file}: {err}");
        assert!(err.contains("could not write"), "{file}: {err}");
        let (code, err) = env.claude_hook("pre-tool-use");
        assert_eq!(code, 2, "{file}: {err}");
    }
}

#[test]
fn a_passing_run_passes_even_when_its_files_cannot_be_written() {
    let env = Env::new(CI);
    env.script(&sabotage("done", 0));
    env.commit("green");
    let out = env.preci(&["run", "--agent"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(
        stdout(&out).starts_with("preci ✓ 1 check passed"),
        "{out:?}"
    );
}

// I4: a wrong `cwd`.

#[test]
fn a_misspelt_cwd_is_reported_and_not_created() {
    let env = Env::new("  ci:\n    run: [git, --version]\n    cwd: pakages/web\n");
    env.commit("typo");
    let (code, text) = env.agent_run();
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("could not start"), "{text}");
    assert!(text.contains("`pakages/web`"), "{text}");
    assert!(text.trim_end().ends_with("preci run --only ci"), "{text}");
    assert!(!env.dir().join("pakages").exists());
}

#[test]
fn a_cwd_that_an_earlier_check_creates_works() {
    let env = Env::new(
        "  build:\n    run: [bin/ci]\n  use:\n    run: [git, --version]\n    cwd: dist\n    depends_on: [build]\n",
    );
    env.script("mkdir dist");
    env.commit("build");
    let (code, text) = env.agent_run();
    assert_eq!(code, 0, "{text}");
    assert!(env.dir().join("dist/.preci/out").is_dir());
}

// I5: NEW without having asked the base.

#[test]
fn a_failure_is_not_new_when_nobody_asked_the_base() {
    let env = Env::new(CI);
    env.script("echo 'error: boom'\nexit 1");
    env.commit("red");
    env.pushed();
    git(env.dir(), &["checkout", "-q", "-b", "feat"]);
    env.fx.write("n", "n\n");
    env.commit("n");
    let (code, text) = env.agent_run();
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("ci    ✗ error: boom"), "{text}");
    assert!(
        !text.contains("NEW") && !text.contains("BASE-FAILING"),
        "{text}"
    );
    let explain = stdout(&env.preci(&["explain", "ci"]));
    assert!(
        explain.contains("does not know whether the base branch fails too"),
        "{explain}"
    );
    assert!(!explain.contains("UNKNOWN"), "{explain}");
}

#[test]
fn a_failure_is_new_when_the_check_passed_on_the_base() {
    let env = Env::new(CI);
    env.script("exit 0");
    env.commit("green");
    env.pushed();
    assert_eq!(env.agent_run().0, 0);
    git(env.dir(), &["checkout", "-q", "-b", "feat"]);
    env.script("echo 'error: boom'\nexit 1");
    env.commit("break");
    let (code, text) = env.agent_run();
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("NEW  error: boom"), "{text}");
}

// I6: a missing program after real failures.

#[test]
fn a_missing_program_does_not_hide_real_failures() {
    let env = Env::new(CI);
    env.script(
        "echo 'FAIL src/a.test.ts: expected 401, received 200'\necho 'all done'\npreci-no-such-upload",
    );
    env.commit("red");
    let (code, text) = env.agent_run();
    assert_eq!(code, 1, "{text}");
    assert!(text.starts_with("preci ✗ 1 of 1 check failed"), "{text}");
    assert!(text.contains("expected 401, received 200"), "{text}");
    assert!(
        text.contains("`preci-no-such-upload` is not installed"),
        "{text}"
    );
    assert!(text.lines().last().unwrap().contains("preci log"), "{text}");
    let human = env.human(&["digest"]);
    assert!(human.contains("expected 401, received 200"), "{human}");
    assert!(
        human.contains("`preci-no-such-upload` is not installed"),
        "{human}"
    );
    let explain = stdout(&env.preci(&["explain", "ci"]));
    assert!(!explain.contains("nothing about your code"), "{explain}");
    assert!(explain.contains("expected 401"), "{explain}");
}
