//! End-to-end tests for `preci approve`, driven through the real binary.
//!
//! A human at a terminal types a code back; tests have no terminal, so the ones that need an
//! approval use `PRECI_TEST_APPROVE_CODE`, which only debug builds honor (R7). Those tests are
//! compiled out of release test runs.

use std::path::Path;

use assert_cmd::Command as Cmd;
use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::Value;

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
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn quoted(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap()
}

fn check_yml(extra_arg: &str) -> String {
    format!(
        "version: 1\nchecks:\n  fake:\n    run: [{}, \"--exit\", \"0\"{extra_arg}]\n",
        quoted(&fake_tool_path())
    )
}

/// A repo whose `.preci.yml` is committed on `main`, then edited in the working tree. Editing
/// `.preci.yml` trips the protected-file guard rule, so a run exits 2.
fn flagged_repo() -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(".preci.yml", &check_yml(""));
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    fx.write(".preci.yml", &check_yml(", \"--stdout-lines\", \"1\""));
    fx
}

fn preci(fx: &FixtureRepo) -> Cmd {
    let mut cmd = Cmd::from_std(preci_testkit::preci_command());
    cmd.current_dir(fx.dir.path());
    for v in AGENT_ENV {
        cmd.env_remove(v);
    }
    cmd.env_remove("PRECI_TEST_APPROVE_CODE");
    cmd
}

