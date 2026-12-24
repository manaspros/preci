//! Which claims of a submission count: build hosts, evals, quarantine and conditions.

use std::collections::BTreeMap;
use std::sync::Arc;

use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, Platform, RunPredicate, RunResult, RunStatement,
};
use preci_core::config::{Os, parse_config};
use preci_core::policy::{Effective, PolicySet, effective};
use preci_core::repo_name::RepoName;
use preci_core::report::{Compliance, EvalResult, EvalVerdict};
use preci_server::decide::proof::{Claims, Proof, judge, needs, notes, refusal};
use preci_server::hosts::{HostRefusal, HostRun};
use preci_server::llm_proxy::RunReceipts;
use serde_json::json;

/// 2027-01-15, 08:00 UTC.
const NOW: i64 = 1_800_000_000;
const DAY: i64 = 24 * 3600;
const TREE: &str = "3333333333333333333333333333333333333333";
const HEAD: &str = "1111111111111111111111111111111111111111";
const BASE: &str = "2222222222222222222222222222222222222222";
const OTHER: &str = "4444444444444444444444444444444444444444";
const LAPTOP: &str = "dev_laptop";
const HOST: &str = "dev_host";

const CHECKS: &str = r#"
version: 1
org: { server: "https://preci.example.com", bundle_keys: ["ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="] }
checks:
  test: { run: [npm, test], kind: test }
  heavy: { run: [make, heavy], where: host, os: [linux], host: { labels: [big] } }
  answers:
    run: [node, answers.js]
    kind: eval
    eval: { tool: cases, min_score: 40, budget: { tokens: 20000 } }
  ml: { run: [make, ml], when: "files.exists(f, f.startsWith('ml/'))" }
"#;

const PROXY: &str = "model_proxy: { required: true }\n";
const QUARANTINE: &str = "quarantine:\n  - { repo: acme/app, check: test, test: \"cart › adds\", until: 2027-01-20, reason: flaky }\n";

/// A submission in which every claim is true, and what the server knows about it.
struct Case {
    policy: Effective,
    repo: RepoName,
    now: i64,
    run: RunStatement,
    bases: Vec<String>,
    host_runs: Vec<HostRun>,
    host_problem: Option<HostRefusal>,
    receipts: Vec<RunReceipts>,
    changed_files: Option<Vec<String>>,
    branches: Vec<String>,
    tree: Option<String>,
}

fn policy(org: &str, quarantine: &str, repo: &str, checks: &str) -> Effective {
    let mut files = BTreeMap::from([(
        "org.yml".to_string(),
        format!("name: acme\nstage: enforce\n{org}"),
    )]);
    if !quarantine.is_empty() {
        files.insert("quarantine.yml".into(), quarantine.into());
    }
    let set = PolicySet::from_files(&files).unwrap();
    let repo = RepoName::parse(repo).unwrap();
    effective(&set, &repo, &parse_config(checks).unwrap()).unwrap()
}

/// Read from JSON, so that optional fields can be left out.
fn outcome(name: &str, status: &str) -> CheckOutcome {
    serde_json::from_value(
        json!({ "name": name, "status": status, "required": true, "duration_ms": 5 }),
    )
    .unwrap()
}

fn statement(policy: &Effective, device: &str, os: Os, checks: Vec<CheckOutcome>) -> RunStatement {
    RunStatement {
        repo: "github.com/acme/app".into(),
        commit: HEAD.into(),
        predicate: RunPredicate {
            nonce: "0".repeat(64),
            device_id: device.into(),
            base_commit: BASE.into(),
            tree: TREE.into(),
            config_hash: policy.hash(),
            config_format: CONFIG_FORMAT,
            bundle_version: 7,
            compliance: Compliance::Compliant,
            result: RunResult::Passed,
            checks,
            guard: vec![],
            platform: Platform {
                os,
                arch: "x86_64".into(),
                toolchain: BTreeMap::new(),
            },
            agent: None,
            preci_version: "0.3.0".into(),
            started_at: NOW,
            finished_at: NOW,
            host_runs: vec![],
        },
    }
}

