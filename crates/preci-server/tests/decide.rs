//! The rules for `preci/verified`, on facts made by hand.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, Platform, RunPredicate, RunResult, RunStatement,
};
use preci_core::config::{Os, parse_config};
use preci_core::policy::{Effective, PolicySet, Stage, effective};
use preci_core::repo_name::RepoName;
use preci_core::report::{Compliance, GuardFlag, GuardRule};
use preci_server::decide::proof::{Evidence, Needs};
use preci_server::decide::{
    Decision, Facts, HostedRun, covered, decide, needs_owner, ran_elsewhere, spot_rate,
    vouched_for, workflow_of,
};
use preci_server::evaluate;
use preci_server::forge::Kind;
use preci_server::github::WorkflowJob;
use preci_server::hosts::HostRun;
use preci_server::intake::Accepted;
use preci_server::savings::RanWhy;
use proptest::prelude::*;

const NOW: i64 = 1_800_000_000;
const TREE: &str = "3333333333333333333333333333333333333333";

/// `test` stands in for a Linux and a Windows leg, `lint` for a Linux job.
const TWO_LEGS: &str = r#"
version: 1
checks:
  test: { run: [npm, test], kind: test, replaces: [ci.yml/test] }
  lint: { run: [npm, run, lint], required: false, replaces: [lint.yml/lint] }
hosted:
  - { id: ci.yml/test, leg: ubuntu-latest, name: test (ubuntu-latest), os: linux }
  - { id: ci.yml/test, leg: windows-latest, name: test (windows-latest), os: windows }
  - { id: lint.yml/lint, name: lint, os: linux }
"#;

/// One required check that covers the only hosted job.
const ONE_JOB: &str = r#"
version: 1
checks:
  test: { run: [npm, test], replaces: [ci.yml/test] }
hosted:
  - { id: ci.yml/test, name: test, os: linux }
"#;

fn policy(yaml: &str) -> Effective {
    let files = BTreeMap::from([("org.yml".to_string(), "name: acme\nstage: enforce\n".into())]);
    let set = PolicySet::from_files(&files).unwrap();
    let repo = RepoName::parse("acme/app").unwrap();
    effective(&set, &repo, &parse_config(yaml).unwrap()).unwrap()
}

fn outcome(name: &str, status: Outcome, required: bool) -> CheckOutcome {
    CheckOutcome {
        name: name.into(),
        status,
        required,
        duration_ms: 10,
        eval: None,
        quarantined: vec![],
        toolchain: None,
    }
}

const FORK_POINT: &str = "2222222222222222222222222222222222222222";

/// A good result from a Linux machine: every check passed.
fn accepted(policy: &Effective) -> Accepted {
    let checks = policy.config.checks.iter();
    Accepted {
        id: 1,
        device_id: "dev_1".into(),
        received_at: NOW,
        statement: RunStatement {
            repo: "github.com/acme/app".into(),
            commit: "1111111111111111111111111111111111111111".into(),
            predicate: RunPredicate {
                nonce: "0".repeat(64),
                device_id: "dev_1".into(),
                base_commit: FORK_POINT.into(),
                tree: TREE.into(),
                config_hash: policy.hash(),
                config_format: CONFIG_FORMAT,
                bundle_version: 7,
                compliance: Compliance::Compliant,
                result: RunResult::Passed,
                checks: checks
                    .map(|(name, def)| outcome(name, Outcome::Passed, def.required))
                    .collect(),
                guard: vec![],
                platform: Platform {
                    os: Os::Linux,
                    arch: "x86_64".into(),
                    toolchain: BTreeMap::new(),
                },
                agent: None,
                preci_version: "0.2.0".into(),
                started_at: NOW,
                finished_at: NOW,
                host_runs: vec![],
            },
        },
    }
}

/// A commit first seen a minute ago, with a good result under `yaml`.
fn facts(yaml: &str) -> Facts {
    let policy = policy(yaml);
    Facts {
        forge: Kind::Github,
        head: "1111111111111111111111111111111111111111".into(),
        now: NOW,
        first_seen: NOW - 60,
        stage: Stage::Enforce,
        fallback_after: 900,
        expected_hash: policy.hash(),
        tree: Some(TREE.into()),
        fork_point: FORK_POINT.into(),
        passed_from: None,
        attestation: Some(accepted(&policy)),
        evidence: Evidence::none(RepoName::parse("acme/app").unwrap()),
        policy,
        runs: vec![],
        changed_workflows: BTreeSet::new(),
        changed_includes: BTreeSet::new(),
        hidden_workflows: BTreeMap::new(),
        behind: None,
        outdated: BTreeSet::new(),
        found: vec![],
        no_owners: false,
        overridden: false,
        approval_missing: "Ask @owner.".into(),
        from_fork: false,
        spot: false,
        device_active: true,
        changes_config: false,
    }
}

