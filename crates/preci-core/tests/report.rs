use std::path::PathBuf;

use preci_core::config::{CheckKind, GuardMode};
use preci_core::report::{
    CheckResult, CheckStatus, Compliance, GuardFlag, GuardRule, RunId, RunReport, SkipReason,
};

fn check(name: &str, status: CheckStatus) -> CheckResult {
    CheckResult {
        name: name.into(),
        status,
        duration_ms: 1,
        exit_code: None,
        log_path: PathBuf::from("x.log"),
        failures: vec![],
        tests_run: None,
        not_started: None,
        eval: None,
        quarantined: vec![],
        on_base: None,
        central: false,
        quarantine_ends: Default::default(),
        ran_on: None,
        fixable: false,
        resources: None,
    }
}

fn report(checks: Vec<CheckResult>, guard: Vec<GuardFlag>) -> RunReport {
    RunReport {
        id: RunId("r_deadbeef".into()),
        commit: "abc".into(),
        base: None,
        started_at: "2026-12-21T00:00:00Z".into(),
        duration_ms: 1,
        checks,
        guard,
        compliance: Compliance::Compliant,
        approved: vec![],
        changed_during_run: Default::default(),
        guard_mode: GuardMode::Block,
        mode: None,
        config_hash: "h".into(),
        on_no_resources: Default::default(),
        off: vec![],
        shared_missing: None,
        checks_change: None,
        partial: false,
        checks_chosen: Default::default(),
        checks_notes: Vec::new(),
        worktree: None,
        tree: None,
        open_changes: None,
        tree_after: None,
        clean: false,
        own_notes: Vec::new(),
        tests_not_compared: None,
        base_pushed: false,
        hosted: Vec::new(),
    }
}

fn flag() -> GuardFlag {
    GuardFlag {
        rule: GuardRule::SkipMarkerAdded,
        file: None,
        line: None,
        message: "m".into(),
    }
}

/// The exit code of `r` when the guard is set to `guard`.
fn exit_code(r: &RunReport, guard: GuardMode) -> i32 {
    let mut r = r.clone();
    r.guard_mode = guard;
    r.exit_code()
}

#[test]
fn exit_codes() {
    let _ = CheckKind::Test;
    let pass = report(
        vec![
            check("a", CheckStatus::Passed),
            check("b", CheckStatus::Cached),
        ],
        vec![],
    );
    assert_eq!(exit_code(&pass, GuardMode::Block), 0);

    let fail = report(
        vec![
            check("a", CheckStatus::Passed),
            check("b", CheckStatus::Failed),
        ],
        vec![],
    );
    assert_eq!(exit_code(&fail, GuardMode::Block), 1);

    let guarded_pass = report(vec![check("a", CheckStatus::Passed)], vec![flag()]);
    assert_eq!(exit_code(&guarded_pass, GuardMode::Block), 2);
    assert_eq!(exit_code(&guarded_pass, GuardMode::Warn), 0);

    let guarded_fail = report(vec![check("a", CheckStatus::Failed)], vec![flag()]);
    assert_eq!(exit_code(&guarded_fail, GuardMode::Block), 2);
    assert_eq!(exit_code(&guarded_fail, GuardMode::Warn), 1);

    let timeout = report(
        vec![
            check("a", CheckStatus::Passed),
            check("b", CheckStatus::TimedOut),
            check("c", CheckStatus::Skipped(SkipReason::DependencyFailed)),
        ],
        vec![],
    );
    assert_eq!(exit_code(&timeout, GuardMode::Block), 3);

    let timeout_and_fail = report(
        vec![
            check("a", CheckStatus::TimedOut),
            check("b", CheckStatus::Failed),
        ],
        vec![],
    );
    assert_eq!(exit_code(&timeout_and_fail, GuardMode::Block), 1);
}

#[test]
fn a_report_saved_without_guard_mode_still_loads() {
    let mut json = serde_json::to_value(report(vec![], vec![flag()])).unwrap();
    json.as_object_mut().unwrap().remove("guard_mode");
    let old: RunReport = serde_json::from_value(json).unwrap();
    assert_eq!(old.guard_mode, GuardMode::Block);
}

#[test]
fn a_skipped_check_is_never_counted_as_passed() {
    let untouched = CheckStatus::Skipped(SkipReason::PathsUnaffected);
    let remote = CheckStatus::Skipped(SkipReason::RemoteOnly);
    let summary = |statuses: &[CheckStatus]| {
        let checks = statuses.iter().map(|s| check("c", *s)).collect();
        report(checks, vec![]).checks_summary()
    };
    assert_eq!(
        summary(&[CheckStatus::Passed, CheckStatus::Cached, untouched]),
        "2 checks passed, 1 skipped"
    );
    assert_eq!(
        summary(&[CheckStatus::Failed, CheckStatus::Passed, remote]),
        "1 of 3 checks failed, 1 skipped"
    );
    assert_eq!(
        summary(&[untouched]),
        "nothing needed to run, no changed file matches the `paths` of 1 check"
    );
    assert_eq!(summary(&[untouched, remote]), "no checks ran, 2 skipped");
    assert_eq!(summary(&[]), "no checks ran");
    assert_eq!(
        summary(&[remote, remote]),
        "nothing was checked, all 2 checks run only in hosted CI"
    );
}
