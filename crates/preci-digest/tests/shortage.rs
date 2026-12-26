//! A check without a result because memory ran out is told apart from a failing one.

use preci_core::config::{CheckKind, OnNoResources};
use preci_core::report::{
    CheckResult, CheckStatus, Compliance, Failure, Novelty, Resource, ResourceUse, RunId,
    RunReport, Shortage,
};
use preci_digest::{render_agent, render_human};

fn check(name: &str, status: CheckStatus) -> CheckResult {
    CheckResult {
        name: name.into(),
        status,
        duration_ms: 1000,
        exit_code: Some(1),
        log_path: format!("{name}.log").into(),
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

fn short(name: &str, computer: bool) -> CheckResult {
    CheckResult {
        resources: Some(ResourceUse {
            peak_bytes: 4 << 30,
            retried: true,
            shortage: Some(Shortage {
                of: Resource::Memory,
                proven: true,
                computer,
                why: "the linker asked for more memory and got none".into(),
                running: vec!["node 3.1 GB".into(), "lint of web".into()],
            }),
            ..ResourceUse::default()
        }),
        ..check(name, CheckStatus::Failed)
    }
}

/// With everything else a digest can say at its longest.
#[test]
fn a_shortage_stays_next_to_the_lines_about_the_checks() {
    let mut r = report(vec![short("build", true), short("test", true)]);
    r.checks_change = Some("c".repeat(420));
    r.checks_notes = vec!["n".repeat(200), "m".repeat(200)];
    r.shared_missing = Some("s".repeat(320));
    let digest = render_agent(&r);
    assert!(
        digest.contains("NOT CHECKED, not enough memory"),
        "{digest}"
    );
    assert!(digest.contains("don't debug it"), "{digest}");
    assert!(digest.chars().count() <= 1600, "{digest}");
}

fn failing(name: &str) -> CheckResult {
    CheckResult {
        failures: vec![Failure {
            check: name.into(),
            kind: CheckKind::Test,
            test_id: Some("adds".into()),
            file: None,
            line: None,
            message: "expected 4".into(),
            detail: None,
            log_lines: None,
            novelty: Novelty::New,
            fingerprint: "fp".into(),
        }],
        ..check(name, CheckStatus::Failed)
    }
}

fn report(checks: Vec<CheckResult>) -> RunReport {
    RunReport {
        id: RunId("r_8f2c".into()),
        commit: "c0ffee".into(),
        base: None,
        started_at: "2026-12-22T10:00:00Z".into(),
        duration_ms: 41_000,
        checks,
        guard: vec![],
        compliance: Compliance::Compliant,
        approved: vec![],
        changed_during_run: Default::default(),
        guard_mode: preci_core::config::GuardMode::Warn,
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

#[test]
fn the_agent_is_told_to_deliver_and_not_to_debug() {
    let r = report(vec![
        check("lint", CheckStatus::Passed),
        short("build", true),
        short("test", true),
    ]);
    let text = render_agent(&r);
    assert!(text.starts_with("preci ⚠ NOT CHECKED: "), "{text}");
    assert!(
        text.contains("not enough memory: the linker asked"),
        "{text}"
    );
    assert!(
        text.contains("running then: node 3.1 GB, lint of web"),
        "{text}"
    );
    assert_eq!(text.matches("Commit and push").count(), 1, "{text}");
    assert!(!text.contains("failed"), "{text}");
    assert!(text.contains("preci explain r_8f2c"), "{text}");
    assert!(text.chars().count() <= 1600);
}

#[test]
fn it_waits_when_the_repo_says_so_or_the_computer_had_room() {
    let mut held = report(vec![short("build", true)]);
    held.on_no_resources = OnNoResources::Block;
    let text = render_agent(&held);
    assert!(text.contains("on_no_resources: block"), "{text}");
    assert!(!text.contains("Commit and push"), "{text}");

    let own = render_agent(&report(vec![short("build", false)]));
    assert!(own.contains("the push waits"), "{own}");
    assert!(!own.contains("Commit and push"), "{own}");
}

#[test]
fn a_real_failure_beside_it_comes_first_and_keeps_the_run_failed() {
    let r = report(vec![short("build", true), failing("test")]);
    assert!(!r.only_short());
    let text = render_agent(&r);
    assert!(text.starts_with("preci ✗"), "{text}");
    let at = |what: &str| text.find(what).unwrap_or_else(|| panic!("{what}: {text}"));
    assert!(at("adds") < at("NOT CHECKED"), "{text}");
    assert!(!text.contains("Commit and push"), "{text}");
}

#[test]
fn people_read_the_same() {
    let text = render_human(&report(vec![short("build", true)]), false);
    assert!(
        text.contains("NOT CHECKED: 1 of 1 check not checked"),
        "{text}"
    );
    assert!(text.contains("not enough memory"), "{text}");
    assert!(text.contains("git push"), "{text}");
}

#[test]
fn a_pass_on_the_second_try_is_a_pass_with_a_note() {
    let mut passed = check("build", CheckStatus::Passed);
    passed.resources = Some(ResourceUse {
        retried: true,
        ..ResourceUse::default()
    });
    let r = report(vec![passed]);
    assert_eq!(r.exit_code(), 0);
    let text = render_human(&r, false);
    assert!(
        text.contains("seemed to lack memory and ran again, alone") && !text.contains("fewer"),
        "{text}"
    );
}

fn unfinished(name: &str) -> CheckResult {
    let mut c = short(name, true);
    let resources = c.resources.as_mut().unwrap();
    resources.shortage = Some(Shortage {
        of: Resource::Time,
        proven: true,
        computer: true,
        why: "over 25 minutes".into(),
        running: vec![],
    });
    c
}

/// Nobody knows whether it passes, and the central rules say that the push needs it.
#[test]
fn a_required_central_check_that_was_not_finished_holds_the_push() {
    let mut r = report(vec![unfinished("e2e"), unfinished("load")]);
    r.on_no_resources = OnNoResources::Push;
    assert!(r.lets_push_through());
    r.checks[0].central = true;
    assert!(!r.lets_push_through());
    for said in [render_agent(&r), render_human(&r, false)] {
        let says = "The push is held: the shared rules require e2e.";
        assert!(said.contains(says), "{said}");
        assert!(!said.contains("goes ahead"), "{said}");
        // There are no others.
        assert!(!said.contains("Fix the other problems"), "{said}");
        assert!(said.contains("preci run"), "{said}");
    }
    // Where nothing holds a push, this doesn't either.
    r.mode = Some(preci_core::config::Mode::Warn);
    assert!(r.lets_push_through());
}

/// An agent does what `next:` says, and it was told to leave the old one alone.
#[test]
fn the_next_step_never_repairs_what_is_old() {
    let old = |name: &str| CheckResult {
        on_base: Some(preci_core::report::OnBase::Same),
        fixable: true,
        ..failing(name)
    };
    let said = render_agent(&report(vec![old("lint")]));
    assert!(said.contains("Leave it"), "{said}");
    assert!(!said.contains("next: preci fix"), "{said}");
    let new = CheckResult {
        fixable: true,
        ..failing("format")
    };
    let said = render_agent(&report(vec![old("lint"), new.clone()]));
    assert!(said.contains("next: preci fix format "), "{said}");
    let more = CheckResult {
        name: "types".into(),
        ..new.clone()
    };
    let said = render_agent(&report(vec![old("lint"), new, more]));
    assert!(!said.contains("next: preci fix  "), "{said}");
    let human = render_human(&report(vec![old("lint")]), false);
    assert!(!human.contains("next: preci fix"), "{human}");
}

#[test]
fn the_slowest_is_offered_to_hosted_ci_only_where_a_workflow_is_known_to_run_it() {
    let mut cut = unfinished("e2e");
    cut.duration_ms = 1_800_000;
    let mut r = report(vec![cut]);
    let text = render_agent(&r);
    assert!(text.contains("Slowest: e2e (30 min)"), "{text}");
    assert!(!text.contains("ci-only"), "{text}");
    r.hosted = vec!["e2e".into()];
    let text = render_agent(&r);
    assert!(
        text.contains("Left to hosted CI it counts as hosted minutes: `preci ci-only e2e`. If you are an agent, ask the user first."),
        "{text}"
    );
}
