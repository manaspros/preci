//! Build hosts: who may run what, and that a job without a signed result never looks like a pass.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use preci_attest::dsse::Envelope;
use preci_attest::keys::SecretKey;
use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, Platform, RunPredicate, RunResult, sign_run,
};
use preci_core::config::Os;
use preci_core::report::Compliance;
use preci_server::clock::ManualClock;
use preci_server::hosts::{self, HostRefusal, HostReport, HostRun, is_host, open_host_runs};
use preci_server::identity::devices;
use preci_server::intake::{Accepted, newest_for};
use preci_server::settings::{DatabaseUrl, Urls};
use preci_server::store::{Row, Store, Val, open_postgres, open_sqlite};
use preci_server::testutil::{
    START, admin_id, advance, device_session, host_session, outcome as refusal, test_app,
};
use preci_server::{App, router, vals};
use serde_json::{Value, json};
use tower::ServiceExt;

const REPO: &str = "github.com/acme/app";
const OTHER_REPO: &str = "github.com/acme/site";
const SHA: &str = "1111111111111111111111111111111111111111";
const OTHER_SHA: &str = "2222222222222222222222222222222222222222";
const LEASE: i64 = 60;

// ---- helpers ----------------------------------------------------------------

struct Answer {
    status: StatusCode,
    body: Value,
}

impl Answer {
    #[track_caller]
    fn is(self, status: StatusCode) -> Value {
        assert_eq!(self.status, status, "{}", self.body);
        self.body
    }

    /// An error answer says what happened and what to do next.
    #[track_caller]
    fn refused(self, status: StatusCode, code: &str) {
        let body = self.is(status);
        assert_eq!(body["error"], code, "{body}");
        assert!(!body["message"].as_str().unwrap().is_empty());
        assert!(!body["next"].as_str().unwrap().is_empty());
    }
}

