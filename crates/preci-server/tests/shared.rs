//! Data the org server collects across devices: flaky fingerprints and hosted minutes saved.

use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use preci_attest::bundle::{BUNDLE_SCHEMA, BundlePayload, sign_bundle};
use preci_attest::keys::SecretKey;
use preci_core::config::{HostedJob, Os};
use preci_core::policy::Stage;
use preci_server::savings::{HeadOutcome, RanJob, RanWhy, Savings, record, summary};
use preci_server::settings::DatabaseUrl;
use preci_server::store::open_postgres;
use preci_server::testutil::{START, advance, device_session, test_app};
use preci_server::{App, router, vals};
use serde_json::{Value, json};
use tower::ServiceExt;

const DAY: i64 = 24 * 3600;
const REPO: &str = "github.com/acme/app";
const OTHER_REPO: &str = "github.com/acme/other";
const FP: &str = "0123456789abcdef";
const FP2: &str = "fedcba9876543210";
const SHA: &str = "1111111111111111111111111111111111111111";
const SHA2: &str = "2222222222222222222222222222222222222222";

// ---- savings helpers --------------------------------------------------------

fn job(id: &str) -> HostedJob {
    HostedJob {
        id: id.into(),
        leg: None,
        name: id.into(),
        os: Os::Linux,
        toolchain: BTreeMap::new(),
        runner: "linux".into(),
    }
}

fn leg(id: &str, value: &str) -> HostedJob {
    HostedJob {
        leg: Some(json!(value)),
        ..job(id)
    }
}

fn ran(job: HostedJob, why: RanWhy, passed: bool) -> RanJob {
    RanJob {
        job,
        passed,
        seconds: 30,
        why,
    }
}

fn outcome(stage: Stage, covered: &[HostedJob], ran: Vec<RanJob>) -> HeadOutcome {
    HeadOutcome {
        stage,
        covered: covered.to_vec(),
        ran,
        hosted: covered.to_vec(),
    }
}

fn enforce(covered: &[HostedJob], ran: Vec<RanJob>) -> HeadOutcome {
    outcome(Stage::Enforce, covered, ran)
}

fn sha(n: u32) -> String {
    format!("{n:040x}")
}

/// A finished hosted job, as `preci/verified` stores it.
fn hosted(app: &App, sha: &str, job: &HostedJob, seconds: i64, conclusion: &str, at: i64) {
    let leg = job
        .leg
        .as_ref()
        .map(|value| serde_json::to_string(value).unwrap())
        .unwrap_or_default();
    let run_id = app
        .store
        .query("SELECT COUNT(*) AS n FROM hosted_jobs", &[])
        .unwrap()[0]
        .int("n")
        .unwrap()
        + 1;
    app.store
        .exec(
            "INSERT INTO hosted_jobs (repo, sha, run_id, job, leg, conclusion, seconds, finished_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            &vals![REPO, sha, run_id, &job.id, leg, conclusion, seconds, at],
        )
        .unwrap();
}

/// Earlier successful runs of a job, on other commits.
fn history(app: &App, job: &HostedJob, seconds: &[i64]) {
    for (i, s) in seconds.iter().enumerate() {
        hosted(app, &sha(9000), job, *s, "success", START - 1000 + i as i64);
    }
}

/// Publishes a policy with these `org.yml` lines added.
fn policy(app: &App, version: u64, extra: &str) {
    let key = SecretKey::generate();
    let bundle = BundlePayload {
        schema: BUNDLE_SCHEMA,
        org: "acme".into(),
        server: None,
        version,
        issued_at: START,
        expires_at: START + 30 * DAY,
        source_commit: SHA.into(),
        files: BTreeMap::from([("org.yml".to_string(), format!("name: acme\n{extra}"))]),
    };
    let env = serde_json::to_string(&sign_bundle(&bundle, &key)).unwrap();
    // Bundles of a key that isn't registered don't count.
    app.store
        .exec(
            "INSERT INTO bundle_keys (public_key, created_at) VALUES ($1, $2)",
            &vals![key.public().to_string(), START],
        )
        .unwrap();
    app.store
        .exec(
            "INSERT INTO bundles (version, envelope, public_key, source_commit, issued_at, \
             expires_at, published_at) VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &vals![
                version as i64,
                env,
                key.public().to_string(),
                SHA,
                START,
                START + 30 * DAY,
                START
            ],
        )
        .unwrap();
}

