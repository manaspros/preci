//! End-to-end tests for `preci run` and `preci wait`, driven through the real binary.

use std::path::Path;
use std::process::Command;

use assert_cmd::Command as Cmd;
use preci_digest::estimate_tokens;
use preci_testkit::{FixtureRepo, fake_tool_path, fixture, write_program};
use serde_json::Value;

/// Environment variables that switch preci into agent output, removed so tests control the mode.
const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

fn clean(cmd: &mut Cmd) -> &mut Cmd {
    for v in AGENT_ENV {
        cmd.env_remove(v);
    }
    cmd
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
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn quoted(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap()
}

fn yml(checks: &str) -> String {
    format!("version: 1\nchecks:\n{checks}")
}

/// An `empty` fixture whose `.preci.yml` is committed on `main` and runs the fake tool.
fn repo_with(checks: &str) -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(".preci.yml", &yml(checks));
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    fx
}

fn fake_check(args: &str) -> String {
    format!(
        "  fake:\n    run: [{}, {args}]\n",
        quoted(&fake_tool_path())
    )
}

fn preci_in(dir: &Path) -> Cmd {
    let mut cmd = Cmd::from_std(preci_testkit::preci_command());
    cmd.current_dir(dir);
    clean(&mut cmd);
    cmd
}

fn preci(fx: &FixtureRepo) -> Cmd {
    preci_in(fx.dir.path())
}

fn stdout_of(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

fn report_json(fx: &FixtureRepo, extra: &[&str]) -> Value {
    let mut args = vec!["run", "--json"];
    args.extend_from_slice(extra);
    let out = preci(fx).args(args).output().expect("run preci");
    preci_testkit::json_of(&out)
}

#[test]
fn fake_pass_single_line() {
    let fx = repo_with(&fake_check("\"--exit\", \"0\""));
    let out = preci(&fx).args(["run"]).assert().code(0);
    let text = stdout_of(&out);
    let line = text.trim_end();
    let re_ok = line.starts_with("preci ✓ 1 check passed (run r_")
        && line.ends_with("s)")
        && !line.contains('\n')
        && !line.contains("1 checks");
    assert!(re_ok, "unexpected output: {text:?}");
}

/// The editor shows such a run as one of some checks.
#[test]
fn a_run_of_some_checks_says_so_in_its_report() {
    let two = fake_check("\"--exit\", \"0\"")
        + &fake_check("\"--exit\", \"0\"").replace("fake:", "other:");
    let fx = repo_with(&two);
    assert_eq!(report_json(&fx, &["--only=fake"])["partial"], true);
    assert_eq!(
        report_json(&fx, &["--only=fake,other"])["partial"],
        Value::Null
    );
    assert_eq!(report_json(&fx, &[])["partial"], Value::Null);
}

#[test]
fn second_run_cached() {
    let fx = repo_with(&fake_check("\"--exit\", \"0\""));
    let first = report_json(&fx, &[]);
    assert_eq!(first["checks"][0]["status"], "passed", "{first}");
    let second = report_json(&fx, &[]);
    assert_eq!(second["checks"][0]["status"], "cached", "{second}");
}

#[test]
fn detach_then_wait() {
    let fx = repo_with(&fake_check("\"--exit\", \"1\""));
    let foreground = preci(&fx).args(["run", "--agent"]).output().unwrap();
    let want = foreground.status.code().unwrap();
    assert_eq!(want, 1);

    let out = preci(&fx).args(["run", "--detach"]).assert().code(0);
    let id = stdout_of(&out).trim().to_string();
    assert!(
        id.starts_with("r_") && id.len() == 10,
        "expected a run id, got {id:?}"
    );

    let waited = preci(&fx)
        .args(["wait", &id, "--timeout", "2m", "--agent"])
        .output()
        .unwrap();
    assert_eq!(waited.status.code(), Some(want));
    let text = String::from_utf8_lossy(&waited.stdout);
    assert!(text.contains("preci ✗"), "digest expected, got {text:?}");
    assert!(text.contains(&id), "digest should name the run: {text:?}");
}

#[test]
fn wait_without_id_uses_latest_run() {
    let fx = repo_with(&fake_check("\"--exit\", \"0\""));
    preci(&fx).args(["run"]).assert().code(0);
    let out = preci(&fx).args(["wait", "--agent"]).assert().code(0);
    assert!(stdout_of(&out).starts_with("preci ✓"));
}

#[test]
fn not_a_repo() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = preci_in(dir.path());
    let out = cmd.args(["run"]).assert().code(0);
    let text = stdout_of(&out);
    assert!(text.contains("not a git repository"), "{text:?}");
    assert!(text.contains("preci init"), "{text:?}");
}