async fn call(app: &App, method: Method, path: &str, auth: &[(&str, &str)], body: Value) -> Answer {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in auth {
        request = request.header(*name, *value);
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
    Answer {
        status,
        body: if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    }
}

struct Device {
    key: SecretKey,
    id: String,
    bearer: String,
}

impl Device {
    /// A developer's laptop.
    fn new(app: &App) -> Self {
        Self::with(app, device_session(app))
    }

    /// A build host without repos.
    fn idle_host(app: &App) -> Self {
        Self::with(app, host_session(app))
    }

    fn with(app: &App, (key, token): (SecretKey, String)) -> Self {
        let rows = app
            .store
            .query(
                "SELECT id FROM devices WHERE public_key = $1",
                &vals![key.public().to_string()],
            )
            .unwrap();
        Self {
            id: rows[0].text("id").unwrap().to_string(),
            key,
            bearer: format!("Bearer {token}"),
        }
    }

    async fn host(app: &App, repos: &[&str], labels: &[&str]) -> Self {
        let device = Self::idle_host(app);
        assign(app, &device.id, repos, labels)
            .await
            .is(StatusCode::NO_CONTENT);
        device
    }

    async fn post(&self, app: &App, path: &str, body: Value) -> Answer {
        let auth = [("authorization", self.bearer.as_str())];
        call(app, Method::POST, path, &auth, body).await
    }

    async fn ask_for(&self, app: &App, change: Value) -> Answer {
        let mut body = json!({
            "repo": REPO, "commit": SHA, "checks": ["test"], "labels": [], "os": [],
            "queue_seconds": 600,
        });
        for (key, value) in change.as_object().unwrap() {
            body[key] = value.clone();
        }
        self.post(app, "/api/v1/host-jobs", body).await
    }

    /// Queues a job for the check `test`, with `change` on top, and returns its id.
    async fn ask(&self, app: &App, change: Value) -> i64 {
        let body = self.ask_for(app, change).await.is(StatusCode::OK);
        body["id"].as_i64().unwrap()
    }

    async fn read(&self, app: &App, id: i64) -> Answer {
        let auth = [("authorization", self.bearer.as_str())];
        let path = format!("/api/v1/host-jobs/{id}");
        call(app, Method::GET, &path, &auth, Value::Null).await
    }

    async fn state(&self, app: &App, id: i64) -> String {
        let body = self.read(app, id).await.is(StatusCode::OK);
        // Whatever the state, only `done` comes with something signed.
        assert_eq!(
            body["state"] == "done",
            body["result"]["envelope"].is_object(),
            "{body}"
        );
        body["state"].as_str().unwrap().to_string()
    }

    async fn cancel(&self, app: &App, id: i64) -> Answer {
        let path = format!("/api/v1/host-jobs/{id}/cancel");
        self.post(app, &path, Value::Null).await
    }

    async fn claim_on(&self, app: &App, os: &str) -> Answer {
        let body = json!({"os": os, "arch": "x86_64"});
        self.post(app, "/api/v1/host/claim", body).await
    }

    async fn claims(&self, app: &App) -> Value {
        self.claim_on(app, "linux").await.is(StatusCode::OK)
    }

    async fn gets_nothing(&self, app: &App) {
        let body = self.claim_on(app, "linux").await.is(StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
    }

    async fn beat(&self, app: &App, id: i64) -> Answer {
        let path = format!("/api/v1/host-jobs/{id}/beat");
        self.post(app, &path, Value::Null).await
    }

    /// A passing run of the claimed job.
    fn run(&self, claim: &Value) -> RunPredicate {
        let checks = claim["checks"].as_array().unwrap();
        RunPredicate {
            nonce: claim["nonce"].as_str().unwrap().into(),
            device_id: self.id.clone(),
            base_commit: OTHER_SHA.into(),
            tree: "3333333333333333333333333333333333333333".into(),
            config_hash: "abc".into(),
            config_format: CONFIG_FORMAT,
            bundle_version: 7,
            compliance: Compliance::Compliant,
            result: RunResult::Passed,
            checks: checks
                .iter()
                .map(|name| outcome(name.as_str().unwrap()))
                .collect(),
            guard: vec![],
            platform: Platform {
                os: Os::Linux,
                arch: "x86_64".into(),
                toolchain: BTreeMap::new(),
            },
            agent: None,
            preci_version: "0.3.0".into(),
            started_at: START,
            finished_at: START + 2,
            host_runs: vec![],
        }
    }

    async fn report(&self, app: &App, id: i64, env: &Envelope, report: Value) -> Answer {
        let path = format!("/api/v1/host-jobs/{id}/result");
        let body = json!({"envelope": env, "report": report});
        self.post(app, &path, body).await
    }

    /// Reports a passing run of the claimed job and returns what was signed.
    async fn finishes(&self, app: &App, claim: &Value) -> Envelope {
        let env = sign_run(REPO, SHA, &self.run(claim), &self.key);
        self.report(app, id(claim), &env, report())
            .await
            .is(StatusCode::NO_CONTENT);
        env
    }
}

fn outcome(name: &str) -> CheckOutcome {
    CheckOutcome {
        name: name.into(),
        status: Outcome::Passed,
        required: true,
        duration_ms: 1200,
        eval: None,
        quarantined: vec![],
        toolchain: None,
    }
}

fn report() -> Value {
    json!({"digest": "1 passed", "failures": [], "log_hint": "logs are on builder-1"})
}

fn id(claim: &Value) -> i64 {
    claim["id"].as_i64().unwrap()
}

async fn assign(app: &App, device_id: &str, repos: &[&str], labels: &[&str]) -> Answer {
    let owned = |names: &[&str]| {
        names
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    };
    let (app, id) = (app.clone(), device_id.to_string());
    let (repos, labels) = (owned(repos), owned(labels));
    // The admin command isn't async, and the Postgres client blocks.
    let done = tokio::task::spawn_blocking(move || {
        hosts::assign(&app, admin_id(&app), &id, &repos, &labels)
    });
    let done = done.await.unwrap();
    let (status, body) = refusal(done);
    Answer { status, body }
}

/// What `preci-server admin hosts list` is made from.
async fn list(app: &App) -> Vec<Value> {
    hosts::all(app)
        .unwrap()
        .into_iter()
        .map(|host| {
            json!({
                "device_id": host.device_id, "name": host.name, "repos": host.repos,
                "labels": host.labels, "active": host.active, "online": host.online,
                "os": host.os, "arch": host.arch, "running": host.running, "queued": host.queued,
                "last_job": host.last_job.map(|(id, state)| json!({"id": id, "state": state})),
            })
        })
        .collect()
}

fn set_device(app: &App, device: &Device, column: &str, value: Option<i64>) {
    app.store
        .exec(
            &format!("UPDATE devices SET {column} = $1 WHERE id = $2"),
            &vals![value, &device.id],
        )
        .unwrap();
}

/// What intake keeps when `laptop` hands in a run of `commit` that carries `host_runs`.
fn submitted(
    app: &App,
    laptop: &Device,
    repo: &str,
    commit: &str,
    host_runs: Vec<Envelope>,
) -> Accepted {
    let nonce = preci_server::auth::new_secret().unwrap();
    let claim = json!({"nonce": nonce, "checks": []});
    let run = RunPredicate {
        host_runs,
        ..laptop.run(&claim)
    };
    let env = sign_run(repo, commit, &run, &laptop.key);
    app.store
        .exec(
            "INSERT INTO attestations (repo, sha, device_id, nonce, bundle_version, compliance, \
             result, envelope, digest, received_at) \
             VALUES ($1, $2, $3, $4, 7, 'compliant', 'PASSED', $5, '', $6)",
            &vals![
                repo,
                commit,
                &laptop.id,
                nonce,
                serde_json::to_string(&env).unwrap(),
                app.clock.now()
            ],
        )
        .unwrap();
    newest_for(app, repo, commit).unwrap().unwrap()
}

fn open(app: &App, sub: &Accepted) -> Result<Vec<HostRun>, HostRefusal> {
    open_host_runs(app, sub).unwrap()
}

// ---- who gets which job -----------------------------------------------------

#[tokio::test]
async fn job_reaches_a_matching_host() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &["Acme/App"], &["gpu", "big"]).await;
    host.gets_nothing(&app).await;
    let job = laptop
        .ask(
            &app,
            json!({
                "repo": "https://github.com/Acme/App.git", "commit": SHA.to_uppercase(),
                "checks": ["test", "e2e"], "labels": ["gpu"], "os": ["linux", "macos"],
            }),
        )
        .await;
    assert_eq!(laptop.state(&app, job).await, "queued");

    let claim = host.claims(&app).await;
    assert_eq!(id(&claim), job);
    assert_eq!(claim["repo"], REPO);
    assert_eq!(claim["commit"], SHA);
    assert_eq!(claim["checks"], json!(["test", "e2e"]));
    assert_eq!(claim["lease_until"], START + LEASE);
    let running = laptop.read(&app, job).await.is(StatusCode::OK);
    assert_eq!(
        running,
        json!({"state": "running", "host": "test laptop", "result": null})
    );

    let env = host.finishes(&app, &claim).await;
    let done = laptop.read(&app, job).await.is(StatusCode::OK);
    assert_eq!(done["state"], "done");
    assert_eq!(done["host"], "test laptop");
    assert_eq!(
        done["result"]["envelope"],
        serde_json::to_value(&env).unwrap()
    );
    assert_eq!(done["result"]["report"], report());
    host.gets_nothing(&app).await;
}

#[tokio::test]
async fn host_gets_only_its_repos() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[OTHER_REPO], &[]).await;
    // The same owner and name on another server is another repo.
    let elsewhere = Device::host(&app, &["gitlab.com/acme/app"], &[]).await;
    let nowhere = Device::host(&app, &[], &[]).await;
    let job = laptop.ask(&app, json!({})).await;
    for host in [&host, &elsewhere, &nowhere] {
        host.gets_nothing(&app).await;
    }

    assign(&app, &host.id, &[OTHER_REPO, REPO], &[])
        .await
        .is(StatusCode::NO_CONTENT);
    assert_eq!(id(&host.claims(&app).await), job);

    // Taking the repo away also ends what the host is doing for it.
    assign(&app, &host.id, &[OTHER_REPO], &[])
        .await
        .is(StatusCode::NO_CONTENT);
    host.beat(&app, job)
        .await
        .refused(StatusCode::CONFLICT, "not_your_job");
}