/// A server with a policy at the default rates.
fn server() -> App {
    let app = test_app();
    policy(&app, 1, "");
    app
}

fn total(app: &App) -> Savings {
    summary(app, None, 0).unwrap()
}

fn nothing() -> Savings {
    Savings::default()
}

// ---- savings ----------------------------------------------------------------

#[test]
fn saved_counts_only_jobs_that_did_not_run() {
    let app = server();
    let (test, lint) = (job("ci.yml/test"), job("ci.yml/lint"));
    history(&app, &test, &[120]);
    history(&app, &lint, &[120]);
    let both = [test.clone(), lint.clone()];
    let outcome = enforce(&both, vec![ran(lint, RanWhy::Uncovered, true)]);
    record(&app, REPO, SHA, &outcome).unwrap();
    // 2 minutes of Linux at 6000 micro-USD.
    assert_eq!(
        total(&app),
        Savings {
            minutes: 2,
            micro_usd: 12_000,
            ..nothing()
        }
    );
}

#[test]
fn spot_checked_job_saves_nothing() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[120]);
    let covered = [test.clone()];
    let outcome = enforce(&covered, vec![ran(test, RanWhy::SpotCheck, true)]);
    record(&app, REPO, SHA, &outcome).unwrap();
    assert_eq!(total(&app), nothing());
}

#[test]
fn fallback_saves_nothing() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[120]);
    let covered = [test.clone()];
    let outcome = enforce(&covered, vec![ran(test, RanWhy::Fallback, true)]);
    record(&app, REPO, SHA, &outcome).unwrap();
    assert_eq!(total(&app), nothing());
}

#[test]
fn legs_are_counted_apart() {
    let app = server();
    let (linux, windows) = (leg("ci.yml/test", "a"), leg("ci.yml/test", "b"));
    history(&app, &linux, &[60]);
    history(&app, &windows, &[600]);
    let both = [linux.clone(), windows.clone()];
    let outcome = enforce(&both, vec![ran(windows, RanWhy::Uncovered, true)]);
    record(&app, REPO, SHA, &outcome).unwrap();
    assert_eq!(total(&app).minutes, 1);
}

#[test]
fn same_head_recorded_twice_counts_once() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[120]);
    let saved = enforce(std::slice::from_ref(&test), vec![]);
    record(&app, REPO, SHA, &saved).unwrap();
    record(&app, "Acme/App", SHA, &saved).unwrap();
    assert_eq!(total(&app).minutes, 2);
    // Another head of the same pull request is another push that ran nothing.
    record(&app, REPO, SHA2, &saved).unwrap();
    assert_eq!(total(&app).minutes, 4);
}

#[test]
fn a_leg_that_ran_later_is_not_saved_and_stays_so() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[120]);
    let saved = enforce(std::slice::from_ref(&test), vec![]);
    let spot = enforce(
        std::slice::from_ref(&test),
        vec![ran(test.clone(), RanWhy::SpotCheck, true)],
    );
    record(&app, REPO, SHA, &saved).unwrap();
    record(&app, REPO, SHA, &spot).unwrap();
    assert_eq!(total(&app), nothing());
    record(&app, REPO, SHA, &saved).unwrap();
    assert_eq!(total(&app), nothing());
}