fn eval_result() -> EvalResult {
    EvalResult {
        verdict: EvalVerdict::Passed,
        why: String::new(),
        base_commit: Some(BASE.into()),
        pairs: 20,
        trials: 3,
        confidence: 95,
        head_bp: 9000,
        base_bp: Some(9000),
        interval_bp: Some((-100, 100)),
        worst: vec![],
        removed: 0,
        changed: 0,
        tokens: 600,
        micro_usd: None,
        proxy_runs: (1..=6).map(|i| format!("run{i}")).collect(),
    }
}

/// Three trials of the change and three of the base, 100 tokens each.
fn receipts(device: &str) -> Vec<RunReceipts> {
    (1..=6u8)
        .map(|i| RunReceipts {
            run: format!("run{i}"),
            device_id: device.into(),
            repo: "github.com/acme/app".into(),
            commit: if i <= 3 { HEAD } else { BASE }.into(),
            check: "answers".into(),
            trial: (i - 1) % 3 + 1,
            tokens: 100,
            micro_usd: None,
            calls: 2,
        })
        .collect()
}

impl Case {
    fn new() -> Case {
        Case::with(PROXY, QUARANTINE)
    }

    fn with(org: &str, quarantine: &str) -> Case {
        let policy = policy(org, quarantine, "acme/app", CHECKS);
        let mut checks: Vec<CheckOutcome> = ["test", "heavy", "answers"]
            .map(|name| outcome(name, "passed"))
            .into();
        checks[2].eval = Some(eval_result());
        checks.push(outcome("ml", "skipped"));
        Case {
            repo: RepoName::parse("acme/app").unwrap(),
            now: NOW,
            run: statement(&policy, LAPTOP, Os::Windows, checks),
            bases: vec![BASE.into()],
            host_runs: vec![HostRun {
                device_id: HOST.into(),
                name: "builder-1".into(),
                labels: vec!["big".into(), "gpu".into()],
                statement: statement(&policy, HOST, Os::Linux, vec![outcome("heavy", "passed")]),
            }],
            host_problem: None,
            receipts: receipts(LAPTOP),
            changed_files: Some(vec!["src/a.ts".into()]),
            branches: vec!["topic".into()],
            tree: Some(TREE.into()),
            policy,
        }
    }

    fn claims(&self) -> Claims<'_> {
        Claims {
            policy: &self.policy,
            repo: &self.repo,
            now: self.now,
            run: &self.run,
            device_id: LAPTOP,
            expected_hash: &self.run.predicate.config_hash,
            tree: self.tree.as_deref(),
            bases: [0, 1].map(|i| self.bases.get(i).map(String::as_str)),
            host_runs: &self.host_runs,
            host_problem: self.host_problem,
            receipts: &self.receipts,
            needs: Arc::new(needs(
                &self.policy,
                &self.repo,
                self.changed_files.as_deref(),
                &self.branches,
            )),
        }
    }

    fn check(&mut self, name: &str) -> &mut CheckOutcome {
        let checks = &mut self.run.predicate.checks;
        checks.iter_mut().find(|c| c.name == name).unwrap()
    }

    fn eval(&mut self) -> &mut EvalResult {
        self.check("answers").eval.as_mut().unwrap()
    }

    fn host(&mut self) -> &mut RunPredicate {
        &mut self.host_runs[0].statement.predicate
    }

    /// The submission is refused with a text that has `word` in it, and `check` isn't a pass.
    #[track_caller]
    fn refused(&self, check: &str, word: &str) {
        let claims = self.claims();
        let why = refusal(&claims).expect("nothing was refused");
        assert!(why.contains(word), "{why}");
        assert!(!judge(&claims, check).counts());
    }

    /// Nothing false is claimed, but `check` isn't a pass.
    #[track_caller]
    fn open(&self, check: &str) -> String {
        let claims = self.claims();
        assert_eq!(refusal(&claims), None);
        match judge(&claims, check) {
            Proof::Open(why) => why,
            other => panic!("{other:?}"),
        }
    }

    #[track_caller]
    fn all_count(&self) {
        let claims = self.claims();
        assert_eq!(refusal(&claims), None);
        for check in self.policy.config.checks.keys() {
            assert!(judge(&claims, check).counts(), "{check}");
        }
    }

    fn notes(&self) -> String {
        notes(&self.claims()).join("\n")
    }
}

/// A case with one thing changed.
fn changed(change: impl FnOnce(&mut Case)) -> Case {
    let mut case = Case::new();
    case.all_count();
    change(&mut case);
    case
}

// ---- 1. build hosts ---------------------------------------------------------