#[tokio::test]
async fn missing_label_or_other_os_is_not_offered() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &["gpu"]).await;
    laptop.ask(&app, json!({"labels": ["gpu", "big"]})).await;
    laptop.ask(&app, json!({"os": ["windows"]})).await;
    host.gets_nothing(&app).await;
    // A job that nobody can take doesn't hold up the ones after it.
    let job = laptop.ask(&app, json!({"labels": ["gpu"]})).await;
    assert_eq!(id(&host.claims(&app).await), job);

    host.claim_on(&app, "windows").await.is(StatusCode::OK);
    host.claim_on(&app, "beos")
        .await
        .refused(StatusCode::BAD_REQUEST, "bad_request");
}

#[tokio::test]
async fn developer_device_cannot_claim() {
    let app = test_app();
    let laptop = Device::new(&app);
    let other = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let job = laptop.ask(&app, json!({})).await;
    for device in [&laptop, &other] {
        device
            .claim_on(&app, "linux")
            .await
            .refused(StatusCode::FORBIDDEN, "not_a_host");
    }
    let body = json!({"os": "linux", "arch": "x86_64"});
    call(&app, Method::POST, "/api/v1/host/claim", &[], body)
        .await
        .refused(StatusCode::UNAUTHORIZED, "not_logged_in");

    // Nor answer for a job that a host has, whoever signs.
    let claim = host.claims(&app).await;
    for signer in [&laptop, &host] {
        let env = sign_run(REPO, SHA, &signer.run(&claim), &signer.key);
        laptop
            .report(&app, job, &env, report())
            .await
            .refused(StatusCode::FORBIDDEN, "not_a_host");
    }
    laptop
        .beat(&app, job)
        .await
        .refused(StatusCode::FORBIDDEN, "not_a_host");
    assert_eq!(laptop.state(&app, job).await, "running");
}

#[tokio::test]
async fn host_token_allows_only_its_own_jobs() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let other = Device::host(&app, &[REPO], &[]).await;
    let job = laptop.ask(&app, json!({})).await;
    let claim = host.claims(&app).await;

    // Another host's job.
    other
        .beat(&app, job)
        .await
        .refused(StatusCode::CONFLICT, "not_your_job");
    let env = sign_run(REPO, SHA, &other.run(&claim), &other.key);
    other
        .report(&app, job, &env, report())
        .await
        .refused(StatusCode::CONFLICT, "not_your_job");
    // A job that doesn't exist gets the same answer.
    other
        .beat(&app, 999)
        .await
        .refused(StatusCode::CONFLICT, "not_your_job");

    assert_eq!(laptop.state(&app, job).await, "running");

    // A host that no admin gave repos to.
    Device::idle_host(&app)
        .claim_on(&app, "linux")
        .await
        .refused(StatusCode::FORBIDDEN, "host_inactive");
}

/// Code that runs on a host can read its token. Whatever route is added later is closed to it too,
/// unless it is listed here.
#[tokio::test]
async fn host_token_opens_no_other_route() {
    let app = test_app();
    let host = Device::host(&app, &[REPO], &[]).await;
    let file = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/api.openapi.yaml"
    );
    let spec: Value = serde_norway::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let auth = [("authorization", host.bearer.as_str())];
    let mut open = Vec::new();
    let mut closed = 0;
    for (path, item) in spec["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            let schemes: Vec<&String> = operation["security"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|scheme| scheme.as_object().unwrap().keys())
                .collect();
            if schemes.is_empty() {
                continue; // Open to everyone, so the token adds nothing.
            }
            if schemes.iter().any(|scheme| *scheme == "host") {
                open.push(format!("{method} {path}"));
                continue;
            }
            let url = path.replace("{*path}", "x").replace("{id}", "1");
            let url = url.replace(['{', '}'], "");
            let method: Method = method.to_uppercase().parse().unwrap();
            let answer = call(&app, method.clone(), &url, &auth, json!({})).await;
            if schemes.iter().any(|scheme| *scheme == "device") {
                assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
                assert_eq!(answer.body["error"], "host_not_allowed", "{method} {path}");
                closed += 1;
            } else {
                assert!(
                    [401, 403].contains(&answer.status.as_u16()),
                    "{method} {path}: {}",
                    answer.status
                );
            }
        }
    }
    open.sort();
    assert_eq!(
        open,
        [
            "get /api/v1/bundles/latest",
            "get /api/v1/llm/runs/{id}",
            "post /api/v1/host-jobs/{id}/beat",
            "post /api/v1/host-jobs/{id}/result",
            "post /api/v1/host/claim",
            "post /api/v1/llm/runs",
        ]
    );
    assert!(closed >= 5, "nonces, attestations and three for jobs");
}

/// A nonce from before doesn't help either, should a device ever turn into a host.
#[tokio::test]
async fn host_cannot_submit_with_an_older_nonce() {
    let app = test_app();
    let device = Device::new(&app);
    app.store
        .exec(
            "INSERT INTO nonces (nonce, device_id, repo, sha, bundle_version, created_at, expires_at) \
             VALUES ($1, $2, $3, $4, 7, $5, $6)",
            &vals!["a".repeat(64), &device.id, REPO, SHA, START, START + 3600],
        )
        .unwrap();
    app.store
        .exec(
            "INSERT INTO enroll_tokens (token_hash, created_by, created_at, expires_at, device_id) \
             SELECT 'x', user_id, 0, 0, id FROM devices WHERE id = $1",
            &vals![&device.id],
        )
        .unwrap();
    let run = device.run(&json!({"nonce": "a".repeat(64), "checks": ["test"]}));
    let env = sign_run(REPO, SHA, &run, &device.key);
    device
        .post(
            &app,
            "/api/v1/attestations",
            json!({"envelope": env, "digest": ""}),
        )
        .await
        .refused(StatusCode::FORBIDDEN, "host_not_allowed");
}