/// The same commit with no result, after the window closed.
fn unsubmitted(yaml: &str) -> Facts {
    Facts {
        attestation: None,
        first_seen: NOW - 900,
        ..facts(yaml)
    }
}

fn run(f: &mut Facts) -> &mut RunPredicate {
    &mut f.attestation.as_mut().unwrap().statement.predicate
}

fn set(f: &mut Facts, check: &str, status: Outcome) {
    let checks = &mut run(f).checks;
    checks.iter_mut().find(|c| c.name == check).unwrap().status = status;
}

/// Finished runs of every hosted leg, all ending as `conclusion`.
fn hosted(f: &Facts, why: RanWhy, conclusion: &str) -> Vec<HostedRun> {
    let files: BTreeSet<&str> = f.policy.config.hosted.iter().map(workflow_of).collect();
    files
        .into_iter()
        .map(|file| {
            let legs = f.policy.config.hosted.iter();
            let legs: Vec<_> = legs.filter(|l| workflow_of(l) == file).cloned().collect();
            HostedRun {
                run_id: Some(77),
                workflow: file.into(),
                jobs: legs
                    .iter()
                    .map(|l| job(&l.name, Some(conclusion)))
                    .collect(),
                legs,
                why,
                finished: true,
            }
        })
        .collect()
}

fn job(name: &str, conclusion: Option<&str>) -> WorkflowJob {
    WorkflowJob {
        name: name.into(),
        conclusion: conclusion.map(Into::into),
        started_at: Some(NOW - 100),
        completed_at: Some(NOW),
    }
}

#[track_caller]
fn failure(f: &Facts) -> (String, String) {
    match decide(f) {
        Decision::Failure { why, next } => (why, next),
        other => panic!("expected a failure: {other:?}"),
    }
}

#[track_caller]
fn action(f: &Facts) -> (String, String) {
    match decide(f) {
        Decision::ActionRequired { why, next } => (why, next),
        other => panic!("expected action_required: {other:?}"),
    }
}

#[track_caller]
fn success(f: &Facts) -> String {
    match decide(f) {
        Decision::Success { summary } => summary,
        other => panic!("expected success: {other:?}"),
    }
}

/// The names of the legs to start, with the reason.
#[track_caller]
fn started(f: &Facts) -> Vec<(String, RanWhy)> {
    match decide(f) {
        Decision::Waiting { dispatch, .. } => {
            dispatch.into_iter().map(|(l, why)| (l.name, why)).collect()
        }
        other => panic!("expected to wait: {other:?}"),
    }
}

// ---- submissions ------------------------------------------------------------

#[test]
fn verified_pass_posts_success() {
    let summary = success(&facts(ONE_JOB));
    assert!(summary.contains("(Linux): test."), "{summary}");
    assert!(
        summary.contains("Hosted jobs that didn't have to run: test."),
        "{summary}"
    );
    assert!(
        summary
            .ends_with("This shows who claimed which result. It doesn't prove the run was honest.")
    );
}

#[test]
fn the_decision_words_are_fixed() {
    let text = String::new;
    let (why, next) = (text(), text());
    let words = [
        Decision::Waiting {
            why: text(),
            dispatch: vec![],
        }
        .word(),
        Decision::Success { summary: text() }.word(),
        Decision::Failure {
            why: text(),
            next: text(),
        }
        .word(),
        Decision::ActionRequired { why, next }.word(),
    ];
    assert_eq!(words, ["waiting", "success", "failure", "action_required"]);
}

#[test]
fn failing_required_check_is_failure() {
    for status in [Outcome::Failed, Outcome::TimedOut] {
        // The signer says PASSED all the same: the server judges the checks itself.
        let mut f = facts(ONE_JOB);
        set(&mut f, "test", status);
        let (why, next) = failure(&f);
        assert!(why.contains("test"), "{why}");
        assert_eq!(next, "preci verify");
    }
    let mut f = facts(ONE_JOB);
    run(&mut f).result = RunResult::Failed;
    failure(&f);
}

#[test]
fn a_required_check_left_out_is_a_failure() {
    let mut f = facts(TWO_LEGS);
    run(&mut f).checks.retain(|c| c.name != "test");
    assert!(failure(&f).0.contains("test"));
    // Hosted CI doesn't make up for it.
    f.runs = hosted(&f, RanWhy::Uncovered, "success");
    failure(&f);
    run(&mut f).checks.clear();
    failure(&f);
}

/// `yaml` verified on a Mac, which skips the required Linux check `test`.
fn on_a_mac(yaml: &str) -> Facts {
    let yaml = yaml.replace("run: [npm, test]", "run: [npm, test], os: [linux]");
    let mut f = facts(&yaml);
    run(&mut f).platform.os = Os::Macos;
    set(&mut f, "test", Outcome::Skipped);
    f
}