#[test]
fn host_result_counts_with_host_platform() {
    let case = Case::new();
    let Proof::Passed(ran) = judge(&case.claims(), "heavy") else {
        panic!("not passed");
    };
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0].platform.os, Os::Linux);
    assert_eq!(ran[0].host.unwrap().name, "builder-1");
    // The laptop's own checks keep the laptop's.
    let Proof::Passed(ran) = judge(&case.claims(), "test") else {
        panic!("not passed");
    };
    assert_eq!(
        (ran[0].platform.os, ran[0].host.is_none()),
        (Os::Windows, true)
    );
    assert!(
        case.notes()
            .contains("heavy ran on the build host builder-1")
    );
}

#[test]
fn missing_host_result_is_failure() {
    changed(|c| c.host_runs.clear()).refused("heavy", "has to run on a build host");
    // A host ran something else.
    changed(|c| c.host().checks[0].name = "test".into())
        .refused("heavy", "has to run on a build host");
}

#[test]
fn a_host_check_that_was_skipped_is_not_proven() {
    let mut case = changed(|c| c.check("heavy").status = Outcome::Skipped);
    // A host's result counts whatever the laptop says.
    case.all_count();
    case.host_runs.clear();
    case.open("heavy");
}

#[test]
fn a_local_check_needs_the_laptops_own_result() {
    let case = changed(|c| {
        c.check("test").status = Outcome::Skipped;
        c.host().checks.push(outcome("test", "passed"));
    });
    case.open("test");
}

#[test]
fn host_result_signed_by_laptop_is_refused() {
    changed(|c| {
        c.host_runs[0].device_id = LAPTOP.into();
        c.host().device_id = LAPTOP.into();
    })
    .refused("heavy", "isn't signed by an active build host");
    changed(|c| c.host().device_id = LAPTOP.into())
        .refused("heavy", "isn't signed by an active build host");
}

#[test]
fn a_host_statement_that_the_server_refused_ends_the_submission() {
    for (problem, word) in [
        (HostRefusal::NotAHost, "active build host"),
        (HostRefusal::NotAssigned, "may not run this repo"),
        (HostRefusal::BadSignature, "signature"),
        (HostRefusal::UnknownJob, "never reported"),
        (HostRefusal::WrongCommit, "other files"),
        (HostRefusal::WrongRepo, "another repo"),
        (HostRefusal::WrongAsker, "another computer"),
        (HostRefusal::Reused, "already used"),
    ] {
        changed(|c| {
            c.host_runs.clear();
            c.host_problem = Some(problem);
        })
        .refused("heavy", word);
    }
}

#[test]
fn host_result_for_other_commit_is_refused() {
    changed(|c| c.host_runs[0].statement.commit = OTHER.into()).refused("heavy", "other files");
    changed(|c| c.host().tree = OTHER.into()).refused("heavy", "other files");
    changed(|c| c.host_runs[0].statement.repo = "gitlab.com/acme/app".into())
        .refused("heavy", "another repo");
    // Bitbucket can't tell the files. Then the commit alone has to fit.
    changed(|c| {
        c.tree = None;
        c.host().tree = OTHER.into();
    })
    .all_count();
}

#[test]
fn a_host_has_to_run_the_approved_checks() {
    changed(|c| c.host().config_hash = "0".repeat(64)).refused("heavy", "approved version");
    changed(|c| c.host().compliance = Compliance::Unknown).refused("heavy", "approved version");
    changed(|c| c.host().result = RunResult::Failed).refused("heavy", "didn't pass");
    for status in ["failed", "timed_out", "skipped"] {
        changed(|c| c.host().checks[0] = outcome("heavy", status)).refused("heavy", "heavy");
    }
    changed(|c| c.host().checks.push(outcome("heavy", "passed")))
        .refused("heavy", "more than once");
}

/// The laptop asks for a host, so it could ask for one that the policy doesn't want.
#[test]
fn a_host_has_to_be_the_kind_the_policy_asks_for() {
    changed(|c| c.host_runs[0].labels = vec!["gpu".into()]).refused("heavy", "big");
    changed(|c| c.host().platform.os = Os::Macos).refused("heavy", "operating system");
}

#[test]
fn one_bad_result_of_two_hosts_is_enough() {
    changed(|c| {
        let mut second = c.host_runs[0].clone();
        second.statement.predicate.checks[0].status = Outcome::Failed;
        c.host_runs.push(second);
    })
    .refused("heavy", "failed");
}

