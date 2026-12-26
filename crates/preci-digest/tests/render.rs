use std::path::PathBuf;

use preci_core::config::CheckKind;
use preci_core::report::{
    CheckResult, CheckStatus, Compliance, Failure, GuardFlag, GuardRule, Novelty, RunId, RunReport,
    SkipReason,
};
use preci_digest::{estimate_tokens, render_agent, render_human};

fn failure(
    check: &str,
    kind: CheckKind,
    id: Option<&str>,
    loc: Option<(&str, u32)>,
    msg: &str,
    novelty: Novelty,
) -> Failure {
    Failure {
        check: check.into(),
        kind,
        test_id: id.map(Into::into),
        file: loc.map(|l| l.0.into()),
        line: loc.map(|l| l.1),
        message: msg.into(),
        detail: None,
        log_lines: None,
        novelty,
        fingerprint: "fp".into(),
    }
}

/// `npm ci` does this to the programs of a package that is a folder of the repo.
#[test]
fn a_file_that_only_became_executable_is_named_with_the_command_that_ends_it() {
    let mut r = report(vec![check("test", CheckStatus::Passed, vec![])], vec![]);
    r.changed_during_run.tracked = vec!["tools/my jest.js".into()];
    r.changed_during_run.executable = r.changed_during_run.tracked.clone();
    let command = "git add --chmod=+x 'tools/my jest.js'";
    let agent = preci_digest::render_agent(&r);
    let human = preci_digest::render_human(&r, false);
    for text in [&agent, &human] {
        assert!(
            text.contains("tools/my jest.js became executable while the checks ran"),
            "{text}"
        );
        assert!(text.contains(&format!("`{command}`")), "{text}");
        assert!(!text.contains("when its content changes"), "{text}");
    }
    assert!(agent.ends_with(&format!("next: {command}")), "{agent}");
    assert!(human.ends_with(&format!("{command}\n")), "{human}");

    // Next to an edit, the edit is what matters.
    r.changed_during_run.tracked.push("src/a.ts".into());
    let mixed = preci_digest::render_agent(&r);
    assert!(mixed.contains("src/a.ts changed while"), "{mixed}");
    assert!(mixed.ends_with("next: preci run"), "{mixed}");
}