#[test]
fn no_checks() {
    let fx = fixture("empty");
    let out = preci(&fx).args(["run"]).assert().code(0);
    let text = stdout_of(&out);
    assert!(text.contains("preci init"), "{text:?}");
}

#[test]
fn modified_compliance() {
    let fx = repo_with(&fake_check("\"--exit\", \"0\""));
    let compliant = report_json(&fx, &[]);
    assert_eq!(compliant["compliance"], "compliant", "{compliant}");

    let edited = yml(&fake_check("\"--exit\", \"0\", \"--stdout-lines\", \"1\""));
    fx.write(".preci.yml", &edited);
    let report = report_json(&fx, &[]);
    assert_eq!(report["compliance"], "modified", "{report}");

    // Editing `.preci.yml` is itself a guard flag, so in `block` mode the exit code is 2.
    let out = preci(&fx)
        .env("PRECI_HUMAN", "1")
        .args(["run"])
        .assert()
        .code(2);
    let text = stdout_of(&out);
    assert!(
        text.contains("checks modified locally — results won't count for merging"),
        "{text}"
    );
}

#[test]
fn shallow_clone_no_base() {
    let fx = repo_with(&fake_check("\"--exit\", \"0\""));
    git(fx.dir.path(), &["checkout", "-q", "-b", "feature"]);
    fx.write("src.txt", "change\n");
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "feature work"]);

    let parent = tempfile::tempdir().unwrap();
    let dest = parent.path().join("clone");
    let url = format!(
        "file:///{}",
        fx.dir
            .path()
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let out = preci_testkit::sandboxed("git")
        .args(["clone", "-q", "--depth", "1", "--branch", "feature", &url])
        .arg(&dest)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "clone failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Like a CI checkout: no remote HEAD to tell which branch is the default.
    // Newer git may store origin/HEAD as a plain ref or not at all, so delete it without
    // dereferencing and only when present, then check it is really gone.
    let has_head = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(&dest)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/remotes/origin/HEAD",
        ])
        .output()
        .unwrap()
        .status
        .success();
    if has_head {
        git(
            &dest,
            &["update-ref", "--no-deref", "-d", "refs/remotes/origin/HEAD"],
        );
    }
    let gone = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(&dest)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/remotes/origin/HEAD",
        ])
        .output()
        .unwrap();
    assert!(!gone.status.success(), "origin/HEAD should be gone");
    let mut json = preci_in(&dest);
    let o = json.args(["run", "--json"]).output().unwrap();
    let report: Value = preci_testkit::json_of(&o);
    assert!(report["base"].is_null(), "{report}");

    let mut human = preci_in(&dest);
    let out = human.env("PRECI_HUMAN", "1").args(["run"]).assert().code(0);
    let text = stdout_of(&out);
    assert!(
        text.contains("no base branch found; new/base-failing labels unavailable"),
        "{text}"
    );
}

const FAILING_JUNIT: &str = r#"<?xml version="1.0"?>
<testsuites><testsuite name="s" tests="2" failures="1">
<testcase classname="billing" name="rounds cents"><failure message="expected 1 to be 1.01">trace</failure></testcase>
<testcase classname="billing" name="adds"/>
</testsuite></testsuites>
"#;

fn worktree_count(dir: &Path) -> usize {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count()
}