// ---- 2. evals ---------------------------------------------------------------

#[test]
fn partial_is_failure() {
    changed(|c| c.eval().verdict = EvalVerdict::Partial)
        .refused("answers", "wasn't measured completely");
}

#[test]
fn regressed_is_failure() {
    changed(|c| c.eval().verdict = EvalVerdict::Regressed)
        .refused("answers", "lower than the base");
}

#[test]
fn inconclusive_follows_the_approved_setting() {
    let case = changed(|c| c.eval().verdict = EvalVerdict::Inconclusive);
    case.all_count();
    assert!(case.notes().contains("can't tell"), "{}", case.notes());
    changed(|c| {
        c.eval().verdict = EvalVerdict::Inconclusive;
        let answers = c.policy.config.checks.get_mut("answers").unwrap();
        answers.eval.as_mut().unwrap().on_inconclusive = preci_core::config::OnInconclusive::Fail;
    })
    .refused("answers", "can't tell");
}

#[test]
fn passed_status_with_failing_verdict_is_failure() {
    changed(|c| c.eval().verdict = EvalVerdict::BelowMinimum).refused("answers", "minimum");
    // The verdict says passed, and the score doesn't.
    changed(|c| c.eval().head_bp = 3999).refused("answers", "minimum");
    changed(|c| c.eval().head_bp = 4000).all_count();
}

#[test]
fn eval_check_without_eval_result_is_failure() {
    changed(|c| c.check("answers").eval = None).refused("answers", "no scores");
}

#[test]
fn fewer_trials_than_approved_is_failure() {
    changed(|c| c.eval().trials = 2).refused("answers", "2 trials");
}

#[test]
fn other_base_commit_is_failure() {
    changed(|c| c.eval().base_commit = Some(OTHER.into())).refused("answers", "compared");
    // The one it passed against before counts as well.
    changed(|c| {
        c.bases.push(OTHER.into());
        c.eval().base_commit = Some(OTHER.into());
        for r in c.receipts.iter_mut().filter(|r| r.commit == BASE) {
            r.commit = OTHER.into();
        }
    })
    .all_count();
}

/// Every approved check has a base, so this verdict would be a way around the comparison.
#[test]
fn an_eval_without_a_base_is_failure() {
    changed(|c| {
        c.eval().verdict = EvalVerdict::NoBase;
        c.eval().base_commit = None;
    })
    .refused("answers", "compared");
}

#[test]
fn claim_without_receipts_does_not_count() {
    changed(|c| c.eval().proxy_runs.clear()).refused("answers", "names none");
    changed(|c| c.receipts.clear()).refused("answers", "no record");
    changed(|c| {
        c.receipts.pop();
    })
    .refused("answers", "no record");
}

#[test]
fn receipts_of_another_device_do_not_count() {
    changed(|c| c.receipts = receipts("dev_other")).refused("answers", "another computer");
}

#[test]
fn receipts_for_something_else_do_not_count() {
    changed(|c| c.receipts[0].repo = "gitlab.com/acme/app".into())
        .refused("answers", "another repo or check");
    changed(|c| c.receipts[0].check = "other".into()).refused("answers", "another repo or check");
    changed(|c| c.receipts[0].commit = OTHER.into()).refused("answers", "another commit");
}

#[test]
fn token_sum_must_match() {
    changed(|c| c.eval().tokens = 599).refused("answers", "600 tokens");
    changed(|c| c.receipts[0].tokens = 101).refused("answers", "601 tokens");
    // One run twice makes up for one that is missing.
    changed(|c| c.eval().proxy_runs[1] = "run1".into()).refused("answers", "twice");
}

#[test]
fn every_trial_of_the_change_needs_calls() {
    changed(|c| c.receipts[1].calls = 0).refused("answers", "every trial");
    changed(|c| c.receipts[1].trial = 1).refused("answers", "every trial");
    // Only runs for the base.
    changed(|c| {
        for r in &mut c.receipts {
            r.commit = BASE.into();
        }
    })
    .refused("answers", "every trial");
}

#[test]
fn a_base_measured_earlier_needs_no_receipts() {
    changed(|c| {
        c.eval().proxy_runs.truncate(3);
        c.eval().tokens = 300;
    })
    .all_count();
}