/// A device is a laptop or a host from its enrollment on. Changing needs a new key.
#[tokio::test]
async fn laptop_and_host_cannot_swap() {
    let app = test_app();
    let admin = admin_id(&app);
    let enroll = async |key: &SecretKey| {
        let token = devices::new_enroll_token(&app, admin).unwrap();
        let key = key.public().to_string();
        let body = json!({"token": token, "device_name": "builder-1", "public_key": key});
        call(&app, Method::POST, "/api/v1/login/enroll", &[], body).await
    };

    // The admin's own laptop, so nothing but its kind speaks against it.
    let laptop = Device::new(&app);
    app.store
        .exec(
            "UPDATE devices SET user_id = $1 WHERE id = $2",
            &vals![admin, &laptop.id],
        )
        .unwrap();
    enroll(&laptop.key)
        .await
        .refused(StatusCode::CONFLICT, "device_of_a_person");
    assign(&app, &laptop.id, &[REPO], &[])
        .await
        .refused(StatusCode::CONFLICT, "not_a_host");
    assert!(!is_host(app.store.as_ref(), &laptop.id).unwrap());
    laptop.ask(&app, json!({})).await;

    // A host can renew its enrollment with its key, and stays a host.
    let key = SecretKey::generate();
    let first = enroll(&key).await.is(StatusCode::OK);
    let again = enroll(&key).await.is(StatusCode::OK);
    assert_eq!(first["device_id"], again["device_id"]);
    let host = first["device_id"].as_str().unwrap();
    assert!(is_host(app.store.as_ref(), host).unwrap());
    assign(&app, host, &[REPO], &[])
        .await
        .is(StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn revoked_host_cannot_claim_or_report() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let job = laptop.ask(&app, json!({})).await;
    let claim = host.claims(&app).await;
    let env = sign_run(REPO, SHA, &host.run(&claim), &host.key);

    for (column, status, code) in [
        ("revoked_at", StatusCode::UNAUTHORIZED, "not_logged_in"),
        ("suspended_at", StatusCode::FORBIDDEN, "host_inactive"),
    ] {
        set_device(&app, &host, column, Some(START));
        host.claim_on(&app, "linux").await.refused(status, code);
        host.beat(&app, job).await.refused(status, code);
        host.report(&app, job, &env, report())
            .await
            .refused(status, code);
        set_device(&app, &host, column, None);
    }
    assert_eq!(laptop.state(&app, job).await, "running");

    // Its job goes to a host that is still trusted.
    set_device(&app, &host, "revoked_at", Some(START));
    let other = Device::host(&app, &[REPO], &[]).await;
    advance(&app, LEASE);
    assert_eq!(id(&other.claims(&app).await), job);
}

#[tokio::test]
async fn suspended_laptop_cannot_ask() {
    let app = test_app();
    let laptop = Device::new(&app);
    set_device(&app, &laptop, "suspended_at", Some(START));
    laptop
        .ask_for(&app, json!({}))
        .await
        .refused(StatusCode::FORBIDDEN, "device_inactive");
}

/// A suspension is about the person, so it reaches the build hosts they enrolled, and a host's takes
/// their laptops along. An admin who restores one of them restores all.
#[tokio::test]
async fn a_suspension_covers_all_devices_of_a_person() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let sql =
        "UPDATE devices SET user_id = (SELECT user_id FROM devices WHERE id = $1) WHERE id = $2";
    app.store.exec(sql, &vals![&laptop.id, &host.id]).unwrap();

    set_device(&app, &laptop, "suspended_at", Some(START));
    host.claim_on(&app, "linux")
        .await
        .refused(StatusCode::FORBIDDEN, "host_inactive");
    assert_eq!(list(&app).await[0]["active"], false);
    set_device(&app, &laptop, "suspended_at", None);

    set_device(&app, &host, "suspended_at", Some(START));
    laptop
        .ask_for(&app, json!({}))
        .await
        .refused(StatusCode::FORBIDDEN, "device_inactive");
    preci_server::identity::devices::restore(&app, &laptop.id).unwrap();
    let job = laptop.ask(&app, json!({})).await;
    assert_eq!(id(&host.claims(&app).await), job);
}

/// Several hosts ask at the same moment, over and over: exactly one gets each job.
async fn claim_race(app: &App, rounds: usize) {
    let laptop = Device::new(app);
    let mut hosts = Vec::new();
    for _ in 0..4 {
        hosts.push(Arc::new(Device::host(app, &[REPO], &[]).await));
    }
    for _ in 0..rounds {
        let job = laptop.ask(app, json!({})).await;
        let claims: Vec<_> = hosts
            .iter()
            .map(|host| {
                let (app, host) = (app.clone(), host.clone());
                tokio::spawn(async move { host.claim_on(&app, "linux").await })
            })
            .collect();
        let mut won = 0;
        for claim in claims {
            let answer = claim.await.unwrap();
            if answer.status == StatusCode::OK {
                assert_eq!(id(&answer.body), job);
                won += 1;
            } else {
                assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
            }
        }
        assert_eq!(won, 1);
        laptop.cancel(app, job).await.is(StatusCode::NO_CONTENT);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_hosts_claim_once() {
    claim_race(&test_app(), 10).await;
}

#[tokio::test]
async fn claim_has_no_command_fields() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    // Even if the asker sends one.
    laptop
        .ask(
            &app,
            json!({"run": ["rm", "-rf", "/"], "env": {"A": "b"}, "url": "https://evil.test"}),
        )
        .await;
    let claim = host.claims(&app).await;
    let mut fields: Vec<_> = claim.as_object().unwrap().keys().cloned().collect();
    fields.sort();
    assert_eq!(
        fields,
        ["checks", "commit", "id", "lease_until", "nonce", "repo"]
    );
    assert_eq!(claim["nonce"].as_str().unwrap().len(), 64);
}

#[tokio::test]
async fn oldest_job_first() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let first = laptop.ask(&app, json!({})).await;
    let second = laptop.ask(&app, json!({})).await;
    let third = laptop.ask(&app, json!({})).await;
    assert_eq!(id(&host.claims(&app).await), first);
    // A job that comes back after a lost lease keeps its place.
    advance(&app, LEASE);
    assert_eq!(id(&host.claims(&app).await), first);
    assert_eq!(id(&host.claims(&app).await), second);
    assert_eq!(id(&host.claims(&app).await), third);
}

// ---- hosts that go away -----------------------------------------------------