#[test]
fn base_probe_fake_tool_marks_base_failing() {
    let junit_dir = tempfile::tempdir().unwrap();
    let junit = junit_dir.path().join("junit.xml");
    std::fs::write(&junit, FAILING_JUNIT).unwrap();
    let checks = format!(
        "  tests:\n    kind: test\n    run: [{tool}, \"--like-jest\", \"--write-file\", \".preci/out/j.xml\", \"--from\", {from}, \"--exit\", \"1\"]\n    report: {{ format: junit, path: .preci/out/j.xml }}\n",
        tool = quoted(&fake_tool_path()),
        from = quoted(&junit)
    );
    let fx = repo_with(&checks);
    git(fx.dir.path(), &["checkout", "-q", "-b", "feature"]);
    fx.write("src.txt", "change\n");
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "feature work"]);

    let out = preci(&fx).args(["run", "--agent"]).assert().code(1);
    let text = stdout_of(&out);
    assert!(text.contains("BASE-FAILING"), "{text}");
    assert!(text.contains("rounds cents"), "{text}");
    assert_eq!(
        worktree_count(fx.dir.path()),
        1,
        "the temporary base worktree must be removed"
    );
    // `<trees>/<repo>/`, in the config folder that `preci_command` gives to this test.
    let cmd = preci_testkit::preci_command();
    let (_, config) = cmd
        .get_envs()
        .find(|(name, _)| *name == "PRECI_CONFIG_DIR")
        .unwrap();
    let trees = Path::new(config.unwrap()).join("preci/trees");
    let repo = std::fs::read_dir(&trees).unwrap().next().unwrap().unwrap();
    let left = std::fs::read_dir(repo.path()).unwrap();
    let left: Vec<_> = left
        .map(|e| e.unwrap())
        .filter(|e| e.path().is_dir())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// A tool that only prints, and no report. Its tests have names, so they are compared with the base
/// too. Once they have failed in three runs, the same failures in the same code take one start and no
/// more.
#[test]
fn tests_named_only_in_the_log_are_labelled_and_not_run_again_and_again() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("cargo.txt");
    std::fs::write(
        &log,
        "running 1 test\ntest tests::rounds ... FAILED\n\nfailures:\n\n---- tests::rounds stdout ----\n\nthread 'tests::rounds' panicked at src/lib.rs:9:5:\nassertion `left == right` failed\n  left: 253\n right: 750\n\n\nfailures:\n    tests::rounds\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
    )
    .unwrap();
    let starts = dir.path().join("starts");
    let checks = format!(
        "  tests:\n    kind: test\n    run: [{tool}, \"--stdout-file\", {log}, \"--append-to\", {starts}, \"--exit\", \"1\"]\n",
        tool = quoted(&fake_tool_path()),
        log = quoted(&log),
        starts = quoted(&starts)
    );
    let fx = repo_with(&checks);
    git(fx.dir.path(), &["checkout", "-q", "-b", "feature"]);
    fx.write("src.txt", "change\n");
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "feature work"]);
    let count = || std::fs::read_to_string(&starts).unwrap().lines().count();

    let out = preci(&fx).args(["run", "--agent"]).assert().code(1);
    let text = stdout_of(&out);
    assert!(text.contains("BASE-FAILING"), "{text}");
    assert!(text.contains("tests::rounds"), "{text}");
    assert_eq!(count(), 3, "the run, a second try and the base");

    let out = preci(&fx).args(["run", "--agent"]).assert().code(1);
    let text = stdout_of(&out);
    assert!(text.contains("BASE-FAILING"), "{text}");
    assert_eq!(count(), 5, "the run and a second try, the base is known");

    preci(&fx).args(["run", "--agent"]).assert().code(1);
    assert_eq!(count(), 6, "it has failed in three runs");

    // Each run adds one failure, not one for each try, so the second run above still tried again.
    // From the third on the count is reached, and it stays at one start.
    preci(&fx).args(["run", "--agent"]).assert().code(1);
    assert_eq!(count(), 7, "and so it stays");
}

fn write_ci(fx: &FixtureRepo, script: &str) {
    write_program(
        fx.dir.path().join("bin/ci"),
        format!("#!/bin/sh\n{script}\n"),
    );
}

/// A repo whose check passes on the first commit of `main`. The change that breaks it is made
/// but not committed.
fn broken_on_main() -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(".preci.yml", &yml("  ci:\n    run: [bin/ci]\n"));
    write_ci(&fx, "exit 0");
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    write_ci(&fx, "echo 'error: boom'\nexit 1");
    fx
}