#[test]
fn a_check_this_machine_cannot_run_needs_its_hosted_job() {
    let mut f = on_a_mac(ONE_JOB);
    assert_eq!(started(&f), [("test".into(), RanWhy::Uncovered)]);
    f.runs = hosted(&f, RanWhy::Uncovered, "success");
    let summary = success(&f);
    assert!(summary.contains("Passed on hosted CI: test."), "{summary}");
    assert!(!summary.contains("developer's machine"), "{summary}");
    let (none, _) = covered(&f);
    assert!(none.is_empty(), "nothing was saved");
    f.runs = hosted(&f, RanWhy::Uncovered, "failure");
    failure(&f);
}

#[test]
fn a_check_no_hosted_job_stands_in_for_stays_unproven() {
    let mut f =
        on_a_mac("version: 1\nchecks:\n  test: { run: [npm, test] }\n  lint: { run: [lint] }\n");
    for first_seen in [NOW, NOW - 100_000] {
        f.first_seen = first_seen;
        let (why, next) = action(&f);
        assert!(why.contains("test (runs on Linux)"), "{why}");
        assert_eq!(next, "preci verify");
    }
}

#[test]
fn a_skipped_required_check_is_not_a_pass() {
    let without_job =
        "version: 1\nchecks:\n  test: { run: [npm, test] }\n  lint: { run: [lint] }\n";
    let mut f = facts(without_job);
    set(&mut f, "lint", Outcome::Skipped);
    let (why, _) = action(&f);
    assert!(why.contains("lint") && !why.contains("test"), "{why}");
}

#[test]
fn a_required_check_listed_as_optional_still_counts() {
    let mut f = facts("version: 1\nchecks:\n  test: { run: [npm, test] }\n");
    run(&mut f).checks = vec![outcome("test", Outcome::Skipped, false)];
    action(&f);
}

#[test]
fn unknown_or_repeated_checks_are_a_failure() {
    let mut f = facts(ONE_JOB);
    run(&mut f)
        .checks
        .push(outcome("extra", Outcome::Passed, true));
    assert!(failure(&f).0.contains("extra"));
    let mut f = facts(ONE_JOB);
    run(&mut f)
        .checks
        .push(outcome("test", Outcome::Passed, true));
    failure(&f);
}

#[test]
fn modified_is_failure() {
    let mut f = facts(ONE_JOB);
    run(&mut f).compliance = Compliance::Modified;
    assert_eq!(failure(&f).1, "preci verify");
    f.changes_config = true;
    assert_eq!(failure(&f).1, "preci verify --approved");
}

#[test]
fn only_compliant_counts() {
    for compliance in [Compliance::Stale, Compliance::Unknown] {
        let mut f = facts(ONE_JOB);
        run(&mut f).compliance = compliance;
        failure(&f);
    }
}

#[test]
fn wrong_tree_is_failure() {
    let mut f = facts(ONE_JOB);
    run(&mut f).tree = "4".repeat(40);
    failure(&f);
    // Two unknown trees don't match.
    f.tree = Some(String::new());
    run(&mut f).tree.clear();
    failure(&f);
}

#[test]
fn wrong_hash_is_failure() {
    let mut f = facts(ONE_JOB);
    run(&mut f).config_hash = "abc".into();
    failure(&f);
    f.expected_hash.clear();
    run(&mut f).config_hash.clear();
    failure(&f);
}

#[test]
fn inactive_device_is_failure() {
    let mut f = facts(ONE_JOB);
    f.device_active = false;
    assert!(failure(&f).0.contains("suspended or revoked"));
}

#[test]
fn failed_submission_never_falls_back() {
    let mut f = facts(ONE_JOB);
    f.first_seen = NOW - 100_000;
    f.runs = hosted(&f, RanWhy::Fallback, "success");
    success(&f);
    set(&mut f, "test", Outcome::Failed);
    failure(&f);
}

#[test]
fn optional_check_failure_is_failure() {
    let mut f = facts(TWO_LEGS);
    set(&mut f, "lint", Outcome::Failed);
    assert!(failure(&f).0.contains("lint"));
}

// ---- owners -----------------------------------------------------------------

fn flag(file: Option<&str>) -> GuardFlag {
    GuardFlag {
        rule: GuardRule::SkipMarkerAdded,
        file: file.map(Into::into),
        line: None,
        message: String::new(),
    }
}

#[test]
fn guard_flag_needs_owner() {
    for extra in ["", "guard: warn\n"] {
        let mut f = facts(&format!("{ONE_JOB}{extra}"));
        run(&mut f).guard = vec![flag(Some("src/a.test.ts")), flag(Some("src/a.test.ts"))];
        let (why, next) = action(&f);
        assert!(why.contains("src/a.test.ts."), "{why}");
        assert!(why.ends_with(" Ask @owner."), "{why}");
        assert_eq!(next, "gh pr edit --add-label preci-override");
        assert_eq!(needs_owner(&f), ["src/a.test.ts"]);
        f.overridden = true;
        assert!(success(&f).contains("Approved by a code owner: src/a.test.ts."));
    }
}

