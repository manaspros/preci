//! How evals, quarantined tests and build hosts look in both views.

use std::collections::BTreeMap;
use std::path::PathBuf;

use preci_core::config::{CheckKind, GuardMode};
use preci_core::report::{
    CaseDrop, CheckResult, CheckStatus, Compliance, EvalResult, EvalVerdict, Failure, GuardFlag,
    GuardRule, NotStarted, Novelty, RunId, RunReport, SkipReason,
};
use preci_digest::budget::MAX_CHARS;
use preci_digest::{render_agent, render_for_sending, render_human};

fn check(name: &str, status: CheckStatus) -> CheckResult {
    CheckResult {
        name: name.into(),
        status,
        duration_ms: 1000,
        exit_code: Some(0),
        log_path: PathBuf::from("x.log"),
        failures: vec![],
        tests_run: None,
        not_started: None,
        eval: None,
        quarantined: vec![],
        on_base: None,
        central: false,
        quarantine_ends: BTreeMap::new(),
        ran_on: None,
        fixable: false,
        resources: None,
    }
}

fn failure(check: &str, id: &str) -> Failure {
    Failure {
        check: check.into(),
        kind: CheckKind::Test,
        test_id: Some(id.into()),
        file: Some("src/auth/login.test.ts".into()),
        line: Some(58),
        message: "expected 401, received 200".into(),
        detail: None,
        log_lines: None,
        novelty: Novelty::Unknown,
        fingerprint: "fp".into(),
    }
}

fn regression() -> EvalResult {
    let worst = |case: &str| CaseDrop {
        case: case.into(),
        base_bp: 10_000,
        head_bp: 0,
    };
    EvalResult {
        verdict: EvalVerdict::Regressed,
        why: "the score dropped".into(),
        base_commit: Some("b".into()),
        pairs: 20,
        trials: 3,
        confidence: 95,
        head_bp: 6000,
        base_bp: Some(10_000),
        interval_bp: Some((-6352, -1648)),
        worst: vec![worst("case 0"), worst("case 1")],
        removed: 0,
        changed: 0,
        tokens: 12_000,
        micro_usd: None,
        proxy_runs: vec![],
    }
}

fn eval(name: &str, result: EvalResult, status: CheckStatus) -> CheckResult {
    CheckResult {
        eval: Some(result),
        ..check(name, status)
    }
}

fn partial() -> EvalResult {
    EvalResult {
        verdict: EvalVerdict::Partial,
        why: "the budget of 5000 tokens was reached after 1 of 3 trials (4900 used), so this proves nothing".into(),
        trials: 1,
        interval_bp: None,
        worst: vec![],
        ..regression()
    }
}

fn quarantined(name: &str, tests: &[&str]) -> CheckResult {
    CheckResult {
        failures: tests.iter().map(|t| failure(name, t)).collect(),
        quarantined: tests.iter().map(|t| (*t).to_string()).collect(),
        quarantine_ends: tests
            .iter()
            .map(|t| ((*t).to_string(), "2027-01-05".to_string()))
            .collect(),
        ..check(name, CheckStatus::Passed)
    }
}