fn check(name: &str, status: CheckStatus, failures: Vec<Failure>) -> CheckResult {
    CheckResult {
        name: name.into(),
        status,
        duration_ms: 1000,
        exit_code: Some(i32::from(status == CheckStatus::Failed)),
        log_path: PathBuf::from(format!("{name}.log")),
        failures,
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
        id: RunId("r_8f2c".into()),
        commit: "c0ffee".into(),
        base: Some("main@a1b9".into()),
        started_at: "2026-12-21T10:00:00Z".into(),
        duration_ms: 41_000,
        checks,
        guard,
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

/// The run behind the spec §6.5 example. The untagged lint line comes before the base failure:
/// preci does not know where it comes from, so it may be new.
fn spec_report() -> RunReport {
    let mut new_fail = failure(
        "test",
        CheckKind::Test,
        Some("auth › rejects expired token"),
        Some(("src/auth/login.test.ts", 58)),
        "expected 401, received 200",
        Novelty::New,
    );
    new_fail.log_lines = Some((400, 460));
    let base_fail = failure(
        "test",
        CheckKind::Test,
        Some("billing › rounds cents"),
        None,
        "expected 1.01, received 1.00",
        Novelty::BaseFailing,
    );
    let lint = |line| {
        failure(
            "lint",
            CheckKind::Lint,
            Some("no-unused-vars"),
            Some(("src/api/user.ts", line)),
            "'x' is defined but never used",
            Novelty::Unknown,
        )
    };
    report(
        vec![
            check("build", CheckStatus::Passed, vec![]),
            check("typecheck", CheckStatus::Passed, vec![]),
            check("test", CheckStatus::Failed, vec![new_fail, base_fail]),
            check(
                "lint",
                CheckStatus::Failed,
                vec![lint(12), lint(19), lint(33)],
            ),
        ],
        vec![
            GuardFlag {
                rule: GuardRule::TestCountDrop,
                file: None,
                line: None,
                message: "test count 212 → 207 vs base".into(),
            },
            GuardFlag {
                rule: GuardRule::SkipMarkerAdded,
                file: Some("src/auth/login.test.ts".into()),
                line: Some(44),
                message: "new `.skip`".into(),
            },
        ],
    )
}

const SPEC_BLOCK: &str = "\
preci ✗ 2 of 4 checks failed (run r_8f2c, 41s, base main@a1b9)
The push is held.
⚠ guard: test count 212 → 207 vs base; new `.skip` in src/auth/login.test.ts:44
test  ✗ NEW  auth › rejects expired token   src/auth/login.test.ts:58
        expected 401, received 200
lint  ✗ 3× no-unused-vars  src/api/user.ts:12,19,33
        'x' is defined but never used
test  ✗ BASE-FAILING  billing › rounds cents  (also fails on main)
more: preci search \"expired token\" --run r_8f2c   |  preci log r_8f2c test --lines 400-460";

#[test]
fn snapshot_spec_example() {
    let out = render_agent(&spec_report());
    assert_eq!(out, SPEC_BLOCK);
    insta::assert_snapshot!(out);
}

#[test]
fn passing_run_is_one_line() {
    let r = report(
        vec![
            check("test", CheckStatus::Passed, vec![]),
            check("lint", CheckStatus::Cached, vec![]),
        ],
        vec![],
    );
    assert_eq!(
        render_agent(&r),
        "preci ✓ 2 checks passed (run r_8f2c, 41s)"
    );
}

#[test]
fn budget_respected() {
    let failures: Vec<Failure> = (0..500)
        .map(|i| {
            failure(
                "test",
                CheckKind::Test,
                Some(&format!("suite › case number {i}")),
                Some(("src/some/deeply/nested/file.test.ts", 10 + i)),
                &format!("expected {i} to equal {}", i + 1),
                Novelty::New,
            )
        })
        .collect();
    let r = report(vec![check("test", CheckStatus::Failed, failures)], vec![]);
    let out = render_agent(&r);
    assert!(
        estimate_tokens(&out) <= 400,
        "{} tokens",
        estimate_tokens(&out)
    );
    assert!(out.chars().count() <= 1600);
    let last = out.lines().last().unwrap();
    assert!(
        last.starts_with('…') && last.contains("more failures: preci log r_8f2c test"),
        "{last}"
    );
    // Whole failures only: the first one is intact.
    assert!(out.contains("suite › case number 0"));
}

#[test]
fn estimate_tokens_is_ceil_of_chars_over_four() {
    assert_eq!(estimate_tokens(""), 0);
    assert_eq!(estimate_tokens("abcd"), 1);
    assert_eq!(estimate_tokens("abcde"), 2);
    assert_eq!(estimate_tokens("✗✗✗✗✗"), 2);
}

#[test]
fn huge_guard_list_still_fits() {
    let guard: Vec<GuardFlag> = (0..200)
        .map(|i| GuardFlag {
            rule: GuardRule::SkipMarkerAdded,
            file: Some(format!("src/file{i}.test.ts")),
            line: Some(i),
            message: "new `.skip`".into(),
        })
        .collect();
    let r = report(
        vec![check(
            "test",
            CheckStatus::Failed,
            vec![failure(
                "test",
                CheckKind::Test,
                Some("a"),
                None,
                "m",
                Novelty::New,
            )],
        )],
        guard,
    );
    let out = render_agent(&r);
    assert!(out.chars().count() <= 1600);
    assert!(out.contains("⚠ guard:"), "{out}");
    assert!(out.contains("+197 more"), "{out}");
    assert!(out.contains("✗ NEW  a"), "{out}");
    assert!(out.lines().last().unwrap().starts_with("more:"), "{out}");
}

fn new_fail(check: &str, id: &str) -> Failure {
    failure(check, CheckKind::Test, Some(id), None, "boom", Novelty::New)
}

fn base_fail(check: &str, id: &str) -> Failure {
    failure(
        check,
        CheckKind::Test,
        Some(id),
        None,
        "boom",
        Novelty::BaseFailing,
    )
}

#[test]
fn new_failures_come_before_base_and_flaky_across_checks() {
    let flaky = failure(
        "e2e",
        CheckKind::Test,
        Some("flaky one"),
        None,
        "x",
        Novelty::Flaky,
    );
    let r = report(
        vec![
            check(
                "a",
                CheckStatus::Failed,
                vec![base_fail("a", "old breakage")],
            ),
            check("e2e", CheckStatus::Failed, vec![flaky]),
            check(
                "b",
                CheckStatus::Failed,
                vec![new_fail("b", "fresh breakage")],
            ),
        ],
        vec![],
    );
    let out = render_agent(&r);
    let pos = |needle: &str| {
        out.find(needle)
            .unwrap_or_else(|| panic!("{needle} in\n{out}"))
    };
    assert!(pos("NEW  fresh breakage") < pos("BASE-FAILING  old breakage"));
    assert!(pos("BASE-FAILING") < pos("FLAKY"));
    // The footer's query comes from the first shown failure (the NEW one in check b).
    let last = out.lines().last().unwrap();
    assert!(last.contains("preci log r_8f2c b"), "{last}");
}

#[test]
fn check_label_repeats_when_a_check_reappears() {
    let r = report(
        vec![
            check(
                "test",
                CheckStatus::Failed,
                vec![new_fail("test", "n1"), base_fail("test", "b1")],
            ),
            check("lint", CheckStatus::Failed, vec![new_fail("lint", "n2")]),
        ],
        vec![],
    );
    let out = render_agent(&r);
    let lines: Vec<&str> = out.lines().filter(|l| l.contains('✗')).skip(1).collect();
    // Order is n1 (test), n2 (lint), b1 (test): test is labelled again after lint.
    assert!(lines[0].starts_with("test  ✗ NEW  n1"), "{out}");
    assert!(lines[1].starts_with("lint  ✗ NEW  n2"), "{out}");
    assert!(lines[2].starts_with("test  ✗ BASE-FAILING  b1"), "{out}");
}

#[test]
fn truncation_keeps_new_failures() {
    let mut a: Vec<Failure> = (0..300)
        .map(|i| base_fail("a", &format!("old suite › legacy case number {i}")))
        .collect();
    a.push(new_fail("a", "the only fresh failure"));
    let r = report(
        vec![
            check("a", CheckStatus::Failed, a),
            check(
                "b",
                CheckStatus::Failed,
                vec![new_fail("b", "second fresh failure")],
            ),
        ],
        vec![],
    );
    let out = render_agent(&r);
    assert!(out.chars().count() <= 1600);
    assert!(out.contains("the only fresh failure"), "{out}");
    assert!(out.contains("second fresh failure"), "{out}");
    assert!(out.lines().last().unwrap().starts_with("… "), "{out}");
}

/// Fails when `large` (4 times the input of `small`) costs 8 times as much or more: linear work
/// costs about 4 times as much, quadratic work about 16. Both are timed here, turn by turn, and
/// the fastest of 3 counts, so a slow or busy machine slows both sides alike.
fn assert_grows_linearly(mut small: impl FnMut(), mut large: impl FnMut()) {
    let time = |f: &mut dyn FnMut()| {
        let start = std::time::Instant::now();
        f();
        start.elapsed().as_secs_f64()
    };
    let (mut s, mut l) = (f64::MAX, f64::MAX);
    for _ in 0..3 {
        s = s.min(time(&mut small));
        l = l.min(time(&mut large));
    }
    assert!(
        l < 8.0 * s,
        "4 times the input took {:.1} times as long ({s:.3}s, then {l:.3}s)",
        l / s
    );
}

/// A report with `n` test failures and `n` lint failures.
fn many_failures(n: u32) -> RunReport {
    let failures: Vec<Failure> = (0..n)
        .map(|i| {
            let mut f = new_fail("test", &format!("suite › case number {i}"));
            f.file = Some("src/a/b/c.test.ts".into());
            f.line = Some(i);
            f
        })
        .collect();
    let lints: Vec<Failure> = (0..n)
        .map(|i| {
            failure(
                "lint",
                CheckKind::Lint,
                Some("no-unused-vars"),
                Some(("src/x.ts", i)),
                "m",
                Novelty::New,
            )
        })
        .collect();
    report(
        vec![
            check("test", CheckStatus::Failed, failures),
            check("lint", CheckStatus::Failed, lints),
        ],
        vec![],
    )
}

#[test]
fn fifty_thousand_failures_render_fast() {
    let (small, large) = (many_failures(12_500), many_failures(50_000));
    let mut out = String::new();
    assert_grows_linearly(
        || {
            render_agent(&small);
        },
        || out = render_agent(&large),
    );
    assert!(out.chars().count() <= 1600);
    assert!(out.contains("more failures: preci log r_8f2c test"));
}

#[test]
fn very_long_message_is_clipped_and_still_shown() {
    let long = "x".repeat(10_000);
    let r = report(
        vec![check(
            "build",
            CheckStatus::Failed,
            vec![failure(
                "build",
                CheckKind::Build,
                None,
                None,
                &long,
                Novelty::New,
            )],
        )],
        vec![],
    );
    let out = render_agent(&r);
    assert!(out.chars().count() <= 1600);
    assert!(out.contains("build ✗ NEW  xxx"), "{out}");
    assert!(out.contains('…'));
    assert!(!out.contains("more failures") && !out.contains("more failure:"));
}

#[test]
fn very_long_test_id_and_path_still_show_one_failure() {
    let id = format!("suite › {}", "very long test name ".repeat(300));
    let path = format!("{}/deep/dir/file.ts", "some-long-directory/".repeat(100));
    let mut f = failure(
        "test",
        CheckKind::Test,
        Some(&id),
        Some((&path, 58)),
        &"m".repeat(5000),
        Novelty::New,
    );
    f.log_lines = Some((1, 2));
    let r = report(vec![check("test", CheckStatus::Failed, vec![f])], vec![]);
    let out = render_agent(&r);
    assert!(out.chars().count() <= 1600, "{} chars", out.chars().count());
    assert!(out.contains("✗ NEW  suite › very long"), "{out}");
    assert!(out.contains("…/some-long-directory"), "{out}");
    assert!(out.contains("/deep/dir/file.ts:58"), "{out}");
    assert!(!out.contains("more failure"), "{out}");
}

#[test]
fn long_lint_path_is_clipped_too() {
    let path = format!("{}/src/api/user.ts", "packages/".repeat(60));
    let r = report(
        vec![check(
            "lint",
            CheckStatus::Failed,
            vec![failure(
                "lint",
                CheckKind::Lint,
                Some("no-unused-vars"),
                Some((&path, 12)),
                "m",
                Novelty::New,
            )],
        )],
        vec![],
    );
    let out = render_agent(&r);
    assert!(out.contains("  …/packages"), "{out}");
    assert!(out.contains("/src/api/user.ts:12"), "{out}");
}

#[test]
fn five_hundred_lint_failures_fit() {
    // 500 different rules.
    let many_rules: Vec<Failure> = (0..500)
        .map(|i| {
            failure(
                "lint",
                CheckKind::Lint,
                Some(&format!("rule-number-{i}")),
                Some(("src/api/user.ts", i)),
                "m",
                Novelty::New,
            )
        })
        .collect();
    let out = render_agent(&report(
        vec![check("lint", CheckStatus::Failed, many_rules)],
        vec![],
    ));
    assert!(out.chars().count() <= 1600);
    assert!(out.contains("rule-number-0"));
    assert!(
        out.lines().last().unwrap().contains("more failures"),
        "{out}"
    );

    // One rule, 500 times.
    let one_rule: Vec<Failure> = (0..500)
        .map(|i| {
            failure(
                "lint",
                CheckKind::Lint,
                Some("no-unused-vars"),
                Some(("src/api/user.ts", i + 1)),
                "m",
                Novelty::New,
            )
        })
        .collect();
    let out = render_agent(&report(
        vec![check("lint", CheckStatus::Failed, one_rule)],
        vec![],
    ));
    assert!(
        out.contains("500× no-unused-vars  src/api/user.ts:1,2,3,4,5,6,…"),
        "{out}"
    );
    assert!(out.lines().last().unwrap().starts_with("more:"));
}

#[test]
fn passing_run_with_guard_flags_says_so_in_the_header() {
    let mut r = report(
        vec![
            check("build", CheckStatus::Passed, vec![]),
            check("test", CheckStatus::Passed, vec![]),
            check("lint", CheckStatus::Cached, vec![]),
            check("types", CheckStatus::Passed, vec![]),
        ],
        vec![GuardFlag {
            rule: GuardRule::SkipMarkerAdded,
            file: Some("src/a.test.ts".into()),
            line: Some(3),
            message: "new `.skip`".into(),
        }],
    );
    assert_eq!(
        render_agent(&r),
        "preci ✓ 4 checks passed, ⚠ 1 guard warning (run r_8f2c, 41s)\n\
         ⚠ guard: new `.skip` in src/a.test.ts:3\n\
         more: preci explain r_8f2c"
    );
    r.guard.push(r.guard[0].clone());
    assert!(
        render_agent(&r)
            .starts_with("preci ✓ 4 checks passed, ⚠ 2 guard warnings (run r_8f2c, 41s)")
    );
    // Without guard flags it is still exactly one line.
    r.guard.clear();
    assert_eq!(
        render_agent(&r),
        "preci ✓ 4 checks passed (run r_8f2c, 41s)"
    );
}

#[test]
fn dropped_failure_count_is_singular_or_plural() {
    let mut saw_one = false;
    for n in 1..60 {
        let failures: Vec<Failure> = (0..n)
            .map(|i| {
                failure(
                    "test",
                    CheckKind::Test,
                    Some(&format!("suite › a reasonably long test name {i}")),
                    Some(("src/some/path/file.test.ts", 10)),
                    "expected something else entirely",
                    Novelty::New,
                )
            })
            .collect();
        let out = render_agent(&report(
            vec![check("test", CheckStatus::Failed, failures)],
            vec![],
        ));
        let last = out.lines().last().unwrap();
        assert!(!last.starts_with("… 1 more failures"), "{last}");
        if last.starts_with("… 1 more failure:") {
            assert!(last.ends_with("preci log r_8f2c test"));
            saw_one = true;
        }
    }
    assert!(saw_one, "never hit the singular case");
}

#[test]
fn human_render_snapshot() {
    let mut r = spec_report();
    r.checks[2].failures[0].detail = Some(
        "AssertionError: expected 401, received 200\n    at login (src/auth/login.test.ts:58:9)\n    at node_modules/vitest/dist/runner.js:1:1".into(),
    );
    let out = render_human(&r, false);
    assert!(!out.contains('\x1b'));
    assert!(!out.contains("node_modules"), "no stack traces:\n{out}");
    assert!(out.trim_end().lines().last().unwrap().contains("preci log"));
    insta::assert_snapshot!(out);
}

#[test]
fn human_render_colors_only_when_asked() {
    let r = spec_report();
    assert!(render_human(&r, true).contains("\x1b["));
    assert!(!render_human(&r, false).contains("\x1b["));
}

#[test]
fn human_next_command_prefers_new_failures() {
    let r = report(
        vec![
            check("a", CheckStatus::Failed, vec![base_fail("a", "old")]),
            check("b", CheckStatus::Failed, vec![new_fail("b", "fresh")]),
        ],
        vec![],
    );
    let out = render_human(&r, false);
    assert_eq!(out.lines().last().unwrap().trim(), "preci log r_8f2c b");
}

#[test]
fn human_render_pass_suggests_push() {
    let r = report(vec![check("test", CheckStatus::Passed, vec![])], vec![]);
    let out = render_human(&r, false);
    assert_eq!(out.lines().last().unwrap().trim(), "git push");
}

fn approved_flag(rule: GuardRule, file: &str, line: u32) -> GuardFlag {
    GuardFlag {
        rule,
        file: Some(file.into()),
        line: Some(line),
        message: "m".repeat(400),
    }
}

#[test]
fn approved_flags_render_first_as_rule_file_line() {
    let mut r = report(vec![check("test", CheckStatus::Passed, vec![])], vec![]);
    r.approved = vec![approved_flag(
        GuardRule::SkipMarkerAdded,
        "src/auth/login.test.ts",
        44,
    )];
    let out = render_agent(&r);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("preci ✓"), "{out}");
    assert_eq!(
        lines[1], "⚠ approved by human: skip-marker-added src/auth/login.test.ts:44",
        "{out}"
    );
    assert!(render_human(&r, false).contains("approved by human"));
}

#[test]
fn approved_flags_come_before_new_failures_and_fit_a_near_full_digest() {
    let failures: Vec<Failure> = (0..60)
        .map(|i| {
            failure(
                "test",
                CheckKind::Test,
                Some(&format!("suite {i} › does a thing number {i}")),
                Some((&format!("src/area{i}/thing{i}.test.ts"), 10 + i)),
                "expected 401, received 200 and a long explanation of why",
                Novelty::New,
            )
        })
        .collect();
    let mut r = report(
        vec![check("test", CheckStatus::Failed, failures)],
        vec![GuardFlag {
            rule: GuardRule::TestCountDrop,
            file: None,
            line: None,
            message: "test count 212 → 207 vs base".into(),
        }],
    );
    r.approved = (0..5)
        .map(|i| {
            approved_flag(
                GuardRule::ProtectedFileEdited,
                &format!("a/very/deep/folder/{i}/with/many/parts/.preci-config-file-{i}.yml"),
                i + 1,
            )
        })
        .collect();
    let out = render_agent(&r);
    assert!(
        out.chars().count() <= 1600,
        "{} chars:\n{out}",
        out.chars().count()
    );
    let first_failure = out.lines().position(|l| l.contains("✗ NEW")).unwrap();
    let last_approved = out
        .lines()
        .enumerate()
        .filter(|(_, l)| l.starts_with("⚠ approved by human"))
        .map(|(i, _)| i)
        .max()
        .unwrap();
    let guard = out.lines().position(|l| l.starts_with("⚠ guard")).unwrap();
    assert!(last_approved < guard && guard < first_failure, "{out}");
    assert!(out.contains("approved by human: +2 more"), "{out}");
    assert!(
        out.lines()
            .last()
            .unwrap()
            .ends_with("preci log r_8f2c test"),
        "{out}"
    );
}

#[test]
fn human_output_uses_the_singular_for_one_check() {
    let first = |r: &RunReport| render_human(r, false).lines().next().unwrap().to_string();
    let one = |status| report(vec![check("test", status, vec![])], vec![]);
    let red = first(&one(CheckStatus::Failed));
    assert!(red.starts_with("preci ✗ 1 of 1 check failed ("), "{red}");
    let green = first(&one(CheckStatus::Passed));
    assert!(green.starts_with("preci ✓ 1 check passed ("), "{green}");
    let mut two = one(CheckStatus::Passed);
    two.checks.push(check("lint", CheckStatus::Passed, vec![]));
    assert!(first(&two).starts_with("preci ✓ 2 checks passed ("));
}

#[test]
fn a_guard_line_names_its_file_once() {
    let mut r = report(vec![check("test", CheckStatus::Passed, vec![])], vec![]);
    // The guard's own messages already hold the path.
    r.guard = vec![
        GuardFlag {
            rule: GuardRule::TestFileDeleted,
            file: Some("src/util/slug.test.ts".into()),
            line: None,
            message: "test file src/util/slug.test.ts was deleted".into(),
        },
        GuardFlag {
            rule: GuardRule::SkipMarkerAdded,
            file: Some("src/a.test.ts".into()),
            line: Some(3),
            message: "src/a.test.ts:3 now skips a test".into(),
        },
    ];
    let agent = render_agent(&r);
    assert!(
        agent.contains(
            "⚠ guard: test file src/util/slug.test.ts was deleted; src/a.test.ts:3 now skips a test\n"
        ),
        "{agent}"
    );
    r.approved = r.guard.clone();
    let human = render_human(&r, false);
    assert_eq!(human.matches("src/util/slug.test.ts").count(), 2, "{human}");
    assert_eq!(human.matches("src/a.test.ts").count(), 2, "{human}");
}

#[test]
fn a_long_path_inside_a_guard_message_is_clipped() {
    let path = format!("{}deep/file.test.ts", "some-long-directory/".repeat(30));
    let mut r = report(vec![check("test", CheckStatus::Passed, vec![])], vec![]);
    r.guard = vec![GuardFlag {
        rule: GuardRule::TestFileDeleted,
        file: Some(path.clone()),
        line: None,
        message: format!("test file {path} was deleted"),
    }];
    let agent = render_agent(&r);
    assert!(agent.contains("/deep/file.test.ts was deleted"), "{agent}");
}

#[test]
fn a_change_to_the_checks_is_said_within_the_budget() {
    let said = "the merged checks from `main` were used, and the change counts once it is merged";
    let failures = (0..40).map(|n| {
        let id = format!("suite > a rather long name of test number {n}");
        let at = Some(("src/some/long/path/file.test.ts", n));
        let message = "expected 200, received 401";
        failure(
            "test",
            CheckKind::Test,
            Some(&id),
            at,
            message,
            Novelty::New,
        )
    });
    let failed = check("test", CheckStatus::Failed, failures.collect());
    for checks in [
        vec![check("test", CheckStatus::Passed, vec![])],
        vec![failed],
    ] {
        let mut r = report(checks, vec![]);
        r.checks_change = Some(said.into());
        let old = "the shared checks are the copy from 3 hours ago";
        let kept = "the shared `lint` ran, .preci.yml can't change it";
        r.checks_notes = vec![old.into(), kept.into()];
        let digest = render_agent(&r);
        assert!(digest.contains(old) && digest.contains(kept), "{digest}");
        assert!(digest.contains(said), "{digest}");
        assert!(digest.chars().count() <= 1600, "{digest}");
        assert!(render_human(&r, false).contains(said));
    }
}

#[test]
fn people_read_in_words_why_a_check_did_not_run() {
    let skipped = |name: &str, why| check(name, CheckStatus::Skipped(why), vec![]);
    let mut checks = vec![
        check("fmt", CheckStatus::Failed, vec![]),
        skipped("docs", SkipReason::RemoteOnly),
        skipped("test", SkipReason::DependencyFailed),
        skipped("web", SkipReason::PathsUnaffected),
        skipped("mac", SkipReason::OsMismatch),
    ];
    let text = render_human(&report(checks.clone(), vec![]), false);
    for line in [
        "- test  skipped, a check it needs did not pass",
        "- web  skipped, none of its `paths` changed",
        "- mac  skipped, it is for another operating system",
        "- 1 check runs only in hosted CI: docs",
    ] {
        assert!(text.lines().any(|l| l == line), "{line}: {text}");
    }

    // A long list of them would hide the failure.
    checks.extend(["a", "b", "c", "d"].map(|n| skipped(n, SkipReason::RemoteOnly)));
    let text = render_human(&report(checks, vec![]), false);
    let line = "- 5 checks run only in hosted CI: docs, a, b and 2 more";
    assert!(text.lines().any(|l| l == line), "{text}");
    assert_eq!(text.matches("hosted CI").count(), 1, "{text}");
}

/// The line about checks that `paths` left out takes only room that nothing else wants.
#[test]
fn the_note_about_paths_never_costs_a_failure() {
    let left_out = |reason| check("web", CheckStatus::Skipped(reason), vec![]);
    let (mut shown, mut dropped) = (false, false);
    for n in 0..80 {
        // The same header both times, and only one of the two has the note.
        let render = |reason| {
            let failures = (0..n)
                .map(|i| new_fail("test", &format!("case {i}")))
                .collect();
            let failing = check("test", CheckStatus::Failed, failures);
            render_agent(&report(vec![failing, left_out(reason)], vec![]))
        };
        let with = render(SkipReason::PathsUnaffected);
        let without = render(SkipReason::Condition);
        assert!(with.chars().count() <= preci_digest::MAX_CHARS, "{with}");
        let rest: Vec<&str> = with.lines().filter(|l| !l.contains("left out")).collect();
        assert_eq!(rest.join("\n"), without, "{n} failures: {with}");
        match with.contains("1 check left out: its `paths` didn't change") {
            true => shown = true,
            false => dropped = true,
        }
    }
    assert!(shown && dropped, "shown {shown}, dropped {dropped}");
}

/// The same for the line about what `--all` and `--only` skipped.
#[test]
fn the_line_about_skipped_checks_never_costs_a_failure() {
    let (mut shown, mut dropped) = (false, false);
    for n in 0..80 {
        let render = |chosen| {
            let failures = (0..n)
                .map(|i| new_fail("test", &format!("case {i}")))
                .collect();
            let failing = check("test", CheckStatus::Failed, failures);
            let skipped = CheckStatus::Skipped(SkipReason::Condition);
            let mut report = report(vec![failing, check("web", skipped, vec![])], vec![]);
            report.checks_chosen = chosen;
            render_agent(&report)
        };
        let with = render(preci_core::report::Chosen::All);
        let without = render(preci_core::report::Chosen::Changed);
        assert!(with.chars().count() <= preci_digest::MAX_CHARS, "{with}");
        let rest: Vec<&str> = with
            .lines()
            .filter(|l| !l.starts_with("skipped:"))
            .collect();
        assert_eq!(rest.join("\n"), without, "{n} failures: {with}");
        match with.contains("skipped: web (its `when` is false)") {
            true => shown = true,
            false => dropped = true,
        }
    }
    assert!(shown && dropped, "shown {shown}, dropped {dropped}");
}