#[test]
fn a_flag_without_a_file_needs_the_owner_of_the_checks() {
    let mut f = facts(ONE_JOB);
    run(&mut f).guard = vec![flag(None)];
    assert!(action(&f).0.contains("fewer tests"));
    assert_eq!(needs_owner(&f), [".preci.yml"]);
}

#[test]
fn override_does_not_rescue_a_failing_check() {
    let mut f = facts(ONE_JOB);
    f.overridden = true;
    set(&mut f, "test", Outcome::Failed);
    failure(&f);
    let mut f = unsubmitted(ONE_JOB);
    f.overridden = true;
    f.runs = hosted(&f, RanWhy::Fallback, "failure");
    failure(&f);
}

#[test]
fn changed_workflow_needs_owner() {
    let mut f = unsubmitted(TWO_LEGS);
    f.changed_workflows.insert("ci.yml".into());
    // Also when the changed workflow has passed already.
    for runs in [vec![], hosted(&f, RanWhy::Fallback, "success")] {
        f.runs = runs;
        assert!(action(&f).0.contains("ci.yml"));
        assert_eq!(needs_owner(&f), [".github/workflows/ci.yml"]);
    }
    f.overridden = true;
    success(&f);
    // Nothing on GitHub is needed, so the change doesn't matter here.
    let mut f = facts(ONE_JOB);
    f.changed_workflows.insert("ci.yml".into());
    assert!(needs_owner(&f).is_empty());
    success(&f);
}

// ---- hosted jobs ------------------------------------------------------------

#[test]
fn waits_until_the_window_closes() {
    let mut f = unsubmitted(ONE_JOB);
    f.first_seen = NOW - 899;
    assert!(started(&f).is_empty());
    f.first_seen = NOW - 900;
    assert_eq!(started(&f), [("test".into(), RanWhy::Fallback)]);
}

fn with_conclusion(conclusion: &str) -> Facts {
    let mut f = unsubmitted(ONE_JOB);
    f.runs = hosted(&f, RanWhy::Fallback, conclusion);
    f
}

/// What savings hear about the commit: the covered jobs and why each other one ran.
fn saved(f: &Facts) -> Option<(usize, Vec<RanWhy>)> {
    let outcome = evaluate::outcome(f, &decide(f))?;
    let ran = outcome.ran.iter().map(|ran| ran.why).collect();
    Some((outcome.covered.len(), ran))
}

#[test]
fn savings_hear_of_a_commit_once_nothing_can_run_any_more() {
    let mut f = facts(ONE_JOB);
    assert_eq!(saved(&f), Some((1, vec![])));
    // A spot check that isn't started, runs, and is done.
    f.spot = true;
    assert_eq!(saved(&f), None);
    f.runs = hosted(&f, RanWhy::SpotCheck, "success");
    f.runs[0].finished = false;
    assert_eq!(saved(&f), None);
    f.runs[0].finished = true;
    assert_eq!(saved(&f), Some((1, vec![RanWhy::SpotCheck])));
}

#[test]
fn a_result_that_does_not_count_saves_nothing() {
    let mut f = facts(ONE_JOB);
    f.device_active = false;
    assert_eq!(saved(&f), Some((0, vec![])));
    // A job that still runs can change the count, although the decision is final.
    f.runs = hosted(&f, RanWhy::Uncovered, "success");
    f.runs[0].finished = false;
    assert_eq!(saved(&f), None);
    // Stage `report` counts failed commits too, but not on the word of a bad result.
    let mut f = facts(ONE_JOB);
    f.stage = Stage::Report;
    assert_eq!(saved(&f), Some((1, vec![])));
    f.device_active = false;
    assert_eq!(saved(&f), Some((0, vec![])));
    let mut f = facts(ONE_JOB);
    f.runs = hosted(&f, RanWhy::Uncovered, "failure");
    assert_eq!(saved(&f), Some((0, vec![RanWhy::Uncovered])));
    // Waiting for hosted CI, and passed there.
    let mut f = unsubmitted(ONE_JOB);
    assert_eq!(saved(&f), None);
    f.runs = hosted(&f, RanWhy::Fallback, "success");
    assert_eq!(saved(&f), Some((0, vec![RanWhy::Fallback])));
}

#[test]
fn hosted_pass_is_enough_without_a_submission() {
    let summary = success(&with_conclusion("success"));
    assert!(
        summary.starts_with("Passed on hosted CI: test.\n"),
        "{summary}"
    );
    // Hosted CI doesn't look for what the guard finds in a test's content.
    assert!(summary.contains("Without a local result"), "{summary}");
}

#[test]
fn hosted_failure_names_the_run() {
    let (why, next) = failure(&with_conclusion("failure"));
    assert_eq!(why, "The hosted job test failed.");
    assert_eq!(next, "gh run view 77 --log-failed");
}

