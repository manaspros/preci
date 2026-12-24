//! Review G: when a push goes ahead although a check has no result.

use preci_core::config::{GuardMode, OnNoResources};
use preci_core::report::{GuardFlag, GuardRule, RunReport};
use serde_json::{Value, json};

fn check(name: &str, computer: bool, failures: Value) -> Value {
    json!({
        "name": name, "status": "failed", "duration_ms": 1, "exit_code": 1, "log_path": "x.log",
        "failures": failures, "tests_run": null,
        "resources": { "shortage": {
            "of": "memory", "proven": true, "computer": computer, "why": "x",
        }},
    })
}

fn report(checks: Vec<Value>) -> RunReport {
    serde_json::from_value(json!({
        "id": "r_1", "commit": "c", "base": null, "started_at": "", "duration_ms": 1,
        "checks": checks, "guard": [], "compliance": "compliant", "config_hash": "h",
    }))
    .unwrap()
}

#[test]
fn a_push_goes_ahead_only_when_nothing_else_is_wrong() {
    let short = || check("a", true, json!([]));
    assert!(report(vec![short()]).lets_push_through());
    assert_ne!(report(vec![short()]).exit_code(), 0);

    let own = check("b", false, json!([]));
    assert!(!report(vec![short(), own]).lets_push_through());

    let mut real = check("b", true, json!([]));
    real["failures"] = json!([{
        "check": "b", "kind": "test", "test_id": "t", "file": null, "line": null,
        "message": "m", "detail": null, "log_lines": null, "novelty": "new", "fingerprint": "f",
    }]);
    assert!(!report(vec![short(), real]).lets_push_through());

    let mut guarded = report(vec![short()]);
    guarded.guard.push(GuardFlag {
        rule: GuardRule::SkipMarkerAdded,
        file: None,
        line: None,
        message: "x".into(),
    });
    guarded.guard_mode = GuardMode::Warn;
    assert!(guarded.lets_push_through());
    guarded.guard_mode = GuardMode::Block;
    assert!(!guarded.lets_push_through());

    let mut edited = report(vec![short()]);
    edited.changed_during_run.tracked.push("a.rs".into());
    assert!(!edited.lets_push_through());

    let mut held = report(vec![short()]);
    held.on_no_resources = OnNoResources::Block;
    assert!(held.only_short() && !held.lets_push_through());
}