#[test]
fn a_leg_no_longer_covered_is_not_saved() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[120]);
    record(
        &app,
        REPO,
        SHA,
        &enforce(std::slice::from_ref(&test), vec![]),
    )
    .unwrap();
    record(&app, REPO, SHA, &enforce(&[], vec![])).unwrap();
    assert_eq!(total(&app), nothing());
}

#[test]
fn a_hosted_run_the_outcome_left_out_is_not_saved() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[120]);
    let saved = enforce(std::slice::from_ref(&test), vec![]);

    // Finished before the record.
    hosted(&app, SHA, &test, 120, "failure", START);
    record(&app, REPO, SHA, &saved).unwrap();
    assert_eq!(total(&app), nothing());

    // Finished after it.
    record(&app, REPO, SHA2, &saved).unwrap();
    assert_eq!(total(&app).minutes, 2);
    hosted(&app, SHA2, &test, 120, "success", START);
    assert_eq!(total(&app), nothing());
}

#[test]
fn a_skipped_hosted_job_did_not_run() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[120]);
    hosted(&app, SHA, &test, 0, "skipped", START);
    record(
        &app,
        REPO,
        SHA,
        &enforce(std::slice::from_ref(&test), vec![]),
    )
    .unwrap();
    assert_eq!(total(&app).minutes, 2);
}

#[test]
fn median_rounds_up_per_job() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[61]);
    record(&app, REPO, SHA, &enforce(&[test], vec![])).unwrap();
    assert_eq!(total(&app).minutes, 2);

    let app = server();
    let (a, b) = (job("ci.yml/a"), job("ci.yml/b"));
    history(&app, &a, &[10]);
    history(&app, &b, &[10]);
    record(&app, REPO, SHA, &enforce(&[a, b], vec![])).unwrap();
    assert_eq!(total(&app).minutes, 2);
}

#[test]
fn median_is_of_the_last_20_successful_runs() {
    let app = server();
    let test = job("ci.yml/test");
    // Too old to count: 30 runs of an hour.
    for i in 0..30 {
        hosted(&app, &sha(1), &test, 3600, "success", START - 5000 + i);
    }
    // The last 20: ten of 1 minute and ten of 10 minutes. The lower middle one counts.
    history(&app, &test, &[60; 10]);
    history(&app, &test, &[600; 10]);
    // Failed and cancelled runs don't say how long the job takes.
    for i in 0..30 {
        hosted(&app, &sha(2), &test, 3600, "failure", START - 10 + i);
    }
    record(&app, REPO, SHA, &enforce(&[test], vec![])).unwrap();
    assert_eq!(total(&app).minutes, 1);
}

#[test]
fn no_history_saves_zero() {
    let app = server();
    let test = job("ci.yml/test");
    record(&app, REPO, SHA, &enforce(&[test], vec![])).unwrap();
    assert_eq!(total(&app), nothing());
}

#[test]
fn org_rate_overrides_default() {
    let app = test_app();
    policy(&app, 1, "runner_rates:\n  linux: 1000\n");
    let test = job("ci.yml/test");
    let windows = HostedJob {
        runner: "windows".into(),
        ..job("ci.yml/win")
    };
    let unknown = HostedJob {
        runner: "gpu".into(),
        ..job("ci.yml/gpu")
    };
    for j in [&test, &windows, &unknown] {
        history(&app, j, &[60]);
    }
    record(&app, REPO, SHA, &enforce(&[test, windows, unknown], vec![])).unwrap();
    // The org's Linux rate, the default Windows rate, and no price for a runner nobody priced.
    assert_eq!(
        total(&app),
        Savings {
            minutes: 3,
            micro_usd: 11_000,
            ..nothing()
        }
    );
}

#[test]
fn shadow_reports_agreement_not_savings() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[60]);
    for n in 0..10 {
        let shadow = outcome(
            Stage::Report,
            std::slice::from_ref(&test),
            vec![ran(test.clone(), RanWhy::Shadow, n != 0)],
        );
        record(&app, REPO, &sha(n), &shadow).unwrap();
        record(&app, REPO, &sha(n), &shadow).unwrap();
    }
    assert_eq!(
        total(&app),
        Savings {
            shadow_minutes: 10,
            agreed: 9,
            compared: 10,
            ..nothing()
        }
    );
}