#[test]
fn skipped_job_is_not_a_pass() {
    failure(&with_conclusion("skipped"));
}

#[test]
fn neutral_job_is_not_a_pass() {
    failure(&with_conclusion("neutral"));
}

#[test]
fn cancelled_job_is_not_a_pass() {
    failure(&with_conclusion("cancelled"));
}

#[test]
fn missing_leg_is_not_a_pass() {
    let mut f = unsubmitted(TWO_LEGS);
    f.runs = hosted(&f, RanWhy::Fallback, "success");
    success(&f);
    f.runs[0].jobs.pop();
    let (why, next) = failure(&f);
    assert!(why.contains("test (windows-latest)"), "{why}");
    assert_eq!(next, "preci policy workflows");
    // A job without a conclusion, and two jobs of one name of which one failed.
    f.runs[0].jobs.push(job("test (windows-latest)", None));
    failure(&f);
    f.runs[0].jobs.pop();
    f.runs[0]
        .jobs
        .push(job("test (windows-latest)", Some("success")));
    f.runs[0]
        .jobs
        .push(job("test (windows-latest)", Some("failure")));
    failure(&f);
}

#[test]
fn a_running_job_is_waited_for() {
    let mut f = with_conclusion("success");
    f.runs[0].finished = false;
    assert!(started(&f).is_empty(), "it isn't started twice");
}

#[test]
fn uncovered_leg_is_dispatched() {
    let mut f = facts(TWO_LEGS);
    run(&mut f).platform.os = Os::Windows;
    let names = |names: &[&str]| -> Vec<(String, RanWhy)> {
        let names = names.iter();
        names.map(|n| (n.to_string(), RanWhy::Uncovered)).collect()
    };
    assert_eq!(started(&f), names(&["test (ubuntu-latest)", "lint"]));
    run(&mut f).platform.os = Os::Linux;
    assert_eq!(started(&f), names(&["test (windows-latest)"]));
}

#[test]
fn a_guard_that_looked_from_another_commit_proves_nothing() {
    for base in ["3333333333333333333333333333333333333333", ""] {
        let mut f = facts(ONE_JOB);
        success(&f);
        run(&mut f).base_commit = base.into();
        let (why, next) = action(&f);
        assert!(why.contains("2222222"), "{why}");
        assert_eq!(next, "preci verify");
        // An owner approves what the guard found, and it didn't look.
        f.overridden = true;
        action(&f);
    }
}

#[test]
fn a_job_with_two_claimers_needs_both() {
    let yaml = r#"
version: 1
checks:
  unit: { run: [npm, test], replaces: [ci.yml/test] }
  slow: { run: [npm, run, slow], required: false, replaces: [ci.yml/test] }
hosted:
  - { id: ci.yml/test, name: test, os: linux }
"#;
    let mut f = facts(yaml);
    success(&f);
    set(&mut f, "slow", Outcome::Skipped);
    assert_eq!(started(&f), [("test".into(), RanWhy::Uncovered)]);
}

#[test]
fn toolchain_22_matches_22_14_not_220() {
    let yaml = ONE_JOB.replace("os: linux", "os: linux, toolchain: { node: \"22\" }");
    let mut f = facts(&yaml);
    let mut is_covered = |found: Option<&str>| {
        fn versions(v: &str) -> BTreeMap<String, String> {
            BTreeMap::from([("node".to_string(), v.to_string())])
        }
        // The version at the top of the repo doesn't count.
        run(&mut f).platform.toolchain = versions("22.14.0");
        for check in &mut run(&mut f).checks {
            check.toolchain = found.map(versions);
        }
        covered(&f).1.is_empty()
    };
    assert!(is_covered(Some("22.14.0")));
    assert!(is_covered(Some("v22.14.0")));
    assert!(is_covered(Some("22")));
    assert!(!is_covered(Some("220.1.0")));
    assert!(!is_covered(Some("2")));
    assert!(!is_covered(Some("20.22.0")));
    assert!(!is_covered(None), "an unknown version covers nothing");
}

#[test]
fn every_claimer_needs_the_versions_of_the_job() {
    let yaml = r#"
version: 1
checks:
  unit: { run: [npm, test], replaces: [ci.yml/test] }
  slow: { run: [npm, run, slow], replaces: [ci.yml/test] }
hosted:
  - { id: ci.yml/test, name: test, os: linux, toolchain: { node: "22" } }
"#;
    let mut f = facts(yaml);
    for (slow, covers) in [("22.1.0", true), ("18.0.0", false)] {
        for check in &mut run(&mut f).checks {
            let version = if check.name == "slow" { slow } else { "22.1.0" };
            check.toolchain = Some(BTreeMap::from([("node".into(), version.into())]));
        }
        let (covered, _) = covered(&f);
        assert_eq!(!covered.is_empty(), covers, "{slow}");
    }
}