#[tokio::test]
async fn lost_host_is_requeued_twice_then_fails() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let job = laptop.ask(&app, json!({})).await;
    let mut nonces = Vec::new();
    for _ in 0..3 {
        let claim = host.claims(&app).await;
        assert_eq!(id(&claim), job);
        nonces.push(claim["nonce"].clone());
        // A beat keeps it.
        advance(&app, LEASE - 1);
        let body = host.beat(&app, job).await.is(StatusCode::OK);
        assert_eq!(body, json!({"cancelled": false}));
        advance(&app, LEASE - 1);
        assert_eq!(laptop.state(&app, job).await, "running");
        advance(&app, 1);
        let after = laptop.state(&app, job).await;
        assert_eq!(after, if nonces.len() < 3 { "queued" } else { "failed" });
    }
    nonces.dedup();
    assert_eq!(nonces.len(), 3, "each claim has its own nonce");
    host.gets_nothing(&app).await;

    let failed = laptop.read(&app, job).await.is(StatusCode::OK);
    assert_eq!(failed["result"]["error"], "host_lost");
    let message = failed["result"]["message"].as_str().unwrap();
    assert!(message.contains("3 times"), "{message}");
    assert!(failed["result"]["next"].is_string());
    // And nothing that the server could take for a pass.
    let sub = submitted(&app, &laptop, REPO, SHA, vec![]);
    assert_eq!(open(&app, &sub), Ok(vec![]));
}

#[tokio::test]
async fn late_result_of_a_lost_host_is_refused() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let job = laptop.ask(&app, json!({})).await;
    let old = host.claims(&app).await;
    let late = sign_run(REPO, SHA, &host.run(&old), &host.key);
    advance(&app, LEASE);
    // Nobody has noticed the lost lease before this.
    host.report(&app, job, &late, report())
        .await
        .refused(StatusCode::CONFLICT, "not_your_job");
    assert_eq!(laptop.state(&app, job).await, "queued");

    // The same host has it again, under another nonce.
    let new = host.claims(&app).await;
    host.report(&app, job, &late, report())
        .await
        .refused(StatusCode::BAD_REQUEST, "result_mismatch");
    let sub = submitted(&app, &laptop, REPO, SHA, vec![late]);
    assert_eq!(open(&app, &sub), Err(HostRefusal::UnknownJob));
    host.finishes(&app, &new).await;
    assert_eq!(laptop.state(&app, job).await, "done");
}

#[tokio::test]
async fn cancel_reaches_the_host_on_its_next_beat() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let job = laptop.ask(&app, json!({})).await;
    let claim = host.claims(&app).await;
    laptop.cancel(&app, job).await.is(StatusCode::NO_CONTENT);
    assert_eq!(laptop.state(&app, job).await, "cancelled");
    let body = host.beat(&app, job).await.is(StatusCode::OK);
    assert_eq!(body, json!({"cancelled": true}));
    let env = sign_run(REPO, SHA, &host.run(&claim), &host.key);
    host.report(&app, job, &env, report())
        .await
        .refused(StatusCode::CONFLICT, "not_your_job");
    advance(&app, LEASE);
    host.gets_nothing(&app).await;
    assert_eq!(laptop.state(&app, job).await, "cancelled");

    // Before a host took it, and twice.
    let job = laptop.ask(&app, json!({})).await;
    laptop.cancel(&app, job).await.is(StatusCode::NO_CONTENT);
    laptop.cancel(&app, job).await.is(StatusCode::NO_CONTENT);
    host.gets_nothing(&app).await;

    // Too late: the result stays.
    let job = laptop.ask(&app, json!({})).await;
    let claim = host.claims(&app).await;
    host.finishes(&app, &claim).await;
    laptop.cancel(&app, job).await.is(StatusCode::NO_CONTENT);
    assert_eq!(laptop.state(&app, job).await, "done");
}

#[tokio::test]
async fn unclaimed_job_fails_after_queue_limit() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &["gpu"]).await;
    let change = json!({"labels": ["gpu", "big"], "os": ["linux"], "queue_seconds": 90});
    let job = laptop.ask(&app, change).await;
    advance(&app, 89);
    assert_eq!(laptop.state(&app, job).await, "queued");
    advance(&app, 1);
    // Too late, although the host fits now and asks before the laptop does.
    assign(&app, &host.id, &[REPO], &["gpu", "big"])
        .await
        .is(StatusCode::NO_CONTENT);
    host.gets_nothing(&app).await;
    let failed = laptop.read(&app, job).await.is(StatusCode::OK);
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["host"], Value::Null);
    assert_eq!(failed["result"]["error"], "no_host");
    let message = failed["result"]["message"].as_str().unwrap();
    assert!(
        message.contains("No build host with labels [gpu, big] on linux was free"),
        "{message}"
    );
}

#[tokio::test]
async fn time_on_a_lost_host_does_not_use_up_the_queue_limit() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let job = laptop.ask(&app, json!({"queue_seconds": 30})).await;
    advance(&app, 10);
    host.claims(&app).await;
    advance(&app, LEASE);
    assert_eq!(laptop.state(&app, job).await, "queued");
    // 10 of the 30 seconds are gone, and the rest still ends.
    advance(&app, 19);
    assert_eq!(laptop.state(&app, job).await, "queued");
    advance(&app, 1);
    assert_eq!(laptop.state(&app, job).await, "failed");
}

// ---- results ----------------------------------------------------------------