#[test]
fn a_disagreement_is_not_forgotten_by_a_rerun() {
    let app = server();
    let test = job("ci.yml/test");
    for passed in [false, true] {
        let shadow = outcome(
            Stage::Report,
            std::slice::from_ref(&test),
            vec![ran(test.clone(), RanWhy::Shadow, passed)],
        );
        record(&app, REPO, SHA, &shadow).unwrap();
    }
    let got = total(&app);
    assert_eq!((got.agreed, got.compared), (0, 1));
}

#[test]
fn report_stage_saves_nothing_even_when_nothing_ran() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[60]);
    let waiting = outcome(Stage::Report, std::slice::from_ref(&test), vec![]);
    record(&app, REPO, SHA, &waiting).unwrap();
    assert_eq!(total(&app), nothing());
}

#[test]
fn a_leg_that_ran_in_report_stage_is_not_saved_after_enforce() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[60]);
    let shadow = outcome(
        Stage::Report,
        std::slice::from_ref(&test),
        vec![ran(test.clone(), RanWhy::Shadow, true)],
    );
    record(&app, REPO, SHA, &shadow).unwrap();
    record(&app, REPO, SHA, &enforce(&[test], vec![])).unwrap();
    assert_eq!(total(&app).minutes, 0);
}

#[test]
fn draft_stage_records_nothing() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[60]);
    record(&app, REPO, SHA, &outcome(Stage::Draft, &[test], vec![])).unwrap();
    assert_eq!(total(&app), nothing());
}

#[test]
fn summary_filters_by_repo_and_time() {
    let app = server();
    let test = job("ci.yml/test");
    history(&app, &test, &[60]);
    let saved = enforce(&[test], vec![]);
    record(&app, REPO, SHA, &saved).unwrap();
    advance(&app, 100);
    record(&app, REPO, SHA2, &saved).unwrap();
    assert_eq!(summary(&app, Some("Acme/App"), 0).unwrap().minutes, 2);
    assert_eq!(summary(&app, Some(OTHER_REPO), 0).unwrap().minutes, 0);
    assert_eq!(summary(&app, None, START + 100).unwrap().minutes, 1);
}

// ---- fingerprints -----------------------------------------------------------

struct Device {
    bearer: String,
}

impl Device {
    fn new(app: &App) -> Self {
        let (_, token) = device_session(app);
        Self {
            bearer: format!("Bearer {token}"),
        }
    }

    async fn call(
        &self,
        app: &App,
        method: Method,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        call(app, method, path, Some(&self.bearer), body).await
    }