#[test]
fn a_local_pass_does_not_outweigh_a_failed_hosted_job() {
    let mut f = facts(ONE_JOB);
    f.runs = hosted(&f, RanWhy::Fallback, "failure");
    failure(&f);
    // A cancelled run says nothing about the code.
    f.runs = hosted(&f, RanWhy::Fallback, "cancelled");
    success(&f);
}

#[test]
fn a_spot_check_needs_every_leg() {
    let mut f = facts(TWO_LEGS);
    f.spot = true;
    let mut legs = started(&f);
    legs.sort_by(|a, b| a.0.cmp(&b.0));
    let expected = [
        ("lint".to_string(), RanWhy::SpotCheck),
        ("test (ubuntu-latest)".into(), RanWhy::SpotCheck),
        ("test (windows-latest)".into(), RanWhy::Uncovered),
    ];
    assert_eq!(legs, expected);
}

#[test]
fn required_check_without_hosted_job_needs_verify() {
    let yaml = format!(
        "{}  - {{ id: ci.yml/other, name: other, os: linux }}\n",
        ONE_JOB.replace("hosted:", "  secrets: { run: [scan] }\nhosted:")
    );
    let mut f = unsubmitted(&yaml);
    f.runs = hosted(&f, RanWhy::Fallback, "success");
    let (why, next) = action(&f);
    assert!(why.contains("secrets") && !why.contains("test"), "{why}");
    assert_eq!(next, "preci verify");
    f.changes_config = true;
    assert_eq!(action(&f).1, "preci verify --approved");
}

#[test]
fn fork_is_action_required() {
    let mut f = unsubmitted(ONE_JOB);
    f.from_fork = true;
    assert!(action(&f).0.contains("fork"));
    // Someone verified it, and every job is covered.
    let mut f = facts(ONE_JOB);
    f.from_fork = true;
    success(&f);
}

/// Also on GitLab, where nothing can be posted on a fork's commit to show it.
#[test]
fn a_picked_fork_needs_an_owner_on_every_forge() {
    for forge in [Kind::Github, Kind::Gitlab, Kind::Bitbucket] {
        let mut f = facts(ONE_JOB);
        (f.forge, f.from_fork, f.spot) = (forge, true, true);
        assert!(
            action(&f).0.contains("picked for a spot check"),
            "{forge:?}"
        );
        f.overridden = true;
        success(&f);
    }
}

#[test]
fn nothing_checked_is_not_verified() {
    action(&unsubmitted("version: 1"));
    action(&facts("version: 1"));
}

#[test]
fn shadow_runs_count_only_in_report() {
    let mut f = unsubmitted(ONE_JOB);
    f.runs = hosted(&f, RanWhy::Shadow, "success");
    assert_eq!(started(&f), [("test".into(), RanWhy::Fallback)]);
    f.stage = Stage::Report;
    success(&f);
    f.runs.clear();
    assert!(started(&f).is_empty(), "report starts nothing");
}

#[test]
fn spot_rates() {
    assert_eq!(spot_rate(10, 10, false), 10);
    assert_eq!(spot_rate(10, 10, true), 20);
    assert_eq!(spot_rate(10, 9, false), 30);
    assert_eq!(spot_rate(10, 0, true), 30);
    assert_eq!(spot_rate(50, 0, true), 50);
    assert_eq!(spot_rate(0, 0, true), 0, "0 turns it off");
}

// ---- every path to success --------------------------------------------------

fn any_outcome() -> impl Strategy<Value = Outcome> {
    prop_oneof![
        6 => Just(Outcome::Passed),
        1 => Just(Outcome::Failed),
        1 => Just(Outcome::TimedOut),
        2 => Just(Outcome::Skipped),
    ]
}

fn any_conclusion() -> impl Strategy<Value = Option<&'static str>> {
    prop_oneof![
        6 => Just(Some("success")),
        1 => Just(Some("failure")),
        1 => Just(Some("skipped")),
        1 => Just(Some("neutral")),
        1 => Just(Some("cancelled")),
        1 => Just(None),
    ]
}

/// Mostly true, so that success is common enough to be tested.
fn mostly() -> impl Strategy<Value = bool> {
    prop::bool::weighted(0.9)
}