#[tokio::test]
async fn result_must_match_job() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let change = json!({"checks": ["test", "lint"], "os": ["linux"]});
    let job = laptop.ask(&app, change).await;
    let claim = host.claims(&app).await;
    let good = host.run(&claim);
    let sign = |run: &RunPredicate| sign_run(REPO, SHA, run, &host.key);
    let with = |change: &dyn Fn(&mut RunPredicate)| {
        let mut run = good.clone();
        change(&mut run);
        sign(&run)
    };
    let mut tampered = sign(&good);
    tampered.payload = sign_run(REPO, OTHER_SHA, &good, &host.key).payload;

    let wrong = [
        ("another key", sign_run(REPO, SHA, &good, &laptop.key)),
        ("changed after signing", tampered),
        ("another repo", sign_run(OTHER_REPO, SHA, &good, &host.key)),
        (
            "another commit",
            sign_run(REPO, OTHER_SHA, &good, &host.key),
        ),
        ("another nonce", with(&|run| run.nonce = "0".repeat(64))),
        (
            "another device",
            with(&|run| run.device_id = laptop.id.clone()),
        ),
        ("a missing check", with(&|run| run.checks.truncate(1))),
        (
            "an extra check",
            with(&|run| run.checks.push(outcome("deploy"))),
        ),
        (
            "a check twice",
            with(&|run| run.checks[1] = outcome("test")),
        ),
        (
            "another check twice",
            with(&|run| run.checks.push(outcome("test"))),
        ),
        ("another OS", with(&|run| run.platform.os = Os::Windows)),
        (
            "runs of other hosts",
            with(&|run| run.host_runs = vec![sign(&good)]),
        ),
    ];
    for (what, env) in &wrong {
        let answer = host.report(&app, job, env, report()).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{what}");
        assert_eq!(answer.body["error"], "result_mismatch", "{what}");
        let next = answer.body.to_string();
        assert!(next.contains("`preci host run http"), "{next}");
        assert_eq!(laptop.state(&app, job).await, "running", "{what}");
    }

    // The order of the checks doesn't matter, and a failed run is a result too.
    let env = with(&|run| {
        run.checks.reverse();
        run.checks[0].status = Outcome::Failed;
        run.result = RunResult::Failed;
    });
    host.report(&app, job, &env, report())
        .await
        .is(StatusCode::NO_CONTENT);
    assert_eq!(laptop.state(&app, job).await, "done");
}

#[tokio::test]
async fn result_is_stored_once() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let job = laptop.ask(&app, json!({})).await;
    let claim = host.claims(&app).await;
    let mut run = host.run(&claim);
    run.checks[0].status = Outcome::Failed;
    run.result = RunResult::Failed;
    let failed = sign_run(REPO, SHA, &run, &host.key);
    host.report(&app, job, &failed, report())
        .await
        .is(StatusCode::NO_CONTENT);

    // A host that didn't hear the answer sends the same again.
    host.report(&app, job, &failed, report())
        .await
        .is(StatusCode::NO_CONTENT);
    // Changing its mind isn't possible.
    let passed = sign_run(REPO, SHA, &host.run(&claim), &host.key);
    host.report(&app, job, &passed, report())
        .await
        .refused(StatusCode::CONFLICT, "not_your_job");
    let kept = laptop.read(&app, job).await.is(StatusCode::OK);
    assert_eq!(
        kept["result"]["envelope"],
        serde_json::to_value(&failed).unwrap()
    );
    let sub = submitted(&app, &laptop, REPO, SHA, vec![passed]);
    assert_eq!(open(&app, &sub), Err(HostRefusal::UnknownJob));
}

#[tokio::test]
async fn other_device_cannot_read_a_job() {
    let app = test_app();
    let laptop = Device::new(&app);
    let other = Device::new(&app);
    let job = laptop.ask(&app, json!({})).await;
    other
        .read(&app, job)
        .await
        .refused(StatusCode::NOT_FOUND, "no_such_job");
    other
        .cancel(&app, job)
        .await
        .refused(StatusCode::NOT_FOUND, "no_such_job");
    let path = format!("/api/v1/host-jobs/{job}");
    call(&app, Method::GET, &path, &[], Value::Null)
        .await
        .refused(StatusCode::UNAUTHORIZED, "not_logged_in");
    assert_eq!(laptop.state(&app, job).await, "queued");
}

/// A report quotes the messages of failed tests, so it isn't kept for ever. The signed result is: it
/// is the proof, and holds no messages.
#[tokio::test]
async fn the_report_of_an_old_job_is_deleted() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let mut jobs = Vec::new();
    for days in [30, 29] {
        let job = laptop.ask(&app, json!({})).await;
        let env = host.finishes(&app, &host.claims(&app).await).await;
        app.store
            .exec(
                "UPDATE host_jobs SET finished_at = $1 WHERE id = $2",
                &vals![app.clock.now() - days * 24 * 3600, job],
            )
            .unwrap();
        jobs.push((job, serde_json::to_value(env).unwrap()));
    }
    preci_server::evaluate::sweep(&app).unwrap();

    let mut digests = Vec::new();
    for (job, env) in jobs {
        let body = laptop.read(&app, job).await.is(StatusCode::OK);
        assert_eq!(body["result"]["envelope"], env);
        let left: HostReport = serde_json::from_value(body["result"]["report"].clone()).unwrap();
        digests.push(left.digest);
    }
    assert_eq!(digests, ["", "1 passed"]);
}

#[tokio::test]
async fn report_is_cut_to_the_limits() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let job = laptop.ask(&app, json!({})).await;
    let claim = host.claims(&app).await;
    let long = "é\0".repeat(1000);
    let failure = json!({
        "check": "test", "kind": "test", "test_id": long, "file": "src/auth.rs", "line": 7,
        "message": long, "detail": long, "log_lines": [1, 2], "novelty": "new",
        "fingerprint": "f1",
    });
    let big = json!({"digest": long, "failures": vec![failure; 21], "log_hint": long});
    let env = sign_run(REPO, SHA, &host.run(&claim), &host.key);
    host.report(&app, job, &env, big)
        .await
        .is(StatusCode::NO_CONTENT);

    let body = laptop.read(&app, job).await.is(StatusCode::OK);
    let kept: HostReport = serde_json::from_value(body["result"]["report"].clone()).unwrap();
    assert_eq!(kept.digest.chars().count(), 1600);
    assert_eq!(kept.failures.len(), 20);
    assert!(kept.log_hint.chars().count() <= 300);
    let first = &kept.failures[0];
    assert_eq!(
        (first.file.as_deref(), first.line),
        (Some("src/auth.rs"), Some(7))
    );
    assert!(first.message.chars().count() <= 1000);
    assert!(first.detail.as_ref().unwrap().chars().count() <= 1000);
    assert!(first.test_id.as_ref().unwrap().chars().count() <= 1000);
}

// ---- what counts in a laptop's submission -----------------------------------

#[tokio::test]
async fn host_run_counts_once_for_its_asker() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    laptop.ask(&app, json!({})).await;
    let env = host.finishes(&app, &host.claims(&app).await).await;

    let sub = submitted(&app, &laptop, REPO, SHA, vec![env.clone()]);
    // Evaluating again gives the same answer.
    for _ in 0..2 {
        let runs = open(&app, &sub).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].device_id, host.id);
        assert_eq!(runs[0].statement.predicate.platform.os, Os::Linux);
    }
    let again = submitted(&app, &laptop, REPO, SHA, vec![env]);
    assert_eq!(open(&app, &again), Err(HostRefusal::Reused));
    assert_eq!(open(&app, &sub).unwrap().len(), 1);
}

