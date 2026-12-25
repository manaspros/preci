//! A check that failed on a file which another check had there only for a moment runs once more,
//! alone, and that result counts.

use std::path::Path;

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::{Value, json};

/// What Node says for a file that was listed and is gone when it is opened.
const GONE: &str = "Error: ENOENT: no such file or directory, open 'gone.tmp.mjs'";

fn git(dir: &Path, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// The fake tool with `args`, as a check's `run`.
fn tool(args: &[&str]) -> String {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    let all: Vec<&str> = std::iter::once(tool.as_str())
        .chain(args.iter().copied())
        .collect();
    serde_json::to_string(&all).unwrap()
}

/// `lint` says `said` and fails, the first time or always. With `beside`, a second check runs at
/// the same time: each waits until the other has started.
fn repo(said: &str, every_time: bool, beside: bool) -> FixtureRepo {
    let mut lint = vec![
        "--append-to",
        "lint-runs.local",
        "--say",
        said,
        "--exit",
        "2",
    ];
    if !every_time {
        lint.extend(["--only-first", "lint.local"]);
    }
    if beside {
        lint.extend(["--wait-for-file", "test.local"]);
    }
    let mut config = format!("version: 1\nchecks:\n  lint:\n    run: {}\n", tool(&lint));
    config.push_str("    rerun_failed: 2\n");
    if beside {
        let test = tool(&[
            "--touch-file",
            "test.local",
            "--wait-for-file",
            "lint-runs.local",
        ]);
        config.push_str(&format!("  test:\n    run: {test}\n"));
    }
    let fx = fixture("empty");
    fx.write(".preci.yml", &config);
    fx.write(".gitignore", "*.local\n");
    fx.write("kept.mjs", "export default {}\n");
    let dir = fx.dir.path();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "checks"]);
    fx
}

/// The report of `preci run`.
fn run(fx: &FixtureRepo) -> Value {
    let mut cmd = preci_testkit::preci_command();
    cmd.args(["run", "--all", "--json"])
        .current_dir(fx.dir.path());
    let out = cmd.output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

/// The status of `lint`, and how often it ran.
fn lint(fx: &FixtureRepo, report: &Value) -> (String, usize) {
    let checks = report["checks"].as_array().unwrap();
    let lint = checks.iter().find(|c| c["name"] == "lint").unwrap();
    let runs = std::fs::read_to_string(fx.dir.path().join("lint-runs.local")).unwrap();
    (lint["status"].to_string(), runs.lines().count())
}

fn notes(report: &Value) -> String {
    report["checks_notes"].to_string()
}

#[test]
fn a_file_that_was_there_only_for_a_moment_is_no_red() {
    // As ESLint ends, with the places of its own stack.
    let crash = format!(
        "Oops! Something went wrong! :(\n\nESLint: 9.39.5\n\n{GONE}\n    at async open \
         (node:internal/fs/promises:639:25)\n    at async \
         /r/node_modules/eslint/lib/eslint/eslint-helpers.js:1306:21"
    );
    let fx = repo(&crash, false, true);
    let report = run(&fx);
    assert_eq!(
        lint(&fx, &report),
        (json!("passed").to_string(), 2),
        "{report}"
    );
    let notes = notes(&report);
    assert!(notes.contains("`lint` ran once more, alone"), "{notes}");
    assert!(notes.contains("gone.tmp.mjs"), "{notes}");
}

/// Then the file is one that the check needs. And one second try is all: `rerun_failed` adds none.
#[test]
fn a_file_that_is_still_missing_alone_stays_red() {
    let fx = repo(GONE, true, true);
    let report = run(&fx);
    assert_eq!(
        lint(&fx, &report),
        (json!("failed").to_string(), 2),
        "{report}"
    );
}

#[test]
fn a_check_that_ran_alone_is_not_run_again() {
    let fx = repo(GONE, false, false);
    let report = run(&fx);
    let (status, _) = lint(&fx, &report);
    assert_eq!(status, json!("failed").to_string(), "{report}");
    assert!(!notes(&report).contains("once more, alone"), "{report}");
}

/// git knows the file, so no other check made it for a moment.
#[test]
fn a_tracked_file_that_is_missing_stays_red() {
    let fx = repo(
        "Error: ENOENT: no such file or directory, open 'kept.mjs'",
        false,
        true,
    );
    std::fs::remove_file(fx.dir.path().join("kept.mjs")).unwrap();
    let report = run(&fx);
    assert!(!notes(&report).contains("once more, alone"), "{report}");
}

#[test]
fn a_check_that_names_a_finding_stays_red() {
    let said = format!("src/a.ts:3:1: error: Cannot find name 'x'.\n{GONE}");
    let fx = repo(&said, false, true);
    let report = run(&fx);
    assert!(!notes(&report).contains("once more, alone"), "{report}");
}