prop_compose! {
    fn any_facts()(
        submitted in prop::bool::weighted(0.6),
        outcomes in (any_outcome(), any_outcome(), any_outcome()),
        listed in (mostly(), mostly(), mostly()),
        good in (mostly(), mostly(), mostly(), mostly(), mostly()),
        os in prop_oneof![Just(Os::Linux), Just(Os::Windows)],
        flagged in prop::bool::weighted(0.2),
        ran in prop::collection::vec((mostly(), mostly(), any_conclusion(), any::<bool>()), 3),
        shadow in prop::bool::weighted(0.1),
        switches in (any::<bool>(), prop::bool::weighted(0.1), prop::bool::weighted(0.2)),
        changed in prop::bool::weighted(0.2),
        late in any::<bool>(),
    ) -> Facts {
        // Parsed once: that is most of the time a case takes.
        static GOOD: OnceLock<Facts> = OnceLock::new();
        let good_facts = GOOD.get_or_init(|| {
            facts(&TWO_LEGS.replace("hosted:", "  build: { run: [make] }\nhosted:"))
        });
        let mut f = good_facts.clone();
        let p = run(&mut f);
        let statuses = [outcomes.0, outcomes.1, outcomes.2];
        let kept = [listed.0, listed.1, listed.2];
        for (check, status) in p.checks.iter_mut().zip(statuses) {
            check.status = status;
        }
        let mut keep = kept.iter();
        p.checks.retain(|_| *keep.next().unwrap());
        if !good.0 { p.tree = "x".into(); }
        if !good.1 { p.config_hash = "x".into(); }
        if !good.2 { p.compliance = if late { Compliance::Modified } else { Compliance::Unknown }; }
        if !good.3 { p.result = RunResult::Failed; }
        p.platform.os = os;
        if flagged { p.guard = vec![flag(Some("a.test.ts"))]; }
        f.device_active = good.4;
        let legs = f.policy.config.hosted.clone();
        for (leg, (started, finished, conclusion, _)) in legs.into_iter().zip(ran) {
            if started {
                f.runs.push(HostedRun {
                    run_id: Some(1),
                    workflow: workflow_of(&leg).into(),
                    jobs: vec![job(&leg.name, conclusion)],
                    legs: vec![leg],
                    why: if shadow { RanWhy::Shadow } else { RanWhy::Fallback },
                    finished,
                });
            }
        }
        f.overridden = switches.0;
        f.from_fork = switches.1;
        f.spot = switches.2;
        if changed { f.changed_workflows.insert("ci.yml".into()); }
        if late { f.first_seen = NOW - 5000; }
        if !submitted { f.attestation = None; }
        f
    }
}

/// Written without the code's own helpers: what success has to rest on.
fn proof_is_missing(f: &Facts) -> Option<String> {
    let run = f.attestation.as_ref().map(|a| &a.statement.predicate);
    if let Some(run) = run {
        let sound = f.device_active
            && Some(&run.tree) == f.tree.as_ref()
            && run.config_hash == f.expected_hash
            && run.compliance == Compliance::Compliant
            && run.result == RunResult::Passed
            && ["test", "build"]
                .iter()
                .all(|n| run.checks.iter().any(|c| c.name == *n))
            && !run
                .checks
                .iter()
                .any(|c| matches!(c.status, Outcome::Failed | Outcome::TimedOut));
        if !sound {
            return Some("a submission that can't count".into());
        }
        if !run.guard.is_empty() && !f.overridden {
            return Some("a guard flag nobody approved".into());
        }
    }
    let locally = |check: &str| {
        run.is_some_and(|run| {
            run.checks
                .iter()
                .any(|c| c.name == check && c.status == Outcome::Passed)
        })
    };
    let on_github = |name: &str| {
        f.runs.iter().any(|r| {
            r.finished
                && r.why != RanWhy::Shadow
                && (f.overridden || !f.changed_workflows.contains(&r.workflow))
                && r.jobs
                    .iter()
                    .any(|j| j.name == name && j.conclusion.as_deref() == Some("success"))
        })
    };
    for leg in &f.policy.config.hosted {
        let check = if leg.id == "ci.yml/test" {
            "test"
        } else {
            "lint"
        };
        let same_os = run.is_some_and(|run| run.platform.os == leg.os);
        // Hosted CI can't start for a fork, so its spot check is an owner's look at it.
        let looked_at = f.from_fork && f.overridden;
        let locally = (!f.spot || looked_at) && same_os && locally(check);
        if !locally && !on_github(&leg.name) {
            return Some(format!("the leg {}", leg.name));
        }
    }
    let both = on_github("test (ubuntu-latest)") && on_github("test (windows-latest)");
    if !locally("test") && !both {
        return Some("the check test".into());
    }
    (!locally("build")).then(|| "the check build".into())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]
    #[test]
    fn success_needs_proof_for_everything(f in any_facts()) {
        if let Decision::Success { .. } = decide(&f) {
            prop_assert_eq!(proof_is_missing(&f), None);
        }
    }
}

#[test]
fn the_property_test_reaches_success() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let passed = (0..2000)
        .filter(|_| {
            let f = any_facts().new_tree(&mut runner).unwrap().current();
            matches!(decide(&f), Decision::Success { .. })
        })
        .count();
    assert!(passed > 20, "only {passed} of 2000 random commits passed");
}

// ---- build hosts and conditions ---------------------------------------------