fn agent_text(fx: &FixtureRepo) -> String {
    let out = preci(fx).args(["run", "--agent"]).assert().code(1);
    stdout_of(&out)
}

#[test]
fn a_commit_on_main_without_a_remote_has_no_base() {
    let fx = broken_on_main();
    git(fx.dir.path(), &["commit", "-q", "-am", "break"]);
    for detach in [false, true] {
        if detach {
            git(fx.dir.path(), &["checkout", "-q", "--detach"]);
        }
        let text = agent_text(&fx);
        assert!(text.contains("boom"), "{text}");
        assert!(!text.contains("BASE-FAILING"), "{text}");
        assert!(!text.contains("base main"), "{text}");
        let report = report_json(&fx, &[]);
        assert!(report["base"].is_null(), "{report}");
    }
}

#[test]
fn a_commit_on_main_is_compared_with_the_remote_branch() {
    let fx = broken_on_main();
    // The check is known to pass on the base: it ran there before the change was made.
    write_ci(&fx, "exit 0");
    preci(&fx).args(["run"]).assert().code(0);
    write_ci(&fx, "echo 'error: boom'\nexit 1");
    // What `git push origin main` leaves: a remote branch and no origin/HEAD.
    git(
        fx.dir.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    git(fx.dir.path(), &["commit", "-q", "-am", "break"]);
    let text = agent_text(&fx);
    assert!(text.contains("NEW") && text.contains("boom"), "{text}");
    assert!(!text.contains("BASE-FAILING"), "{text}");
    assert!(text.contains("base origin/main@"), "{text}");
}

/// Without a remote the last commit is still what an uncommitted change is measured against.
#[test]
fn the_guard_still_sees_an_uncommitted_change_on_main() {
    let fx = broken_on_main();
    fx.write(".preci.yml", &yml("  ci:\n    run: [bin/ci, x]\n"));
    let report = report_json(&fx, &[]);
    assert_eq!(report["compliance"], "modified", "{report}");
    assert_eq!(report["guard"].as_array().unwrap().len(), 1, "{report}");
}

#[test]
fn base_probe_marks_base_failing() {
    let fx = fixture("node-vitest");
    if !fx.npm_install() {
        eprintln!("skipping: node/npm is not installed");
        return;
    }
    git(fx.dir.path(), &["checkout", "-q", "-b", "feature"]);
    let out = preci(&fx).args(["run", "--agent"]).assert().code(1);
    let text = stdout_of(&out);
    assert!(text.contains("BASE-FAILING"), "{text}");
    assert!(text.contains("billing › rounds cents"), "{text}");
    assert_eq!(
        worktree_count(fx.dir.path()),
        1,
        "the temporary base worktree must be removed"
    );
}

#[test]
fn node_break_blocks() {
    let fx = fixture("node-vitest");
    if !fx.npm_install() {
        eprintln!("skipping: node/npm is not installed");
        return;
    }
    fx.apply_break(false);
    let out = preci(&fx).args(["run", "--agent"]).assert().code(1);
    let text = stdout_of(&out);
    assert!(text.contains("NEW  auth › rejects expired token"), "{text}");
    assert!(text.contains("guard:"), "{text}");
    assert!(estimate_tokens(&text) <= 400, "{text}");
}

#[test]
fn detached_run_with_no_checks_waits_like_foreground() {
    let fx = fixture("empty");
    let foreground = preci(&fx).args(["run", "--agent"]).output().unwrap();
    assert_eq!(foreground.status.code(), Some(0));

    let out = preci(&fx).args(["run", "--detach"]).assert().code(0);
    let id = stdout_of(&out).trim().to_string();
    let waited = preci(&fx)
        .args(["wait", &id, "--timeout", "2m", "--agent"])
        .output()
        .unwrap();
    assert_eq!(waited.status.code(), Some(0));
    let text = String::from_utf8_lossy(&waited.stdout);
    assert!(text.contains("no checks to run"), "{text}");
    assert!(text.contains("preci init"), "{text}");
    assert!(!text.contains("preci: preci"), "{text}");
    assert_eq!(
        String::from_utf8_lossy(&foreground.stdout).trim(),
        text.trim(),
        "same message as a foreground run"
    );
}

#[test]
fn discovered_checks_say_so_once_and_still_fail_with_one() {
    if Command::new("node").arg("--version").output().is_err() {
        eprintln!("skipping: node/npm is not installed");
        return;
    }
    let fx = fixture("empty");
    fx.write(
        "package.json",
        "{\"scripts\": {\"test\": \"node --test x.test.js\"}}",
    );
    fx.write("x.test.js", "throw new Error('this test fails')\n");
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "scripts"]);
    let out = preci(&fx)
        .env("PRECI_HUMAN", "1")
        .args(["run", "--only", "test"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let note = "checks were detected automatically — a failing check blocks the push, a guard finding only warns; run preci init to save them";
    assert_eq!(text.matches(note).count(), 1, "{text}");
    assert_eq!(out.status.code(), Some(1), "{text}");
    // It really ran.
    assert!(text.contains("this test fails"), "{text}");
}

fn junit_with(count: usize) -> String {
    let mut x = String::from("<?xml version=\"1.0\"?><testsuites><testsuite name=\"s\">");
    for i in 0..count {
        x.push_str(&format!("<testcase classname=\"c\" name=\"t{i}\"/>"));
    }
    x.push_str("</testsuite></testsuites>");
    x
}

/// The report of a run with 207 tests, after a saved run of the base commit that had 212.
fn run_after_a_base_run_with_more_tests(
    changed_during_run: preci_core::report::InputChanges,
) -> Value {
    use preci_core::config::CheckKind;
    use preci_core::report::{CheckResult, CheckStatus, Compliance, RunId, RunReport};

    let junit_dir = tempfile::tempdir().unwrap();
    let junit = junit_dir.path().join("junit.xml");
    std::fs::write(&junit, junit_with(207)).unwrap();
    let checks = format!(
        "  tests:\n    kind: test\n    run: [{tool}, \"--write-file\", \".preci/out/j.xml\", \"--from\", {from}]\n    report: {{ format: junit, path: .preci/out/j.xml }}\n",
        tool = quoted(&fake_tool_path()),
        from = quoted(&junit)
    );
    let fx = repo_with(&checks);
    let base = fx.repo.head().unwrap();
    git(fx.dir.path(), &["checkout", "-q", "-b", "feature"]);
    fx.write("src.txt", "change\n");
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "feature work"]);

    let index =
        preci_index::Index::open(&fx.repo.common_dir.join("preci").join("index.db")).unwrap();
    index
        .save_report(&RunReport {
            id: RunId("r_00000001".into()),
            commit: base,
            base: None,
            started_at: "2026-01-01T00:00:00Z".into(),
            duration_ms: 1,
            checks: vec![CheckResult {
                name: "tests".into(),
                status: CheckStatus::Passed,
                duration_ms: 1,
                exit_code: Some(0),
                log_path: "x.log".into(),
                failures: vec![],
                tests_run: Some(212),
                not_started: None,
                eval: None,
                quarantined: vec![],
                on_base: None,
                central: false,
                quarantine_ends: Default::default(),
                ran_on: None,
                fixable: false,
                resources: None,
            }],
            guard: vec![],
            compliance: Compliance::Compliant,
            approved: vec![],
            changed_during_run,
            guard_mode: preci_core::config::GuardMode::Block,
            mode: None,
            config_hash: String::new(),
            on_no_resources: Default::default(),
            off: vec![],
            shared_missing: None,
            checks_change: None,
            partial: false,
            checks_chosen: Default::default(),
            checks_notes: Vec::new(),
            worktree: None,
            tree: fx.repo.tree_of("main").unwrap(),
            open_changes: None,
            tree_after: None,
            clean: false,
            own_notes: Vec::new(),
            tests_not_compared: None,
            base_pushed: false,
            hosted: Vec::new(),
        })
        .unwrap();
    drop(index);
    let _ = CheckKind::Test;

    report_json(&fx, &[])
}