#[tokio::test]
async fn host_run_of_something_else_does_not_count() {
    let app = test_app();
    let laptop = Device::new(&app);
    let other = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    laptop.ask(&app, json!({})).await;
    let claim = host.claims(&app).await;
    let signed_early = sign_run(REPO, SHA, &host.run(&claim), &host.key);
    let sub = submitted(&app, &laptop, REPO, SHA, vec![signed_early]);
    assert_eq!(
        open(&app, &sub),
        Err(HostRefusal::UnknownJob),
        "not reported yet"
    );
    let env = host.finishes(&app, &claim).await;

    let refuse = |device: &Device, repo: &str, commit: &str, env: &Envelope, why: HostRefusal| {
        let sub = submitted(&app, device, repo, commit, vec![env.clone()]);
        assert_eq!(open(&app, &sub), Err(why));
    };
    refuse(&other, REPO, SHA, &env, HostRefusal::WrongAsker);
    refuse(&laptop, REPO, OTHER_SHA, &env, HostRefusal::WrongCommit);
    refuse(&laptop, OTHER_REPO, SHA, &env, HostRefusal::WrongRepo);
    refuse(
        &laptop,
        "gitlab.com/acme/app",
        SHA,
        &env,
        HostRefusal::WrongRepo,
    );

    // Made on the laptop: in its own name, and in the host's.
    let own = sign_run(REPO, SHA, &laptop.run(&claim), &laptop.key);
    refuse(&laptop, REPO, SHA, &own, HostRefusal::NotAHost);
    let forged = sign_run(REPO, SHA, &host.run(&claim), &laptop.key);
    refuse(&laptop, REPO, SHA, &forged, HostRefusal::BadSignature);
    let mut unreadable = env.clone();
    unreadable.payload = "e30".into();
    refuse(&laptop, REPO, SHA, &unreadable, HostRefusal::BadSignature);

    // One bad run spoils the submission, and doesn't use up the good one.
    let sub = submitted(&app, &laptop, REPO, SHA, vec![env.clone(), forged]);
    assert_eq!(open(&app, &sub), Err(HostRefusal::BadSignature));
    let twice = submitted(&app, &laptop, REPO, SHA, vec![env.clone(), env.clone()]);
    assert_eq!(open(&app, &twice), Err(HostRefusal::Reused));

    set_device(&app, &host, "revoked_at", Some(START));
    refuse(&laptop, REPO, SHA, &env, HostRefusal::NotAHost);
    set_device(&app, &host, "revoked_at", None);
    let sub = submitted(&app, &laptop, REPO, SHA, vec![env]);
    assert_eq!(open(&app, &sub).unwrap().len(), 1);
}

/// The host did the job when it still had the repo.
#[tokio::test]
async fn host_run_of_a_repo_taken_from_the_host_does_not_count() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &["big"]).await;
    laptop.ask(&app, json!({})).await;
    let env = host.finishes(&app, &host.claims(&app).await).await;
    let sub = submitted(&app, &laptop, REPO, SHA, vec![env]);
    let run = open(&app, &sub).unwrap().remove(0);
    assert!(!run.name.is_empty());
    assert_eq!(run.labels, ["big"]);

    assign(&app, &host.id, &[OTHER_REPO], &["big"]).await;
    assert_eq!(open(&app, &sub), Err(HostRefusal::NotAssigned));
    assign(&app, &host.id, &[], &[]).await;
    assert_eq!(open(&app, &sub), Err(HostRefusal::NotAssigned));
}

#[tokio::test]
async fn a_host_cannot_hand_in_host_runs() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    laptop.ask(&app, json!({})).await;
    let env = host.finishes(&app, &host.claims(&app).await).await;
    let sub = submitted(&app, &host, REPO, SHA, vec![env]);
    assert_eq!(open(&app, &sub), Err(HostRefusal::WrongAsker));
}

// ---- admins and input -------------------------------------------------------

#[tokio::test]
async fn repos_go_only_to_a_known_host_and_as_repo_names() {
    let app = test_app();
    let device = Device::idle_host(&app);
    assign(&app, "dev_unknown", &[REPO], &[])
        .await
        .refused(StatusCode::NOT_FOUND, "no_such_device");
    set_device(&app, &device, "revoked_at", Some(START));
    assign(&app, &device.id, &[REPO], &[])
        .await
        .refused(StatusCode::NOT_FOUND, "no_such_device");
    set_device(&app, &device, "revoked_at", None);
    assign(&app, &device.id, &["not a repo"], &[])
        .await
        .refused(StatusCode::BAD_REQUEST, "bad_request");
    assign(&app, &device.id, &[REPO], &[" "])
        .await
        .refused(StatusCode::BAD_REQUEST, "bad_request");
    assert_eq!(list(&app).await[0]["repos"], json!([]), "nothing was given");
}

#[tokio::test]
async fn bad_requests_are_not_queued() {
    let app = test_app();
    let laptop = Device::new(&app);
    for change in [
        json!({"repo": "app"}),
        json!({"commit": "main"}),
        json!({"commit": "1111111"}),
        json!({"checks": []}),
        json!({"checks": ["test", "test"]}),
        json!({"checks": [""]}),
        json!({"checks": ["x".repeat(201)]}),
        json!({"checks": vec!["x"; 101]}),
        json!({"labels": [""]}),
        json!({"os": ["beos"]}),
        json!({"queue_seconds": 0}),
        json!({"queue_seconds": 86401}),
        json!({"queue_seconds": i64::MAX}),
    ] {
        let answer = laptop.ask_for(&app, change.clone()).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{change}");
        assert_eq!(answer.body["error"], "bad_request", "{change}");
    }
    let rows = app.store.query("SELECT id FROM host_jobs", &[]).unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn list_shows_queue_and_last_job() {
    let app = test_app();
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &["gpu"]).await;
    let new = &list(&app).await[0];
    assert_eq!(new["device_id"], host.id);
    assert_eq!(new["name"], "test laptop");
    assert_eq!(new["repos"], json!([REPO]));
    assert_eq!(new["labels"], json!(["gpu"]));
    assert_eq!(new["online"], false);
    assert_eq!(new["last_job"], Value::Null);

    let first = laptop.ask(&app, json!({})).await;
    laptop.ask(&app, json!({"labels": ["gpu"]})).await;
    laptop.ask(&app, json!({"labels": ["big"]})).await;
    let claim = host.claims(&app).await;
    let busy = &list(&app).await[0];
    assert_eq!(busy["online"], true);
    assert_eq!(busy["os"], "linux");
    assert_eq!(busy["running"], 1);
    assert_eq!(busy["queued"], 1, "only what this host may take");
    assert_eq!(busy["last_job"]["id"], first);
    assert_eq!(busy["last_job"]["state"], "running");
    assert!(!busy.to_string().contains(claim["nonce"].as_str().unwrap()));

    host.finishes(&app, &claim).await;
    advance(&app, 61);
    let idle = &list(&app).await[0];
    assert_eq!(idle["online"], false);
    assert_eq!(idle["running"], 0);
    assert_eq!(idle["last_job"]["state"], "done");
}

