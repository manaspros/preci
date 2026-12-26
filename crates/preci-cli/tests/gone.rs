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
    repo_of("lint", said, every_time, beside, "", &[])
}

/// The same, with `lint` of `kind`, with `more` lines in its definition and `also` as more arguments.
fn repo_of(
    kind: &str,
    said: &str,
    every_time: bool,
    beside: bool,
    more: &str,
    also: &[&str],
) -> FixtureRepo {
    let mut lint = vec![
        "--append-to",
        "lint-runs.local",
        "--say",
        said,
        "--exit",
        "2",
    ];
    lint.extend(also);
    if !every_time {
        lint.extend(["--only-first", "lint.local"]);
    }
    if beside {
        lint.extend(["--wait-for-file", "test.local"]);
    }
    let mut config = format!("version: 1\nchecks:\n  lint:\n    run: {}\n", tool(&lint));
    config.push_str(&format!("    kind: {kind}\n    rerun_failed: 2\n{more}"));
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
    run_with(fx, &["run", "--all", "--json"])
}

fn run_with(fx: &FixtureRepo, args: &[&str]) -> Value {
    let mut cmd = preci_testkit::preci_command();
    cmd.args(args).current_dir(fx.dir.path());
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

/// A test can fail on a missing file for a reason of its own, and pass the next time.
#[test]
fn a_test_check_is_not_excused() {
    let fx = repo_of("test", GONE, false, true, "", &[]);
    let report = run(&fx);
    assert_eq!(
        lint(&fx, &report),
        (json!("failed").to_string(), 1),
        "{report}"
    );
}

/// With a report that preci reads, `rerun_failed` would start the check again. One second try is all.
#[test]
fn rerun_failed_adds_no_third_run() {
    let said = json!({
        "version": "2.1.0",
        "runs": [{
            "tool": { "driver": { "name": "x" } },
            "results": [{ "level": "error", "message": { "text": GONE } }],
        }],
    });
    let more = "    report: { format: sarif, path: r.local }\n";
    let writes = ["--write-file", "r.local", "--from", "said.local"];
    let fx = repo_of("lint", GONE, true, true, more, &writes);
    fx.write("said.local", &said.to_string());
    let report = run(&fx);
    assert_eq!(
        lint(&fx, &report),
        (json!("failed").to_string(), 2),
        "{report}"
    );
}

/// Like a second try for lack of memory: the first one can have failed for a reason of its own.
#[test]
fn a_pass_of_the_run_alone_is_not_kept_for_the_next_run() {
    let fx = repo(GONE, false, true);
    fx.write("new.mjs", "export default 1\n");
    let first = run_with(&fx, &["run", "--json"]);
    assert_eq!(
        lint(&fx, &first),
        (json!("passed").to_string(), 2),
        "{first}"
    );
    let second = run_with(&fx, &["run", "--json"]);
    assert_eq!(
        lint(&fx, &second),
        (json!("passed").to_string(), 3),
        "{second}"
    );
}