#[test]
fn receipts_not_needed_when_proxy_is_optional() {
    for org in ["", "model_proxy: { required: false }\n"] {
        let mut case = Case::with(org, QUARANTINE);
        case.receipts.clear();
        case.all_count();
        case.eval().proxy_runs.clear();
        case.all_count();
    }
}

#[test]
fn an_eval_on_a_build_host_has_the_hosts_receipts() {
    let on_host = |by: &str| {
        let mut case = Case::new();
        let answers = case.policy.config.checks.get_mut("answers").unwrap();
        answers.r#where = preci_core::config::Where::Host;
        let eval = case.check("answers").clone();
        case.host().checks.push(eval);
        case.check("answers").eval = None;
        case.receipts = receipts(by);
        case
    };
    on_host(HOST).all_count();
    on_host(LAPTOP).refused("answers", "another computer");
}

// ---- 3. quarantine ----------------------------------------------------------

fn excused(tests: &[&str]) -> impl FnOnce(&mut Case) {
    let tests = tests.iter().map(|t| t.to_string()).collect();
    move |c| c.check("test").quarantined = tests
}

#[test]
fn listed_quarantine_is_success_and_named_in_summary() {
    let case = changed(excused(&["cart › adds"]));
    case.all_count();
    let notes = case.notes();
    assert!(notes.contains("cart › adds"), "{notes}");
    assert!(notes.contains("2027-01-20"), "{notes}");
}

#[test]
fn unlisted_quarantine_claim_is_failure() {
    for test in [
        "cart › removes",
        "cart › add",
        "cart › adds ",
        "Cart › adds",
        "",
        " ",
    ] {
        changed(excused(&["cart › adds", test])).refused("test", "quarantine");
    }
    // It is for one check.
    let mut case = Case::with("", QUARANTINE);
    case.host().checks[0].quarantined = vec!["cart › adds".into()];
    case.refused("heavy", "quarantine");
}

#[test]
fn quarantine_that_ended_is_failure() {
    let at = |now| {
        let mut case = changed(excused(&["cart › adds"]));
        case.now = now;
        // What the laptop's clock said doesn't matter.
        case.run.predicate.finished_at = NOW;
        case
    };
    let last_second = NOW - NOW % DAY + 6 * DAY - 1;
    at(last_second).all_count();
    at(last_second + 1).refused("test", "no longer");
}

#[test]
fn a_failed_check_is_not_excused_by_a_list() {
    for status in [Outcome::Failed, Outcome::TimedOut] {
        changed(|c| {
            excused(&["cart › adds"])(c);
            c.check("test").status = status;
        })
        .refused("test", "test");
    }
}

#[test]
fn only_test_checks_can_have_excused_tests() {
    use preci_core::config::CheckKind;
    for kind in [CheckKind::Lint, CheckKind::Typecheck, CheckKind::Build] {
        changed(|c| {
            excused(&["cart › adds"])(c);
            c.policy.config.checks.get_mut("test").unwrap().kind = kind;
        })
        .refused("test", "isn't a test check");
    }
}

// ---- 4. conditions ----------------------------------------------------------

#[test]
fn server_rechecks_condition() {
    let case = Case::new();
    assert_eq!(judge(&case.claims(), "ml"), Proof::NotNeeded);
    assert!(case.notes().contains("Not needed for this change"));
    let case = changed(|c| c.changed_files.as_mut().unwrap().push("ml/train.py".into()));
    assert!(case.open("ml").contains("condition"));
}

#[test]
fn unknown_file_list_needs_the_check() {
    assert!(
        changed(|c| c.changed_files = None)
            .open("ml")
            .contains("files")
    );
    changed(|c| c.changed_files = Some((0..301).map(|i| format!("f{i}")).collect())).open("ml");
}

fn condition(when: &str) -> Case {
    changed(|c| c.policy.config.checks.get_mut("ml").unwrap().when = Some(when.into()))
}

#[test]
fn a_condition_that_cannot_be_answered_needs_the_check() {
    for when in [
        "files[777] == 'x'",
        "branch",
        "branch ==",
        "author == 'me'",
        "files.map(a, files.map(b, a + b)).size() == 0",
        "branch.matches(files[0])",
    ] {
        let mut case = condition(when);
        case.changed_files = Some(
            (0..200)
                .map(|i| format!("{i}{}", "a".repeat(400)))
                .collect(),
        );
        case.open("ml");
    }
}