/// Run once and return the run id; the run is expected to exit 2.
fn flagged_run(fx: &FixtureRepo) -> String {
    let out = preci(fx).args(["run", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!report["guard"].as_array().unwrap().is_empty(), "{report}");
    report["id"].as_str().unwrap().to_string()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn refuses_without_tty() {
    let fx = flagged_repo();
    let id = flagged_run(&fx);
    let out = preci(&fx).args(["approve", &id]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = text(&out.stderr);
    assert_eq!(
        err.trim_end(),
        format!(
            "preci approve needs a person's yes. In Claude Code, call the MCP tool preci_waiting with what=\"{id}\", then preci_approve: the person is asked there. If those tools are missing, `preci add claude` connects them, after the person agreed to that. Everywhere else, a person runs this in a terminal of their own: preci approve {id}"
        )
    );
    // Nothing was approved: the same inputs still block.
    preci(&fx).args(["run"]).assert().code(2);
}

#[cfg(debug_assertions)]
#[test]
fn approval_unblocks_same_inputs() {
    let fx = flagged_repo();
    let id = flagged_run(&fx);
    let out = preci(&fx)
        .env("PRECI_TEST_APPROVE_CODE", "alpha-bravo-charlie-delta")
        .args(["approve", &id])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(text(&out.stdout).contains("approved"), "{out:?}");

    let run = preci(&fx).args(["run"]).output().unwrap();
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    let shown = text(&run.stdout);
    assert!(shown.contains("approved by human"), "{shown}");
}

#[cfg(debug_assertions)]
#[test]
fn approval_voided_by_change() {
    let fx = flagged_repo();
    let id = flagged_run(&fx);
    preci(&fx)
        .env("PRECI_TEST_APPROVE_CODE", "alpha-bravo-charlie-delta")
        .args(["approve", &id])
        .assert()
        .code(0);
    preci(&fx).args(["run"]).assert().code(0);

    // Any further change cancels the approval, even in a file no check looks at.
    fx.write("notes.txt", "one more change\n");
    let run = preci(&fx).args(["run"]).output().unwrap();
    assert_eq!(run.status.code(), Some(2), "{run:?}");
    assert!(!text(&run.stdout).contains("approved by human"), "{run:?}");
}

#[cfg(debug_assertions)]
#[test]
fn a_rule_can_be_approved_alone() {
    let fx = flagged_repo();
    let id = flagged_run(&fx);
    // The run's only flag is protected-file-edited; naming another rule approves nothing.
    let other = preci(&fx)
        .env("PRECI_TEST_APPROVE_CODE", "alpha-bravo-charlie-delta")
        .args(["approve", &format!("{id}:skip-marker-added")])
        .output()
        .unwrap();
    assert_eq!(other.status.code(), Some(1), "{other:?}");
    assert!(text(&other.stderr).contains("preci explain"), "{other:?}");
    preci(&fx).args(["run"]).assert().code(2);

    preci(&fx)
        .env("PRECI_TEST_APPROVE_CODE", "alpha-bravo-charlie-delta")
        .args(["approve", &format!("{id}:protected-file-edited")])
        .assert()
        .code(0);
    preci(&fx).args(["run"]).assert().code(0);
}

/// Without a terminal (the test default) each of these must fail with its own message, not the
/// "needs a human" one: the run is validated before the terminal check.
fn approve_err(fx: &FixtureRepo, spec: &str) -> String {
    let out = preci(fx).args(["approve", spec]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = text(&out.stderr);
    assert!(!err.contains("needs a person's yes"), "{err}");
    err
}

#[test]
fn unknown_rule_is_explained() {
    let fx = flagged_repo();
    let id = flagged_run(&fx);
    let err = approve_err(&fx, &format!("{id}:no-such-rule"));
    assert!(
        err.contains("`no-such-rule` is not a guard rule") && err.contains("preci explain"),
        "{err}"
    );
}

#[test]
fn rule_the_run_did_not_trip_is_explained() {
    let fx = flagged_repo();
    let id = flagged_run(&fx);
    let err = approve_err(&fx, &format!("{id}:skip-marker-added"));
    assert!(
        err.contains("no `skip-marker-added` guard flag") && err.contains("preci explain"),
        "{err}"
    );
}

#[test]
fn unknown_run_is_explained() {
    let fx = flagged_repo();
    flagged_run(&fx);
    let err = approve_err(&fx, "r_00000000");
    assert!(
        err.contains("no run called r_00000000") && err.contains("preci digest"),
        "{err}"
    );
}

#[test]
fn run_without_flags_is_explained() {
    let fx = fixture("empty");
    fx.write(".preci.yml", &check_yml(""));
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    let out = preci(&fx).args(["run", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let id = serde_json::from_slice::<Value>(&out.stdout).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let err = approve_err(&fx, &id);
    assert!(
        err.contains("has no guard flags") && err.contains("preci digest"),
        "{err}"
    );
}

#[test]
fn run_without_recorded_inputs_is_explained() {
    let fx = flagged_repo();
    let id = flagged_run(&fx);
    let meta = fx
        .dir
        .path()
        .join(".git/preci/runs")
        .join(&id)
        .join("meta.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
    value.as_object_mut().unwrap().remove("input_hash");
    std::fs::write(&meta, serde_json::to_vec(&value).unwrap()).unwrap();
    let err = approve_err(&fx, &id);
    assert!(
        err.contains("did not record its inputs") && err.contains("preci run"),
        "{err}"
    );
}

#[cfg(debug_assertions)]
#[test]
fn approved_flags_stay_in_the_report_and_do_not_block() {
    let fx = flagged_repo();
    let id = flagged_run(&fx);
    preci(&fx)
        .env("PRECI_TEST_APPROVE_CODE", "alpha-bravo-charlie-delta")
        .args(["approve", &id])
        .assert()
        .code(0);

    let out = preci(&fx).args(["run", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(report["guard"].as_array().unwrap().is_empty(), "{report}");
    assert_eq!(
        report["approved"][0]["rule"], "protected_file_edited",
        "{report}"
    );

    // The digest and explain of that run show the approval.
    let new_id = report["id"].as_str().unwrap();
    let digest = preci(&fx).args(["digest", new_id]).output().unwrap();
    assert!(
        text(&digest.stdout).contains("approved by human: protected-file-edited"),
        "{digest:?}"
    );
    let explain = preci(&fx).args(["explain", new_id]).output().unwrap();
    let said = text(&explain.stdout);
    assert!(
        said.contains("approved 1 flag") || said.contains("approved 1 flag(s)"),
        "{said}"
    );
}

#[test]
fn explain_says_the_terminal_is_the_barrier() {
    let fx = flagged_repo();
    let id = flagged_run(&fx);
    let out = preci(&fx).args(["explain", &id]).output().unwrap();
    let said = text(&out.stdout);
    assert!(
        said.contains("not the approval file") && said.contains("not a determined local user"),
        "{said}"
    );
}