    async fn report(&self, app: &App, repo: &str, fp: &str, commit: &str, passed: bool) {
        let body = json!({"repo": repo, "seen": [
            {"fingerprint": fp, "commit": commit, "passed": passed}
        ]});
        let (status, body) = self
            .call(app, Method::POST, "/api/v1/fingerprints", body)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    async fn flaky(&self, app: &App, repo: &str) -> Vec<String> {
        let path = format!("/api/v1/fingerprints?repo={repo}");
        let (status, body) = self.call(app, Method::GET, &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_value(body["fingerprints"].clone()).unwrap()
    }
}

async fn call(
    app: &App,
    method: Method,
    path: &str,
    bearer: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(bearer) = bearer {
        request = request.header("authorization", bearer);
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    let response = router(app.clone())
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn fingerprint_seen_on_two_devices_is_flaky() {
    let app = test_app();
    let (a, b) = (Device::new(&app), Device::new(&app));
    a.report(&app, REPO, FP, SHA, false).await;
    assert_eq!(a.flaky(&app, REPO).await, Vec::<String>::new());
    b.report(&app, "Acme/App", FP, SHA, true).await;
    // A second report of the same result changes nothing.
    b.report(&app, REPO, FP, SHA, true).await;
    assert_eq!(a.flaky(&app, REPO).await, [FP]);
    assert_eq!(b.flaky(&app, "Acme/App").await, [FP]);
}

#[tokio::test]
async fn failing_everywhere_is_not_flaky() {
    let app = test_app();
    let (a, b) = (Device::new(&app), Device::new(&app));
    a.report(&app, REPO, FP, SHA, false).await;
    b.report(&app, REPO, FP, SHA, false).await;
    // A pass at another commit is a fix, not flakiness.
    b.report(&app, REPO, FP, SHA2, true).await;
    a.report(&app, REPO, FP2, SHA, true).await;
    assert_eq!(a.flaky(&app, REPO).await, Vec::<String>::new());
}

#[tokio::test]
async fn fingerprints_do_not_cross_repos() {
    let app = test_app();
    let a = Device::new(&app);
    a.report(&app, REPO, FP, SHA, false).await;
    a.report(&app, OTHER_REPO, FP, SHA, true).await;
    assert_eq!(a.flaky(&app, REPO).await, Vec::<String>::new());
    a.report(&app, REPO, FP, SHA, true).await;
    assert_eq!(a.flaky(&app, REPO).await, [FP]);
    assert_eq!(a.flaky(&app, OTHER_REPO).await, Vec::<String>::new());
}

#[tokio::test]
async fn a_suspended_device_does_not_count() {
    let app = test_app();
    let (a, b) = (Device::new(&app), Device::new(&app));
    a.report(&app, REPO, FP, SHA, false).await;
    b.report(&app, REPO, FP, SHA, true).await;
    app.store
        .exec(
            "UPDATE devices SET suspended_at = $1 WHERE id = \
             (SELECT device_id FROM fingerprints WHERE passed = 1)",
            &vals![START],
        )
        .unwrap();
    assert_eq!(a.flaky(&app, REPO).await, Vec::<String>::new());
    b.report(&app, REPO, FP2, SHA, false).await;
    b.report(&app, REPO, FP2, SHA, true).await;
    assert_eq!(a.flaky(&app, REPO).await, Vec::<String>::new());
}

#[tokio::test]
async fn no_device_of_a_suspended_person_marks_a_test_flaky() {
    let app = test_app();
    let (a, b, c) = (Device::new(&app), Device::new(&app), Device::new(&app));
    b.report(&app, REPO, FP, SHA, true).await;
    // `c` is another device of the person behind `b`.
    c.report(&app, REPO, FP2, SHA, true).await;
    let of = |fp: &str| {
        let sql = "SELECT device_id FROM fingerprints WHERE fingerprint = $1";
        let rows = app.store.query(sql, &vals![fp]).unwrap();
        rows[0].text("device_id").unwrap().to_string()
    };
    let (b_id, c_id) = (of(FP), of(FP2));
    a.report(&app, REPO, FP, SHA, false).await;
    assert_eq!(a.flaky(&app, REPO).await, [FP]);
    app.store
        .exec(
            "UPDATE devices SET user_id = (SELECT user_id FROM devices WHERE id = $1) WHERE id = $2",
            &vals![&b_id, &c_id],
        )
        .unwrap();
    app.store
        .exec(
            "UPDATE devices SET suspended_at = $1 WHERE id = $2",
            &vals![START, &c_id],
        )
        .unwrap();
    assert_eq!(a.flaky(&app, REPO).await, Vec::<String>::new());
}

#[tokio::test]
async fn only_fingerprints_and_commits_are_stored() {
    let app = test_app();
    let a = Device::new(&app);
    let cases = [
        json!({"repo": REPO, "seen": [{"fingerprint": "test_login fails", "commit": SHA, "passed": false}]}),
        json!({"repo": REPO, "seen": [{"fingerprint": FP, "commit": format!("{SHA}+dirty"), "passed": false}]}),
        json!({"repo": "not a repo", "seen": []}),
        json!({"repo": REPO, "seen": vec![json!({"fingerprint": FP, "commit": SHA, "passed": false}); 1001]}),
    ];
    for body in cases {
        let (status, answer) = a
            .call(&app, Method::POST, "/api/v1/fingerprints", body)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    }
    let rows = app
        .store
        .query("SELECT repo FROM fingerprints", &[])
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn fingerprints_need_a_device() {
    let app = test_app();
    let path = "/api/v1/fingerprints?repo=acme/app";
    let (status, _) = call(&app, Method::GET, path, None, Value::Null).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let body = json!({"repo": REPO, "seen": []});
    let (status, _) = call(&app, Method::POST, "/api/v1/fingerprints", None, body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

// ---- Postgres ---------------------------------------------------------------

/// The same statements on Postgres, in a schema of their own. CI's Linux job sets the address.
#[test]
fn shared_data_works_on_postgres() {
    let Some(url) = std::env::var("PRECI_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        eprintln!("PRECI_TEST_POSTGRES_URL isn't set, so Postgres wasn't tested");
        return;
    };
    let admin = open_postgres(&DatabaseUrl::new(&url)).unwrap();
    let schema = format!("shared_{}", std::process::id());
    admin.exec(&format!("CREATE SCHEMA {schema}"), &[]).unwrap();
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{separator}options=-c%20search_path%3D{schema}");
    let store = open_postgres(&DatabaseUrl::new(&scoped)).unwrap();
    let mut app = test_app();
    app.store = store;

    // The routes first, outside an async test: the Postgres client can't block inside one.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let a = Device::new(&app);
    runtime.block_on(async {
        a.report(&app, REPO, FP, SHA, false).await;
        a.report(&app, REPO, FP, SHA, true).await;
        a.report(&app, REPO, FP, SHA, true).await;
        assert_eq!(a.flaky(&app, REPO).await, [FP]);
    });
    drop(runtime);

    policy(&app, 1, "");
    let test = job("ci.yml/test");
    history(&app, &test, &[60]);
    let saved = enforce(std::slice::from_ref(&test), vec![]);
    record(&app, REPO, SHA, &saved).unwrap();
    record(&app, REPO, SHA, &saved).unwrap();
    assert_eq!(total(&app).minutes, 1);
    record(&app, REPO, SHA, &enforce(&[], vec![])).unwrap();
    assert_eq!(total(&app), nothing());
    let shadow = outcome(
        Stage::Report,
        std::slice::from_ref(&test),
        vec![ran(test.clone(), RanWhy::Shadow, true)],
    );
    record(&app, REPO, SHA2, &shadow).unwrap();
    record(&app, REPO, SHA2, &shadow).unwrap();
    assert_eq!(summary(&app, Some(REPO), 0).unwrap().agreed, 1);

    drop(app);
    admin
        .exec(&format!("DROP SCHEMA {schema} CASCADE"), &[])
        .unwrap();
}

// ---- review C ---------------------------------------------------------------

#[tokio::test]
async fn c10_one_device_alone_marks_no_test_flaky_for_all() {
    let app = test_app();
    let (one, other) = (Device::new(&app), Device::new(&app));
    one.report(&app, REPO, FP, SHA, false).await;
    one.report(&app, REPO, FP, SHA, true).await;
    assert_eq!(other.flaky(&app, REPO).await, Vec::<String>::new());
    // It counts for that device itself, and for nobody once it is revoked.
    assert_eq!(one.flaky(&app, REPO).await, [FP]);
    app.store
        .exec("UPDATE devices SET revoked_at = 5 WHERE suspended_at IS NULL AND id = (SELECT device_id FROM fingerprints LIMIT 1)", &[])
        .unwrap();
    assert_eq!(other.flaky(&app, REPO).await, Vec::<String>::new());
}