#[test]
fn guard_compares_test_count_with_the_saved_base_run() {
    let report = run_after_a_base_run_with_more_tests(Default::default());
    let flags = report["guard"].to_string();
    assert!(flags.contains("test count 212 → 207 vs base"), "{report}");
}

#[test]
fn a_base_run_during_which_the_code_changed_is_no_evidence() {
    let report = run_after_a_base_run_with_more_tests(preci_core::report::InputChanges {
        tracked: vec!["src.txt".into()],
        ..Default::default()
    });
    assert!(report["guard"].as_array().unwrap().is_empty(), "{report}");
}

#[test]
fn guard_ignores_test_checks_that_did_not_run() {
    use preci_core::report::{CheckResult, CheckStatus, Compliance, RunId, RunReport};

    let dir = tempfile::tempdir().unwrap();
    let junit = dir.path().join("junit.xml");
    std::fs::write(&junit, junit_with(112)).unwrap();
    let checks = format!(
        "  unit:\n    kind: test\n    paths: [\"unit/**\"]\n    run: [{tool}]\n  integration:\n    kind: test\n    run: [{tool}, \"--write-file\", \".preci/out/j.xml\", \"--from\", {from}]\n    report: {{ format: junit, path: .preci/out/j.xml }}\n",
        tool = quoted(&fake_tool_path()),
        from = quoted(&junit)
    );
    let fx = repo_with(&checks);
    let base = fx.repo.head().unwrap();
    git(fx.dir.path(), &["checkout", "-q", "-b", "feature"]);
    fx.write("src.txt", "change\n");
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "feature work"]);

    let mk = |name: &str, n: u32| CheckResult {
        name: name.into(),
        status: CheckStatus::Passed,
        duration_ms: 1,
        exit_code: Some(0),
        log_path: "x.log".into(),
        failures: vec![],
        tests_run: Some(n),
        not_started: None,
        eval: None,
        quarantined: vec![],
        on_base: None,
        central: false,
        quarantine_ends: Default::default(),
        ran_on: None,
        fixable: false,
        resources: None,
    };
    let index =
        preci_index::Index::open(&fx.repo.common_dir.join("preci").join("index.db")).unwrap();
    index
        .save_report(&RunReport {
            id: RunId("r_00000002".into()),
            commit: base,
            base: None,
            started_at: "2026-01-01T00:00:00Z".into(),
            duration_ms: 1,
            checks: vec![mk("unit", 100), mk("integration", 112)],
            guard: vec![],
            compliance: Compliance::Compliant,
            approved: vec![],
            changed_during_run: Default::default(),
            guard_mode: preci_core::config::GuardMode::Block,
            mode: None,
            config_hash: String::new(),
            on_no_resources: Default::default(),
            off: vec![],
            shared_missing: None,
            checks_change: None,
            partial: false,
            checks_chosen: Default::default(),
            checks_notes: Vec::new(),
            worktree: None,
            tree: fx.repo.tree_of("main").unwrap(),
            open_changes: None,
            tree_after: None,
            clean: false,
            own_notes: Vec::new(),
            tests_not_compared: None,
            base_pushed: false,
            hosted: Vec::new(),
        })
        .unwrap();
    drop(index);

    let report = report_json(&fx, &[]);
    assert_eq!(
        report["checks"][0]["status"]["skipped"], "paths_unaffected",
        "{report}"
    );
    assert_eq!(report["checks"][1]["status"], "passed", "{report}");
    assert!(report["guard"].as_array().unwrap().is_empty(), "{report}");
}

/// A file that nobody can write to, in the place of stdout.
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn a_result_that_cannot_be_written_is_no_silent_pass() {
    let fx = repo_with(&format!(
        "  unit:\n    run: [{}, \"--exit\", \"0\"]\n",
        quoted(&fake_tool_path())
    ));
    for args in [&["run", "--json"][..], &["run"], &["run", "--agent"]] {
        #[cfg(windows)]
        let nowhere = std::fs::File::open(fx.dir.path().join(".preci.yml")).unwrap();
        #[cfg(target_os = "linux")]
        let nowhere = std::fs::File::create("/dev/full").unwrap();
        let mut cmd = preci_testkit::preci_command();
        cmd.current_dir(fx.dir.path()).args(args).stdout(nowhere);
        let out = cmd.output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {said}");
        assert!(
            said.contains("could not write the result"),
            "{args:?}: {said}"
        );
        assert!(said.contains("Run `preci digest`"), "{args:?}: {said}");
    }
}