fn report(checks: Vec<CheckResult>) -> RunReport {
    RunReport {
        id: RunId("r_8f2c0000".into()),
        commit: "c0ffee".into(),
        base: Some("main@a1b9".into()),
        started_at: "2026-12-21T10:00:00Z".into(),
        duration_ms: 41_000,
        checks,
        guard: vec![],
        compliance: Compliance::Compliant,
        approved: vec![],
        changed_during_run: Default::default(),
        guard_mode: GuardMode::Warn,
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
fn regressed_partial_and_quarantined_lines() {
    let out = render_agent(&report(vec![
        eval("answers", regression(), CheckStatus::Failed),
        eval("tone", partial(), CheckStatus::Failed),
        quarantined("test", &["auth › rejects expired token"]),
    ]));
    assert_eq!(
        out,
        "\
preci ✗ 2 of 3 checks failed (run r_8f2c0000, 41s, base main@a1b9)
answers ✗ REGRESSED  score 100% → 60% (−40 points, 95% sure of −64 to −16), 20 cases × 3
          worst: case 0  100% → 0%
tone    ✗ PARTIAL  the budget of 5000 tokens was reached after 1 of 3 trials (4900 used), so this proves nothing
test ✓ with 1 QUARANTINED failure  auth › rejects expired token (until 2027-01-05)
more: preci log r_8f2c0000 answers"
    );
}

#[test]
fn a_green_run_still_shows_what_was_excused() {
    let r = report(vec![quarantined("test", &["a", "b", "c"])]);
    let out = render_agent(&r);
    assert!(out.starts_with("preci ✓ 1 check passed"), "{out}");
    assert!(out.contains("test ✓ with 3 QUARANTINED failures"), "{out}");
    assert!(out.contains("+2 more"), "{out}");
    assert!(!out.contains('✗'), "{out}");
    assert!(!out.contains("FLAKY"), "{out}");
    let human = render_human(&r, false);
    for name in ["a", "b", "c"] {
        assert!(human.contains(&format!("QUARANTINED   {name}")), "{human}");
    }
    assert!(human.contains("until 2027-01-05"), "{human}");
    assert!(human.trim_end().ends_with("git push"), "{human}");
}

#[test]
fn an_eval_that_could_not_tell_says_so() {
    let unsure = EvalResult {
        verdict: EvalVerdict::Inconclusive,
        why: "only 3 cases could be compared with the base, and it takes 5 to tell".into(),
        worst: vec![],
        ..regression()
    };
    let passed = report(vec![eval("answers", unsure.clone(), CheckStatus::Passed)]);
    let out = render_agent(&passed);
    assert!(out.contains("answers ⚠ CAN'T TELL  only 3 cases"), "{out}");
    let failed = report(vec![eval("answers", unsure, CheckStatus::Failed)]);
    let out = render_agent(&failed);
    assert!(out.contains("answers ✗ CAN'T TELL  only 3 cases"), "{out}");
    for r in [passed, failed] {
        assert!(render_human(&r, false).contains("CAN'T TELL"));
    }
}

/// Case names and the reason in words can quote prompts, so a copy that is sent has neither.
/// A plain run would have the files and variables that the clean one was asked to leave out.
#[test]
fn an_earlier_pass_of_a_clean_run_is_run_again_in_one() {
    let mut r = report(vec![
        check("unit", CheckStatus::Cached),
        check("lint", CheckStatus::Failed),
    ]);
    assert!(render_human(&r, false).contains("`preci run --fresh`"));
    r.clean = true;
    let said = render_human(&r, false);
    assert!(said.contains("`preci run --clean --fresh`"), "{said}");
}

/// Names of variables and of files that are in no commit.
#[test]
fn a_digest_for_sending_leaves_out_what_is_only_for_the_person_here() {
    let mut r = report(vec![check("lint", CheckStatus::Failed)]);
    r.own_notes = vec!["your shell has MY_SECRET_NAME".into()];
    assert!(render_agent(&r).contains("MY_SECRET_NAME"));
    assert!(!render_for_sending(&r).contains("MY_SECRET_NAME"));
    assert!(preci_digest::for_sending(&r).own_notes.is_empty());
}

#[test]
fn a_digest_for_sending_quotes_no_prompt() {
    for (verdict, still) in [
        (EvalVerdict::Regressed, "REGRESSED  score 100% → 60%"),
        (EvalVerdict::Inconclusive, "CAN'T TELL"),
        (EvalVerdict::BelowMinimum, "BELOW MINIMUM  score 60%"),
        (EvalVerdict::Partial, "proves nothing"),
    ] {
        let mut result = regression();
        result.verdict = verdict;
        result.why = "case `secret prompt` ended with an error".into();
        result.worst[0].case = "secret prompt".into();
        let r = report(vec![eval("answers", result, CheckStatus::Failed)]);
        assert!(render_agent(&r).contains("secret prompt"));
        let sent = render_for_sending(&r);
        assert!(sent.contains(still), "{sent}");
        assert!(!sent.contains("secret prompt"), "{sent}");
    }
}

#[test]
fn a_new_eval_and_changed_cases_are_mentioned() {
    let new = EvalResult {
        verdict: EvalVerdict::NoBase,
        base_bp: None,
        base_commit: None,
        interval_bp: None,
        worst: vec![],
        ..regression()
    };
    let out = render_agent(&report(vec![eval("answers", new, CheckStatus::Passed)]));
    assert!(out.contains("nothing to compare with"), "{out}");
    let edited = EvalResult {
        verdict: EvalVerdict::Passed,
        changed: 4,
        ..regression()
    };
    let out = render_agent(&report(vec![eval("answers", edited, CheckStatus::Passed)]));
    assert!(out.contains("4 cases"), "{out}");
    assert!(out.contains("not compared"), "{out}");
}

#[test]
fn an_eval_whose_tool_is_missing_could_not_start() {
    let mut c = eval("answers", partial(), CheckStatus::Failed);
    c.not_started = Some(NotStarted::not_installed("promptfoo"));
    let out = render_agent(&report(vec![c]));
    assert!(out.contains("1 of 1 check could not start"), "{out}");
    assert!(out.contains("`promptfoo` is not installed"), "{out}");
}

#[test]
fn partial_never_says_passed() {
    let r = report(vec![eval("answers", partial(), CheckStatus::Failed)]);
    for out in [render_agent(&r), render_human(&r, false)] {
        assert!(!out.contains("passed"), "{out}");
        assert!(!out.contains('✓'), "{out}");
        assert!(!out.contains("git push"), "{out}");
        assert!(out.contains("PARTIAL"), "{out}");
        assert!(out.contains("proves nothing"), "{out}");
    }
    // Also when nobody wrote down why.
    let silent = EvalResult {
        why: String::new(),
        ..partial()
    };
    let r = report(vec![eval("answers", silent, CheckStatus::Failed)]);
    assert!(render_agent(&r).contains("proves nothing"));
}

#[test]
fn the_build_host_is_named() {
    let mut bad = check("heavy", CheckStatus::Failed);
    bad.failures = vec![failure("heavy", "gpu › adds")];
    bad.ran_on = Some("gpu-1".into());
    let out = render_agent(&report(vec![bad.clone()]));
    assert!(out.contains("on the build host gpu-1"), "{out}");
    assert!(out.contains("src/auth/login.test.ts:58"), "{out}");
    assert!(render_human(&report(vec![bad]), false).contains("on the build host gpu-1"));
    let mut good = check("heavy", CheckStatus::Passed);
    good.ran_on = Some("gpu-1".into());
    assert!(render_human(&report(vec![good]), false).contains("on the build host gpu-1"));
}

#[test]
fn a_false_condition_is_said_in_words() {
    let r = report(vec![
        check("test", CheckStatus::Passed),
        check("docs", CheckStatus::Skipped(SkipReason::Condition)),
    ]);
    let out = render_human(&r, false);
    assert!(out.contains("its `when` is false for this change"), "{out}");
}

#[test]
fn digest_stays_under_1600_chars_with_everything() {
    let long = "very long name with many words ".repeat(20);
    let mut everything = Vec::new();
    for i in 0..12 {
        let name = format!("check-number-{i}-{}", "x".repeat(80));
        let mut bad = check(&name, CheckStatus::Failed);
        bad.failures = (0..5)
            .map(|n| failure(&name, &format!("{long}{n}")))
            .collect();
        bad.ran_on = Some("h".repeat(300));
        everything.push(bad);
        everything.push(quarantined(&format!("q{name}"), &[long.as_str(), "b", "c"]));
        let mut worst = regression();
        worst.worst[0].case = long.clone();
        everything.push(eval(&format!("e{name}"), worst, CheckStatus::Failed));
        let unsure = EvalResult {
            verdict: EvalVerdict::Inconclusive,
            why: long.clone(),
            ..regression()
        };
        everything.push(eval(&format!("u{name}"), unsure, CheckStatus::Passed));
        let mut lost = check(&format!("l{name}"), CheckStatus::Failed);
        lost.not_started = Some(NotStarted {
            program: "a build host".into(),
            reason: long.clone(),
            fix: long.clone(),
        });
        everything.push(lost);
    }
    let flag = GuardFlag {
        rule: GuardRule::TestCountDrop,
        file: Some(format!("{}/x.ts", "dir/".repeat(80))),
        line: Some(3),
        message: long.clone(),
    };
    let mut r = report(everything);
    r.guard = vec![flag.clone(); 6];
    r.approved = vec![flag; 6];
    r.changed_during_run.tracked = vec![long.clone(), long.clone()];
    let mut green = r.clone();
    green.checks.retain(|c| c.status == CheckStatus::Passed);
    for r in [r, green] {
        let out = render_agent(&r);
        assert!(out.chars().count() <= MAX_CHARS, "{}", out.chars().count());
        // The excused failures and the next step are there however much else there is.
        assert!(out.contains("QUARANTINED"), "{out}");
        assert!(out.lines().last().unwrap().contains("preci "), "{out}");
    }
}

#[test]
fn a_repairable_check_names_the_fix_and_still_says_how_to_get_more() {
    let mut fmt = check("fmt", CheckStatus::Failed);
    fmt.fixable = true;
    let one = report(vec![fmt.clone(), check("test", CheckStatus::Passed)]);
    let out = render_agent(&one);
    let last = out.lines().last().unwrap();
    assert!(last.starts_with("next: preci fix fmt   |  more: "), "{out}");
    assert!(last.contains("preci log r_8f2c0000 fmt"), "{out}");
    let human = render_human(&one, false);
    assert!(human.ends_with("Next step:\n  preci fix fmt\n"), "{human}");

    let mut lint = check("lint", CheckStatus::Failed);
    lint.fixable = true;
    let out = render_agent(&report(vec![fmt, lint]));
    assert!(
        out.lines()
            .last()
            .unwrap()
            .starts_with("next: preci fix   |"),
        "{out}"
    );
}