#[test]
fn a_condition_sees_the_repo_as_the_laptop_does() {
    let skips = |repo: &str, when: &str| {
        let mut case = condition(when);
        case.repo = RepoName::parse(repo).unwrap();
        judge(&case.claims(), "ml") == Proof::NotNeeded
    };
    assert!(skips("acme/app", "repo != 'acme/app'"));
    assert!(skips(
        "gitlab.com/acme/app",
        "repo != 'gitlab.com/acme/app'"
    ));
    assert!(!skips("gitlab.com/acme/app", "repo != 'acme/app'"));
}

#[test]
fn a_condition_is_asked_for_every_branch_of_the_commit() {
    let mut case = condition("branch.startsWith('release/')");
    assert_eq!(judge(&case.claims(), "ml"), Proof::NotNeeded);
    case.branches.push("release/2".into());
    case.open("ml");
    case.branches.clear();
    case.open("ml");
}

#[test]
fn a_check_without_a_condition_can_not_be_skipped() {
    let mut case = changed(|c| c.policy.config.checks.get_mut("ml").unwrap().when = None);
    case.open("ml");
    // A failed check isn't excused by its condition either.
    case = changed(|c| c.check("ml").status = Outcome::Failed);
    case.refused("ml", "failed");
}

#[test]
fn a_check_that_is_missing_or_there_twice_is_not_proven() {
    let case = changed(|c| c.run.predicate.checks.retain(|o| o.name != "ml"));
    case.open("ml");
    let case = changed(|c| c.run.predicate.checks.push(outcome("test", "passed")));
    case.open("test");
}

// ---- all of them ------------------------------------------------------------

/// Also where no approved check runs on a host: nobody honest sends such a statement.
#[test]
fn a_refused_host_statement_counts_without_host_checks_too() {
    let case = changed(|c| {
        c.policy.config.checks.shift_remove("heavy");
        c.host_runs.clear();
        c.host_problem = Some(HostRefusal::BadSignature);
    });
    assert!(refusal(&case.claims()).unwrap().contains("signature"));
}

/// Any mix of true and false claims: all checks count only when every claim is true.
#[test]
fn success_needs_proof_for_everything_phase3() {
    let breaks: [fn(&mut Case); 12] = [
        |c| c.host_runs[0].labels.clear(),
        |c| c.host_runs[0].statement.commit = OTHER.into(),
        |c| c.host().result = RunResult::Failed,
        |c| c.host().config_hash = String::new(),
        |c| c.eval().verdict = EvalVerdict::Partial,
        |c| c.eval().trials = 1,
        |c| c.eval().base_commit = None,
        |c| c.receipts[0].tokens += 1,
        |c| c.receipts[5].device_id = HOST.into(),
        |c| c.check("test").quarantined = vec!["other".into()],
        |c| c.changed_files = None,
        |c| c.branches.clear(),
    ];
    for mix in 0u32..1 << breaks.len() {
        let mut case = Case::new();
        for (i, spoil) in breaks.iter().enumerate() {
            if mix & (1 << i) != 0 {
                spoil(&mut case);
            }
        }
        let claims = case.claims();
        let mut checks = case.policy.config.checks.keys();
        let good = refusal(&claims).is_none() && checks.all(|c| judge(&claims, c).counts());
        assert_eq!(good, mix == 0, "{mix:b}");
    }
}

#[test]
fn phase2_statement_is_judged_as_before() {
    let judged = |status: &str| {
        let policy = policy(
            "",
            "",
            "acme/app",
            "version: 1\nchecks:\n  test: { run: [npm, test] }\n",
        );
        let mut case = Case::with("", "");
        case.run = statement(&policy, LAPTOP, Os::Linux, vec![outcome("test", status)]);
        case.policy = policy;
        case.host_runs.clear();
        case.receipts.clear();
        case.changed_files = None;
        let claims = case.claims();
        assert!(notes(&claims).is_empty());
        (judge(&claims, "test").counts(), refusal(&claims).is_some())
    };
    assert_eq!(judged("passed"), (true, false));
    assert_eq!(judged("failed"), (false, true));
    assert_eq!(judged("timed_out"), (false, true));
    assert_eq!(judged("skipped"), (false, false));
}