/// A Windows laptop, a Linux build host, and a check that this change doesn't need.
const PLACES: &str = r#"
version: 1
org: { server: "https://preci.example.com", bundle_keys: ["ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="] }
checks:
  test: { run: [npm, test], replaces: [ci.yml/test] }
  heavy: { run: [make], where: host, replaces: [heavy.yml/heavy] }
  ml: { run: [ml], when: "branch == 'ml'", replaces: [ml.yml/ml] }
hosted:
  - { id: ci.yml/test, name: test, os: windows }
  - { id: heavy.yml/heavy, name: heavy, os: linux }
  - { id: ml.yml/ml, name: ml, os: macos }
"#;

fn places() -> Facts {
    let mut f = facts(PLACES);
    run(&mut f).platform.os = Os::Windows;
    set(&mut f, "ml", Outcome::Skipped);
    let mut statement = accepted(&f.policy).statement;
    statement.predicate.device_id = "dev_host".into();
    statement.predicate.checks.retain(|c| c.name == "heavy");
    f.evidence.host_runs = vec![HostRun {
        device_id: "dev_host".into(),
        name: "builder-1".into(),
        labels: vec![],
        statement,
    }];
    f.evidence.needs = Arc::new(Needs::from([("ml".into(), None)]));
    f
}

fn legs(legs: &[preci_core::config::HostedJob]) -> Vec<&str> {
    legs.iter().map(|leg| leg.name.as_str()).collect()
}

#[test]
fn each_hosted_job_is_covered_by_the_machine_that_ran_its_check() {
    let mut f = places();
    assert_eq!(legs(&covered(&f).0), ["test", "heavy", "ml"]);
    let summary = success(&f);
    assert!(summary.contains("machine (Windows): test."), "{summary}");
    assert!(
        summary.contains("heavy ran on the build host builder-1"),
        "{summary}"
    );
    // The laptop's system says nothing about the host.
    f.evidence.host_runs[0].statement.predicate.platform.os = Os::Windows;
    assert_eq!(legs(&covered(&f).0), ["test", "ml"]);
    assert_eq!(started(&f), [("heavy".into(), RanWhy::Uncovered)]);
}

/// The developer wrote the code that the host ran, so they could get a host suspended.
#[test]
fn a_spot_check_blames_the_laptop_only_for_what_it_ran() {
    let f = places();
    assert_eq!(legs(&vouched_for(&f)), ["test"]);
    assert_eq!(legs(&ran_elsewhere(&f)), ["test", "heavy"]);
}

#[test]
fn a_change_that_needs_no_check_passes() {
    let mut f = facts("version: 1\nchecks:\n  ml: { run: [ml], when: \"branch == 'ml'\" }\n");
    set(&mut f, "ml", Outcome::Skipped);
    let (why, _) = action(&f);
    assert!(why.contains("ml (its condition wasn't evaluated)"), "{why}");
    f.evidence.needs = Arc::new(Needs::from([("ml".into(), None)]));
    assert!(success(&f).contains("Not needed for this change"));
    f.evidence.needs = Arc::new(Needs::from([("ml".into(), Some("a reason".into()))]));
    assert!(action(&f).0.contains("ml (a reason)"));
}

#[test]
fn a_flag_of_the_build_host_needs_an_owner() {
    let mut f = places();
    f.evidence.host_runs[0].statement.predicate.guard = vec![flag(Some("b.test.ts"))];
    assert!(action(&f).0.contains("b.test.ts"));
    assert_eq!(needs_owner(&f), ["b.test.ts"]);
    f.overridden = true;
    success(&f);
}

#[test]
fn a_host_check_with_a_hosted_job_goes_there_when_no_host_ran_it() {
    let mut f = places();
    f.evidence.host_runs.clear();
    set(&mut f, "heavy", Outcome::Skipped);
    assert_eq!(started(&f), [("heavy".into(), RanWhy::Uncovered)]);
    f.runs = hosted(&f, RanWhy::Uncovered, "success");
    success(&f);
    // The laptop's own word isn't a result of a host.
    set(&mut f, "heavy", Outcome::Passed);
    assert!(failure(&f).0.contains("build host"));
}

#[test]
fn hosted_ci_does_not_start_before_a_build_hosts_check_passed() {
    let mut f = places();
    f.policy
        .config
        .checks
        .get_mut("heavy")
        .unwrap()
        .replaces
        .clear();
    f.policy.config.hosted.retain(|leg| leg.name != "heavy");
    f.expected_hash = f.policy.hash();
    run(&mut f).config_hash = f.policy.hash();
    f.evidence.host_runs[0].statement.predicate.config_hash = f.policy.hash();
    f.spot = true;
    assert_eq!(started(&f).len(), 2);
    f.evidence.host_runs.clear();
    set(&mut f, "heavy", Outcome::Skipped);
    let (why, next) = action(&f);
    assert!(why.contains("heavy (runs on a build host)"), "{why}");
    assert_eq!(next, "preci verify");
    // Without any result either.
    f.attestation = None;
    f.first_seen = NOW - 5000;
    action(&f);
}