// ---- storage ----------------------------------------------------------------

#[tokio::test]
async fn jobs_survive_restart() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("preci.db");
    let start = |now: i64| {
        let urls = Urls::new("http://127.0.0.1:8787").unwrap();
        let store = open_sqlite(&file).unwrap();
        App::new(store, Arc::new(ManualClock::new(now)), urls).unwrap()
    };
    let app = start(START);
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &[]).await;
    let running = laptop.ask(&app, json!({})).await;
    let queued = laptop.ask(&app, json!({})).await;
    let claim = host.claims(&app).await;
    drop(app);

    // Back within the lease: the host goes on as if nothing had happened.
    let app = start(START + 30);
    host.beat(&app, running).await.is(StatusCode::OK);
    host.finishes(&app, &claim).await;
    assert_eq!(laptop.state(&app, running).await, "done");
    assert_eq!(id(&host.claims(&app).await), queued);
    drop(app);

    // Back after it: the job runs again.
    let app = start(START + 30 + LEASE);
    assert_eq!(laptop.state(&app, queued).await, "queued");
    assert_eq!(id(&host.claims(&app).await), queued);
}

/// The Postgres client blocks, so a test may not use it on an async thread.
struct OffAsync(Arc<dyn Store>);

impl Store for OffAsync {
    fn exec(&self, sql: &str, args: &[Val]) -> anyhow::Result<u64> {
        std::thread::scope(|s| s.spawn(|| self.0.exec(sql, args)).join().unwrap())
    }

    fn query(&self, sql: &str, args: &[Val]) -> anyhow::Result<Vec<Row>> {
        std::thread::scope(|s| s.spawn(|| self.0.query(sql, args)).join().unwrap())
    }

    fn tx(&self, f: &mut dyn FnMut(&dyn Store) -> anyhow::Result<()>) -> anyhow::Result<()> {
        self.0.tx(f)
    }
}

/// Every statement of the module on Postgres, when `PRECI_TEST_POSTGRES_URL` is set (CI's Linux job
/// sets it). Also the claim race, which SQLite can't show because it takes turns.
#[test]
fn queue_works_on_postgres() {
    let Some(base) = std::env::var("PRECI_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        eprintln!("PRECI_TEST_POSTGRES_URL is not set: SQLite only");
        return;
    };
    let admin = open_postgres(&DatabaseUrl::new(&base)).expect("connect to the test Postgres");
    let schema = format!("preci_hosts_{}", std::process::id());
    admin.exec(&format!("CREATE SCHEMA {schema}"), &[]).unwrap();
    let joiner = if base.contains('?') { '&' } else { '?' };
    let url = format!("{base}{joiner}options=-c%20search_path%3D{schema}");
    let store = OffAsync(open_postgres(&DatabaseUrl::new(&url)).unwrap());
    let clock = Arc::new(ManualClock::new(START));
    let urls = Urls::new("http://127.0.0.1:8787").unwrap();
    let app = App::new(Arc::new(store), clock, urls).unwrap();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap()
            .block_on(postgres_story(app.clone()));
    }));
    drop(app);
    admin
        .exec(&format!("DROP SCHEMA {schema} CASCADE"), &[])
        .unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn postgres_story(app: App) {
    claim_race(&app, 20).await;
    let laptop = Device::new(&app);
    let host = Device::host(&app, &[REPO], &["gpu"]).await;

    let job = laptop.ask(&app, json!({"labels": ["gpu"]})).await;
    let claim = host.claims(&app).await;
    assert_eq!(id(&claim), job);
    let body = host.beat(&app, job).await.is(StatusCode::OK);
    assert_eq!(body, json!({"cancelled": false}));
    let env = host.finishes(&app, &claim).await;
    host.report(&app, job, &env, report())
        .await
        .is(StatusCode::NO_CONTENT);
    assert_eq!(laptop.state(&app, job).await, "done");

    let lost = laptop.ask(&app, json!({})).await;
    for state in ["queued", "queued", "failed"] {
        host.claims(&app).await;
        advance(&app, LEASE);
        assert_eq!(laptop.state(&app, lost).await, state);
    }
    let unclaimed = laptop.ask(&app, json!({"labels": ["big"]})).await;
    advance(&app, 600);
    assert_eq!(laptop.state(&app, unclaimed).await, "failed");
    let cancelled = laptop.ask(&app, json!({})).await;
    host.claims(&app).await;
    laptop
        .cancel(&app, cancelled)
        .await
        .is(StatusCode::NO_CONTENT);
    let body = host.beat(&app, cancelled).await.is(StatusCode::OK);
    assert_eq!(body, json!({"cancelled": true}));
    assert!(!list(&app).await.is_empty());

    tokio::task::spawn_blocking(move || {
        let sub = submitted(&app, &laptop, REPO, SHA, vec![env.clone()]);
        assert_eq!(open(&app, &sub).unwrap().len(), 1);
        assert_eq!(open(&app, &sub).unwrap().len(), 1);
        let again = submitted(&app, &laptop, REPO, SHA, vec![env]);
        assert_eq!(open(&app, &again), Err(HostRefusal::Reused));
    })
    .await
    .unwrap();
}
