//! Publishing policy bundles and taking in signed results, always through the HTTP routes.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use preci_attest::SESSION_TYPE;
use preci_attest::bundle::{BUNDLE_SCHEMA, BundlePayload, open_bundle, sign_bundle};
use preci_attest::dsse::{self, Envelope};
use preci_attest::keys::SecretKey;
use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, Platform, RUN_TYPE, RunPredicate, RunResult, sign_run,
};
use preci_core::config::Os;
use preci_core::report::{Compliance, GuardFlag, GuardRule};
use preci_server::bundles::{MAX_VERSION_JUMP, Published};
use preci_server::clock::ManualClock;
use preci_server::intake::{Refusal, newest_for};
use preci_server::jobs::Job;
use preci_server::settings::{DatabaseUrl, Urls};
use preci_server::store::{Row, Store, Val, open_postgres};
use preci_server::testutil::{
    START, admin_cookie, advance, device_session, outcome, setup_token, test_app, user_cookie,
};
use preci_server::{App, bundles, router, vals};
use serde_json::{Value, json};
use tower::ServiceExt;

const DAY: i64 = 24 * 3600;
const REPO: &str = "github.com/acme/app";
const SHA: &str = "1111111111111111111111111111111111111111";
const OTHER_SHA: &str = "2222222222222222222222222222222222222222";
const ORG_YML: &str =
    "name: acme\nallow:\n  - [npm, test]\nchecks:\n  test:\n    run: [npm, test]\n";

// ---- helpers ----------------------------------------------------------------

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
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
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body: if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    }
}

fn payload(version: u64) -> BundlePayload {
    BundlePayload {
        schema: BUNDLE_SCHEMA,
        org: "acme".into(),
        server: None,
        version,
        issued_at: START,
        expires_at: START + 30 * DAY,
        source_commit: OTHER_SHA.into(),
        files: BTreeMap::from([("org.yml".to_string(), ORG_YML.to_string())]),
    }
}

async fn register(app: &App, key: &SecretKey) {
    bundles::add_key(app, &key.public(), None).unwrap();
}

async fn publish(app: &App, env: &Envelope) -> Answer {
    let body = serde_json::to_value(env).unwrap();
    call(app, Method::PUT, "/api/v1/bundles", &[], body).await
}

struct Device {
    key: SecretKey,
    id: String,
    bearer: String,
}

impl Device {
    fn new(app: &App) -> Self {
        let (key, token) = device_session(app);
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

    async fn post(&self, app: &App, path: &str, body: Value) -> Answer {
        let auth = [("authorization", self.bearer.as_str())];
        call(app, Method::POST, path, &auth, body).await
    }

    async fn ask_nonce(&self, app: &App, repo: &str, commit: &str) -> Answer {
        let body = json!({"repo": repo, "commit": commit});
        self.post(app, "/api/v1/nonces", body).await
    }

    async fn nonce(&self, app: &App) -> String {
        let answer = self.ask_nonce(app, REPO, SHA).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        answer.body["nonce"].as_str().unwrap().to_string()
    }

    /// A passing run under bundle 7.
    fn run(&self, nonce: &str) -> RunPredicate {
        RunPredicate {
            nonce: nonce.into(),
            device_id: self.id.clone(),
            base_commit: OTHER_SHA.into(),
            tree: "3333333333333333333333333333333333333333".into(),
            config_hash: "abc".into(),
            config_format: CONFIG_FORMAT,
            bundle_version: 7,
            compliance: Compliance::Compliant,
            result: RunResult::Passed,
            checks: vec![CheckOutcome {
                toolchain: None,
                name: "test".into(),
                status: Outcome::Passed,
                required: true,
                duration_ms: 1200,
                eval: None,
                quarantined: vec![],
            }],
            guard: vec![],
            platform: Platform {
                os: Os::Linux,
                arch: "x86_64".into(),
                toolchain: BTreeMap::new(),
            },
            agent: None,
            preci_version: "0.2.0".into(),
            started_at: START,
            finished_at: START + 2,
            host_runs: vec![],
        }
    }

    fn sign(&self, run: &RunPredicate) -> Envelope {
        sign_run(REPO, SHA, run, &self.key)
    }

    async fn submit(&self, app: &App, env: &Envelope) -> Answer {
        self.submit_with(app, env, "1 passed").await
    }

    async fn submit_with(&self, app: &App, env: &Envelope, digest: &str) -> Answer {
        let body = json!({"envelope": env, "digest": digest});
        self.post(app, "/api/v1/attestations", body).await
    }

    async fn accepted(&self, app: &App, env: &Envelope) {
        let answer = self.submit(app, env).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        assert_eq!(answer.body["accepted"], true, "{}", answer.body);
        assert_eq!(answer.body["reason"], Value::Null);
    }

    /// Submits, and checks that it was refused for `why` and that nothing of it was kept.
    async fn refused(&self, app: &App, env: &Envelope, why: Refusal) {
        let before = kept(app);
        let answer = self.submit(app, env).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        assert_eq!(answer.body["accepted"], false, "expected {why:?}");
        let (what, next) = why.message();
        let reason = answer.body["reason"].as_str().unwrap();
        assert!(reason.starts_with(&what), "expected {why:?}: {reason}");
        assert!(reason.ends_with(&format!("`{next}`.")), "{reason}");
        assert_eq!(kept(app), before, "a refused submission leaves nothing");
    }
}

/// Every accepted submission, and every waiting job.
fn kept(app: &App) -> (i64, Vec<String>) {
    let count = app
        .store
        .query("SELECT COUNT(*) AS n FROM attestations", &[])
        .unwrap()[0]
        .int("n")
        .unwrap();
    (count, waiting(app))
}

fn waiting(app: &App) -> Vec<String> {
    app.store
        .query(
            "SELECT job FROM jobs WHERE state = 'pending' ORDER BY id",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| row.text("job").unwrap().to_string())
        .collect()
}

fn job(job: Job) -> String {
    serde_json::to_string(&job).unwrap()
}

/// A server whose newest bundle is version 7, and the key that signed it.
async fn server() -> (App, SecretKey) {
    server_on(test_app()).await
}

async fn server_on(app: App) -> (App, SecretKey) {
    let key = SecretKey::generate();
    register(&app, &key).await;
    let answer = publish(&app, &sign_bundle(&payload(7), &key)).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
    (app, key)
}

fn set_device(app: &App, device: &Device, column: &str, value: Option<i64>) {
    app.store
        .exec(
            &format!("UPDATE devices SET {column} = $1 WHERE id = $2"),
            &vals![value, &device.id],
        )
        .unwrap();
}

fn payload_of(found: anyhow::Result<Option<Published>>) -> Option<BundlePayload> {
    found.unwrap().map(|published| published.payload)
}

fn signers_of(found: anyhow::Result<Option<Published>>) -> Vec<String> {
    found.unwrap().expect("a bundle").signers
}

async fn revoke(app: &App, key: &SecretKey) {
    bundles::revoke_key(app, &key.public()).unwrap();
}

// ---- bundles ----------------------------------------------------------------

#[tokio::test]
async fn publish_then_fetch() {
    let (app, key) = server().await;
    assert_eq!(waiting(&app), [job(Job::Sweep)], "open PRs are looked at");
    let device = Device::new(&app);
    let auth = [("authorization", device.bearer.as_str())];
    let answer = call(
        &app,
        Method::GET,
        "/api/v1/bundles/latest",
        &auth,
        Value::Null,
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.headers[header::ETAG], "\"7\"");
    let env: Envelope = serde_json::from_value(answer.body).unwrap();
    let opened = open_bundle(&env, &[key.public()], START, 7).unwrap();
    assert_eq!(opened, payload(7));

    let answer = publish(&app, &sign_bundle(&payload(9), &key)).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(payload_of(bundles::latest(&app)), Some(payload(9)));
    assert_eq!(payload_of(bundles::version(&app, 7)), Some(payload(7)));
    assert_eq!(bundles::version(&app, 8).unwrap(), None);
    assert_eq!(bundles::version(&app, u64::MAX).unwrap(), None);
}

#[tokio::test]
async fn an_expired_bundle_can_still_be_read() {
    let (app, _) = server().await;
    advance(&app, 31 * DAY);
    assert_eq!(payload_of(bundles::latest(&app)), Some(payload(7)));
}

#[tokio::test]
async fn latest_needs_a_device_and_a_bundle() {
    let app = test_app();
    let path = "/api/v1/bundles/latest";
    let answer = call(&app, Method::GET, path, &[], Value::Null).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    let device = Device::new(&app);
    let auth = [("authorization", device.bearer.as_str())];
    let answer = call(&app, Method::GET, path, &auth, Value::Null).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.body["error"], "no_policy");
    assert_eq!(bundles::latest(&app).unwrap(), None);
    let answer = device.ask_nonce(&app, REPO, SHA).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.body["error"], "no_policy");
}

/// Publishes `env` and checks that it is refused and that version 7 stays the newest.
async fn publish_refused(app: &App, env: &Envelope, status: StatusCode, code: &str) -> String {
    let before = waiting(app);
    let answer = publish(app, env).await;
    assert_eq!(answer.status, status, "{}", answer.body);
    assert_eq!(answer.body["error"], code);
    assert_eq!(payload_of(bundles::latest(app)), Some(payload(7)));
    let rows = app.store.query("SELECT version FROM bundles", &[]).unwrap();
    assert_eq!(rows.len(), 1, "nothing else was stored");
    assert_eq!(waiting(app), before);
    format!("{} {}", answer.body["message"], answer.body["next"])
}

#[tokio::test]
async fn publish_rejects_unknown_key() {
    let (app, key) = server().await;
    let stranger = SecretKey::generate();
    let forged = sign_bundle(&payload(8), &stranger);
    publish_refused(&app, &forged, StatusCode::FORBIDDEN, "unknown_key").await;

    // Naming the right key doesn't help: `keyid` isn't signed.
    let mut named = forged;
    named.signatures[0].keyid = key.public().fingerprint();
    publish_refused(&app, &named, StatusCode::FORBIDDEN, "unknown_key").await;

    // Another payload under a good signature.
    let mut altered = sign_bundle(&payload(7), &key);
    altered.payload = sign_bundle(&payload(8), &key).payload;
    publish_refused(&app, &altered, StatusCode::FORBIDDEN, "unknown_key").await;

    // The right key, but signed for something else.
    let body = serde_json::to_vec(&payload(8)).unwrap();
    let other_type = dsse::sign(SESSION_TYPE, &body, &key);
    publish_refused(&app, &other_type, StatusCode::BAD_REQUEST, "bad_bundle").await;

    // A revoked key. Its earlier bundle stops counting too.
    revoke(&app, &key).await;
    let answer = publish(&app, &sign_bundle(&payload(8), &key)).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.body["error"], "unknown_key");
    assert_eq!(payload_of(bundles::latest(&app)), None);
}

#[tokio::test]
async fn a_bundle_names_its_registered_signers() {
    let (app, key) = server().await;
    let text = key.public().to_string();
    assert_eq!(
        signers_of(bundles::latest(&app)),
        std::slice::from_ref(&text)
    );
    assert_eq!(
        signers_of(bundles::version(&app, 7)),
        std::slice::from_ref(&text)
    );

    // A signature of a stranger is not a signer, whatever its `keyid` says.
    let second = SecretKey::generate();
    let mut env = sign_bundle(&payload(8), &key);
    let mut extra = sign_bundle(&payload(8), &second).signatures.remove(0);
    extra.keyid = key.public().fingerprint();
    env.signatures.insert(0, extra);
    assert_eq!(publish(&app, &env).await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        signers_of(bundles::latest(&app)),
        std::slice::from_ref(&text)
    );

    // Once registered, it is.
    register(&app, &second).await;
    let mut both = [text, second.public().to_string()];
    both.sort();
    assert_eq!(signers_of(bundles::latest(&app)), both);

    // A bundle stays while one of its signers does.
    revoke(&app, &key).await;
    assert_eq!(payload_of(bundles::latest(&app)), Some(payload(8)));
    assert_eq!(
        signers_of(bundles::latest(&app)),
        [second.public().to_string()]
    );
    assert_eq!(payload_of(bundles::version(&app, 7)), None);
    revoke(&app, &second).await;
    assert_eq!(payload_of(bundles::latest(&app)), None);
}

#[tokio::test]
async fn revoking_a_leaked_key_undoes_its_bundles() {
    let (app, good) = server().await;
    let leaked = SecretKey::generate();
    register(&app, &leaked).await;
    let mut lax = payload(9);
    lax.files.insert("org.yml".into(), "name: acme\n".into());
    let answer = publish(&app, &sign_bundle(&lax, &leaked)).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
    let device = Device::new(&app);
    let mut run = device.run(&device.nonce(&app).await);
    run.bundle_version = 9;
    app.store.exec("DELETE FROM jobs", &[]).unwrap();

    revoke(&app, &leaked).await;
    assert_eq!(waiting(&app), [job(Job::Sweep)], "open PRs are looked at");
    assert_eq!(payload_of(bundles::latest(&app)), Some(payload(7)));
    assert_eq!(payload_of(bundles::version(&app, 9)), None);
    let auth = [("authorization", device.bearer.as_str())];
    let path = "/api/v1/bundles/latest";
    let answer = call(&app, Method::GET, path, &auth, Value::Null).await;
    assert_eq!(answer.headers[header::ETAG], "\"7\"");
    // A run under the lax policy doesn't count, and new runs get the good one.
    let env = device.sign(&run);
    device.refused(&app, &env, Refusal::Stale).await;
    let answer = device.ask_nonce(&app, REPO, SHA).await;
    assert_eq!(answer.body["bundle_version"], 7);

    // The real releases go on, also under a number that the leaked key used.
    for version in [8, 9] {
        let answer = publish(&app, &sign_bundle(&payload(version), &good)).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
        assert_eq!(payload_of(bundles::latest(&app)), Some(payload(version)));
    }
}

#[tokio::test]
async fn publish_rejects_a_huge_version_jump() {
    let (app, key) = server().await;
    let limit = MAX_VERSION_JUMP as u64;
    for version in [7 + limit + 1, i64::MAX as u64] {
        let env = sign_bundle(&payload(version), &key);
        let said = publish_refused(&app, &env, StatusCode::CONFLICT, "version_jump").await;
        assert!(said.contains("PRECI_VERSION_BASE"), "{said}");
    }
    let leaked = SecretKey::generate();
    register(&app, &leaked).await;
    let env = sign_bundle(&payload(7 + limit), &leaked);
    assert_eq!(publish(&app, &env).await.status, StatusCode::NO_CONTENT);
    revoke(&app, &leaked).await;
    // Laptops may have seen the bad version, so the next real one has to be able to pass it.
    let env = sign_bundle(&payload(7 + limit + 1), &key);
    assert_eq!(publish(&app, &env).await.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn revoking_a_key_again_keeps_the_first_time() {
    let (app, key) = server().await;
    let stranger = SecretKey::generate().public();
    let (status, body) = outcome(bundles::revoke_key(&app, &stranger));
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "unknown_key");
    // Twice is fine, and the first time stays.
    for _ in 0..2 {
        revoke(&app, &key).await;
        let rows = app
            .store
            .query("SELECT revoked_at FROM bundle_keys", &[])
            .unwrap();
        assert_eq!(rows[0].int("revoked_at").unwrap(), START);
        advance(&app, 1);
    }
}

#[tokio::test]
async fn publish_rejects_same_or_older_version() {
    let (app, key) = server().await;
    for version in [7, 6, 0] {
        let env = sign_bundle(&payload(version), &key);
        publish_refused(&app, &env, StatusCode::CONFLICT, "old_version").await;
    }
    let mut changed = payload(7);
    changed.files.insert("README.md".into(), "new".into());
    let env = sign_bundle(&changed, &key);
    publish_refused(&app, &env, StatusCode::CONFLICT, "old_version").await;
    // A version the database can't hold.
    let env = sign_bundle(&payload(u64::MAX), &key);
    publish_refused(&app, &env, StatusCode::BAD_REQUEST, "bad_bundle").await;
}

#[tokio::test]
async fn publish_rejects_policy_that_does_not_compile() {
    let (app, key) = server().await;
    // Can't be read.
    let mut broken = payload(8);
    broken.files.insert("org.yml".into(), "name: [".into());
    let env = sign_bundle(&broken, &key);
    let said = publish_refused(
        &app,
        &env,
        StatusCode::UNPROCESSABLE_ENTITY,
        "policy_broken",
    )
    .await;
    assert!(said.contains("org.yml"), "{said}");
    // Can be read, but breaks a rule: the command isn't on the allow list.
    let mut refused = payload(8);
    let evil = ORG_YML.replace("run: [npm, test]", "run: [curl, evil.test]");
    refused.files.insert("org.yml".into(), evil);
    let env = sign_bundle(&refused, &key);
    let said = publish_refused(
        &app,
        &env,
        StatusCode::UNPROCESSABLE_ENTITY,
        "policy_broken",
    )
    .await;
    assert!(said.contains("curl evil.test"), "{said}");
}

#[tokio::test]
async fn publish_rejects_expired() {
    let (app, key) = server().await;
    let mut old = payload(8);
    old.expires_at = START;
    let env = sign_bundle(&old, &key);
    publish_refused(&app, &env, StatusCode::BAD_REQUEST, "bundle_expired").await;
}

#[tokio::test]
async fn only_the_setup_link_adds_bundle_keys_over_the_network() {
    let app = test_app();
    let path = "/api/v1/bundle-keys";
    let key = SecretKey::generate();
    let body = json!({"public_key": key.public().to_string()});
    let origin = app.urls.origin();
    let count = || {
        let rows = app.store.query("SELECT public_key FROM bundle_keys", &[]);
        rows.unwrap().len()
    };

    let user = user_cookie(&app);
    let admin = admin_cookie(&app);
    let device = Device::new(&app);
    let setup = format!("Bearer {}", setup_token(&app));
    for (auth, status) in [
        (vec![("origin", origin.as_str())], StatusCode::UNAUTHORIZED),
        (
            vec![("cookie", user.as_str()), ("origin", &origin)],
            StatusCode::UNAUTHORIZED,
        ),
        (
            vec![("cookie", admin.as_str()), ("origin", &origin)],
            StatusCode::UNAUTHORIZED,
        ),
        (
            vec![("authorization", device.bearer.as_str())],
            StatusCode::UNAUTHORIZED,
        ),
    ] {
        let answer = call(&app, Method::POST, path, &auth, body.clone()).await;
        assert_eq!(answer.status, status, "{}", answer.body);
        assert_eq!(count(), 0);
    }

    // The setup link ends with the first admin, who carries on.
    let auth = [("authorization", setup.as_str())];
    let answer = call(&app, Method::POST, path, &auth, body.clone()).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    assert_eq!(count(), 0);
    app.store.exec("UPDATE users SET admin = 0", &[]).unwrap();

    for bad in [
        json!({"public_key": "ed25519:zz"}),
        json!({"public_key": key.expose_text()}),
        json!({}),
    ] {
        let answer = call(&app, Method::POST, path, &auth, bad).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        let said = answer.body.to_string();
        assert!(!said.contains(&key.expose_text()), "never repeats a secret");
        assert_eq!(count(), 0);
    }
    // Twice is fine.
    for _ in 0..2 {
        let answer = call(&app, Method::POST, path, &auth, body.clone()).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
        assert_eq!(count(), 1);
    }
    // A revoked key doesn't come back, and the answer says so.
    app.store
        .exec("UPDATE bundle_keys SET revoked_at = $1", &vals![START])
        .unwrap();
    let answer = call(&app, Method::POST, path, &auth, body).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert_eq!(answer.body["error"], "key_revoked");
}

#[tokio::test]
async fn publish_rejects_a_bundle_for_another_org_or_server() {
    let (app, key) = server().await;
    let refused = async |bundle: BundlePayload, code: &str| {
        let env = sign_bundle(&bundle, &key);
        publish_refused(&app, &env, StatusCode::CONFLICT, code).await
    };

    // The bundle says one org and its org.yml another.
    let mut mixed = payload(8);
    mixed.org = "globex".into();
    refused(mixed.clone(), "wrong_org").await;
    // Both agree, but this server's policy is for acme.
    let other = ORG_YML.replace("acme", "globex");
    mixed.files.insert("org.yml".into(), other);
    let said = refused(mixed, "wrong_org").await;
    assert!(said.contains("globex") && said.contains("acme"), "{said}");

    // The bundle of a test server that knows the same key.
    let mut test = payload(8);
    test.server = Some("https://preci-test.acme.test".into());
    let said = refused(test, "wrong_server").await;
    assert!(said.contains("https://preci-test.acme.test"), "{said}");

    let mut own = payload(8);
    own.server = Some(format!("{}/", app.urls.public));
    let answer = publish(&app, &sign_bundle(&own, &key)).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
}

#[tokio::test]
async fn publish_rejects_a_strange_lifetime() {
    let (app, key) = server().await;
    let bad = StatusCode::BAD_REQUEST;
    for (issued_at, expires_at) in [
        (START, START + 91 * DAY),
        (START, i64::MAX),
        (i64::MIN, START + DAY),
        // Issued in the future, by more than clocks differ.
        (START + 3600, START + 30 * DAY),
        // Expires before it was issued.
        (START + 60, START + 30),
    ] {
        let mut bundle = payload(8);
        (bundle.issued_at, bundle.expires_at) = (issued_at, expires_at);
        publish_refused(&app, &sign_bundle(&bundle, &key), bad, "bad_lifetime").await;
    }
    let mut ahead = payload(8);
    ahead.issued_at = START + 120;
    let answer = publish(&app, &sign_bundle(&ahead, &key)).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
}

#[tokio::test]
async fn publish_rejects_a_pile_of_signatures() {
    let (app, key) = server().await;
    let mut env = sign_bundle(&payload(8), &key);
    for _ in 0..3 {
        let more = sign_bundle(&payload(8), &SecretKey::generate());
        env.signatures.extend(more.signatures);
    }
    publish_refused(&app, &env, StatusCode::BAD_REQUEST, "bad_bundle").await;
    env.signatures.truncate(3);
    let answer = publish(&app, &env).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
}

/// Nobody has to log in to publish, so strangers can send as much as they like.
#[tokio::test]
async fn strangers_cannot_keep_the_server_busy() {
    let (app, key) = server().await;
    // One router, as in a running server.
    let routes = router(app.clone());
    let send = async |env: &Envelope| {
        let request = Request::builder()
            .method(Method::PUT)
            .uri("/api/v1/bundles")
            .body(Body::from(serde_json::to_string(env).unwrap()))
            .unwrap();
        routes.clone().oneshot(request).await.unwrap().status()
    };
    // Real releases don't use up the limit.
    for version in 8..108 {
        let status = send(&sign_bundle(&payload(version), &key)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{version}");
    }
    let forged = sign_bundle(&payload(200), &SecretKey::generate());
    let mut refused = 0;
    while send(&forged).await == StatusCode::FORBIDDEN {
        refused += 1;
        assert!(refused < 1000, "there is no limit");
    }
    assert!(
        refused >= 10,
        "{refused}: a wrong key may be tried a few times"
    );
    assert_eq!(send(&forged).await, StatusCode::TOO_MANY_REQUESTS);
    advance(&app, 60);
    assert_eq!(send(&forged).await, StatusCode::FORBIDDEN);
    let status = send(&sign_bundle(&payload(200), &key)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

// ---- nonces -----------------------------------------------------------------

#[tokio::test]
async fn nonce_names_the_bundle_and_lasts_an_hour() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let answer = device.ask_nonce(&app, "Acme/App", SHA).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(answer.body["bundle_version"], 7);
    assert_eq!(answer.body["expires_at"], START + 3600);
    let nonce = answer.body["nonce"].as_str().unwrap();
    assert_eq!(nonce.len(), 64, "32 random bytes");
    assert_ne!(nonce, device.nonce(&app).await);
    // The same repo under its other name.
    device
        .accepted(&app, &device.sign(&device.run(nonce)))
        .await;
}

#[tokio::test]
async fn nonce_needs_a_real_repo_and_commit() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    for (repo, commit) in [
        ("app", SHA),
        ("../..", SHA),
        (REPO, "main"),
        (REPO, "1111111"),
        (REPO, "zz11111111111111111111111111111111111111"),
    ] {
        let answer = device.ask_nonce(&app, repo, commit).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{repo} {commit}");
    }
    let answer = device
        .post(&app, "/api/v1/nonces", json!({"repo": REPO}))
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.body["error"], "bad_request");
    let auth = [];
    let body = json!({"repo": REPO, "commit": SHA});
    let answer = call(&app, Method::POST, "/api/v1/nonces", &auth, body).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    let rows = app.store.query("SELECT nonce FROM nonces", &[]).unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn nonce_is_only_for_repos_on_this_servers_github() {
    let (mut app, _) = server().await;
    let device = Device::new(&app);
    // What an SSH alias in `~/.ssh/config` makes of `git@github-work:acme/app`.
    let answer = device
        .ask_nonce(&app, "git@github-work:acme/app", SHA)
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.body);
    assert_eq!(answer.body["error"], "wrong_host");
    let said = answer.body["message"].as_str().unwrap();
    assert!(
        said.contains("`github-work`") && said.contains("`github.com`"),
        "{said}"
    );
    let rows = app.store.query("SELECT nonce FROM nonces", &[]).unwrap();
    assert!(rows.is_empty());

    app.urls.github = "https://GitHub.acme.test:8443".into();
    let answer = device.ask_nonce(&app, REPO, SHA).await;
    assert_eq!(answer.body["error"], "wrong_host");
    let own = "github.acme.test/acme/app";
    let answer = device.ask_nonce(&app, own, SHA).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
}

#[tokio::test]
async fn no_nonce_for_an_expired_policy() {
    let (app, key) = server().await;
    let mut short = payload(8);
    short.expires_at = START + 60;
    publish(&app, &sign_bundle(&short, &key)).await;
    let device = Device::new(&app);
    advance(&app, 60);
    // Told now, and not after the whole run.
    let answer = device.ask_nonce(&app, REPO, SHA).await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.body);
    assert_eq!(answer.body["error"], "bundle_expired");
    let next = answer.body["next"].as_str().unwrap();
    assert!(next.contains("release workflow"), "{next}");
}

#[tokio::test]
async fn nonces_do_not_pile_up() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let count = || {
        let rows = app.store.query("SELECT COUNT(*) AS n FROM nonces", &[]);
        rows.unwrap()[0].int("n").unwrap()
    };
    let mut given = 0;
    let answer = loop {
        let answer = device.ask_nonce(&app, REPO, SHA).await;
        if answer.status != StatusCode::OK {
            break answer;
        }
        given += 1;
        assert!(given < 1000, "there is no limit");
    };
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(answer.body["error"], "too_many_runs");
    assert!(given >= 100, "{given}: agents start many runs");
    assert_eq!(count(), given);
    // Another device isn't held up.
    let other = Device::new(&app);
    other.nonce(&app).await;

    // The limit is about runs that could still come in, and old rows go away.
    app.store
        .exec("UPDATE tokens SET expires_at = $1", &vals![START + 9 * DAY])
        .unwrap();
    advance(&app, 3600);
    device.nonce(&app).await;
    assert_eq!(
        count(),
        given + 2,
        "a late result still gets the right answer"
    );
    advance(&app, 2 * DAY);
    device.nonce(&app).await;
    assert_eq!(count(), 1);
}

// ---- attestations -----------------------------------------------------------

/// [`sign_run`] leaves the messages out, so this takes a changed client.
#[tokio::test]
async fn guard_messages_are_refused() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let mut run = device.run(&device.nonce(&app).await);
    run.guard = vec![GuardFlag {
        rule: GuardRule::ProtectedFileEdited,
        file: Some("ci/deploy.sh".into()),
        line: None,
        message: String::new(),
    }];
    let signed = device.sign(&run);
    let clean = dsse::verify(&signed, RUN_TYPE, &[device.key.public()]).unwrap();
    let mut statement: Value = serde_json::from_slice(&clean).unwrap();
    statement["predicate"]["guard"][0]["message"] = json!("let password = 1;");
    let env = dsse::sign(RUN_TYPE, statement.to_string().as_bytes(), &device.key);
    device.refused(&app, &env, Refusal::GuardText).await;
    nonce_is_gone(&app, &device, &run).await;

    run.nonce = device.nonce(&app).await;
    device.accepted(&app, &device.sign(&run)).await;
}

#[tokio::test]
async fn good_attestation_accepted() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let run = device.run(&device.nonce(&app).await);
    let answer = device.submit(&app, &device.sign(&run)).await;
    assert_eq!(
        answer.body,
        json!({
            "accepted": true,
            "reason": null,
            "url": format!("https://github.com/acme/app/commit/{SHA}"),
        })
    );
    let evaluate = job(Job::Evaluate {
        repo: REPO.into(),
        sha: SHA.into(),
    });
    assert!(waiting(&app).contains(&evaluate));

    let newest = newest_for(&app, REPO, SHA).unwrap().unwrap();
    assert_eq!(newest.device_id, device.id);
    assert_eq!(newest.received_at, START);
    assert_eq!(newest.statement.repo, REPO);
    assert_eq!(newest.statement.commit, SHA);
    assert_eq!(newest.statement.predicate, run);
    // Also under the repo's short name, and for nothing else.
    assert!(newest_for(&app, "Acme/App", SHA).unwrap().is_some());
    assert!(newest_for(&app, REPO, OTHER_SHA).unwrap().is_none());
    assert!(
        newest_for(&app, "github.com/acme/api", SHA)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn the_newest_submission_counts() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let passed = device.run(&device.nonce(&app).await);
    let mut failed = device.run(&device.nonce(&app).await);
    failed.result = RunResult::Failed;
    device.accepted(&app, &device.sign(&passed)).await;
    device.accepted(&app, &device.sign(&failed)).await;
    let newest = newest_for(&app, REPO, SHA).unwrap().unwrap();
    assert_eq!(newest.statement.predicate, failed);
}

#[tokio::test]
async fn forged_signature() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let other = Device::new(&app);
    let run = device.run(&device.nonce(&app).await);
    let bad = Refusal::BadSignature;

    // Signed by a stranger, and by another enrolled device.
    let stranger = SecretKey::generate();
    let env = sign_run(REPO, SHA, &run, &stranger);
    device.refused(&app, &env, bad).await;
    let env = sign_run(REPO, SHA, &run, &other.key);
    device.refused(&app, &env, bad).await;

    // Naming the right key doesn't help.
    let mut env = sign_run(REPO, SHA, &run, &stranger);
    env.signatures[0].keyid = device.key.public().fingerprint();
    device.refused(&app, &env, bad).await;

    // A failed run turned into a passed one after signing.
    let mut failed = run.clone();
    failed.result = RunResult::Failed;
    let mut env = device.sign(&failed);
    env.payload = device.sign(&run).payload;
    device.refused(&app, &env, bad).await;

    // No signature, and a signature made for another purpose.
    let mut env = device.sign(&run);
    env.signatures.clear();
    device.refused(&app, &env, bad).await;
    let env = dsse::sign(SESSION_TYPE, b"{}", &device.key);
    device.refused(&app, &env, bad).await;
    let mut env = dsse::sign(SESSION_TYPE, b"{}", &device.key);
    env.payload_type = RUN_TYPE.into();
    device.refused(&app, &env, bad).await;

    assert!(newest_for(&app, REPO, SHA).unwrap().is_none());
    // A forger can't use up the nonce of a real run.
    device.accepted(&app, &device.sign(&run)).await;
}

#[tokio::test]
async fn attestation_without_login_is_refused() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let env = device.sign(&device.run(&device.nonce(&app).await));
    let body = json!({"envelope": env, "digest": ""});
    let before = kept(&app);
    let answer = call(&app, Method::POST, "/api/v1/attestations", &[], body).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    let answer = device
        .post(&app, "/api/v1/attestations", json!({"envelope": 1}))
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(kept(&app), before);
}

#[tokio::test]
async fn replayed_nonce() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let env = device.sign(&device.run(&device.nonce(&app).await));
    device.accepted(&app, &env).await;
    device.refused(&app, &env, Refusal::UsedNonce).await;
    // Also with another result under the same nonce.
    let first = newest_for(&app, REPO, SHA).unwrap().unwrap();
    let mut other = first.statement.predicate;
    other.finished_at += 1;
    let env = device.sign(&other);
    device.refused(&app, &env, Refusal::UsedNonce).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replayed_nonce_at_the_same_time() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    for round in 1..=10 {
        let env = device.sign(&device.run(&device.nonce(&app).await));
        let (a, b, c, d) = tokio::join!(
            device.submit(&app, &env),
            device.submit(&app, &env),
            device.submit(&app, &env),
            device.submit(&app, &env),
        );
        let accepted = [a, b, c, d]
            .iter()
            .filter(|answer| answer.body["accepted"] == true)
            .count();
        assert_eq!(accepted, 1);
        assert_eq!(kept(&app).0, round);
    }
}

#[tokio::test]
async fn wrong_repo() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    for repo in ["github.com/acme/api", "gitlab.com/acme/app", "", "app"] {
        let run = device.run(&device.nonce(&app).await);
        let env = sign_run(repo, SHA, &run, &device.key);
        device.refused(&app, &env, Refusal::WrongRepo).await;
        nonce_is_gone(&app, &device, &run).await;
    }
    let api = newest_for(&app, "github.com/acme/api", SHA).unwrap();
    assert!(api.is_none());
}

#[tokio::test]
async fn wrong_commit() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    for commit in [OTHER_SHA, "", "1111111"] {
        let run = device.run(&device.nonce(&app).await);
        let env = sign_run(REPO, commit, &run, &device.key);
        device.refused(&app, &env, Refusal::WrongCommit).await;
        nonce_is_gone(&app, &device, &run).await;
    }
    assert!(newest_for(&app, REPO, OTHER_SHA).unwrap().is_none());
}

#[tokio::test]
async fn other_device_nonce() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let other = Device::new(&app);
    // The other device's nonce, in a run that this device signed.
    let run = device.run(&other.nonce(&app).await);
    let env = device.sign(&run);
    device.refused(&app, &env, Refusal::WrongDevice).await;
    // Its own nonce, in a run that names the other device.
    let mut run = device.run(&device.nonce(&app).await);
    run.device_id = other.id.clone();
    let env = device.sign(&run);
    device.refused(&app, &env, Refusal::WrongDevice).await;
    run.device_id = device.id.clone();
    nonce_is_gone(&app, &device, &run).await;
}

#[tokio::test]
async fn expired_nonce() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let late = device.run(&device.nonce(&app).await);
    advance(&app, 1);
    let in_time = device.run(&device.nonce(&app).await);
    // One second before the end is fine; the end isn't. The login lasts as long as the nonce.
    app.store
        .exec("UPDATE tokens SET expires_at = $1", &vals![START + DAY])
        .unwrap();
    advance(&app, 3599);
    device.accepted(&app, &device.sign(&in_time)).await;
    let env = device.sign(&late);
    device.refused(&app, &env, Refusal::ExpiredNonce).await;
}

#[tokio::test]
async fn made_up_nonce() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    for nonce in ["", "abc", "a\0b", &"0".repeat(64)] {
        let env = device.sign(&device.run(nonce));
        device.refused(&app, &env, Refusal::UnknownNonce).await;
    }
}

#[tokio::test]
async fn revoked_or_suspended_device_refused() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let env = device.sign(&device.run(&device.nonce(&app).await));

    // A suspended device is told why.
    set_device(&app, &device, "suspended_at", Some(START));
    device.refused(&app, &env, Refusal::DeviceInactive).await;
    let answer = device.ask_nonce(&app, REPO, SHA).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.body["error"], "device_inactive");

    // A revoked one can't even log in.
    set_device(&app, &device, "suspended_at", None);
    set_device(&app, &device, "revoked_at", Some(START));
    let before = kept(&app);
    let answer = device.submit(&app, &env).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(kept(&app), before);
    assert!(newest_for(&app, REPO, SHA).unwrap().is_none());
}

#[tokio::test]
async fn no_device_of_a_suspended_person_is_heard() {
    let (app, _) = server().await;
    let (suspended, spare, colleague) = (Device::new(&app), Device::new(&app), Device::new(&app));
    app.store
        .exec(
            "UPDATE devices SET user_id = (SELECT user_id FROM devices WHERE id = $1) WHERE id = $2",
            &vals![&suspended.id, &spare.id],
        )
        .unwrap();
    let env = spare.sign(&spare.run(&spare.nonce(&app).await));
    set_device(&app, &suspended, "suspended_at", Some(START));
    // Revoking the suspended one changes nothing.
    for revoked in [None, Some(START)] {
        set_device(&app, &suspended, "revoked_at", revoked);
        spare.refused(&app, &env, Refusal::DeviceInactive).await;
        let answer = spare.ask_nonce(&app, REPO, SHA).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        let said = answer.body["message"].as_str().unwrap();
        assert!(said.contains("another one of yours"), "{said}");
    }
    colleague.nonce(&app).await;
}

#[tokio::test]
async fn modified_policy() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let mut run = device.run(&device.nonce(&app).await);
    run.compliance = Compliance::Modified;
    device.accepted(&app, &device.sign(&run)).await;
    // The label is there for the decision, which never lets it pass.
    let newest = newest_for(&app, REPO, SHA).unwrap().unwrap();
    assert_eq!(newest.statement.predicate.compliance, Compliance::Modified);
    let rows = app
        .store
        .query("SELECT compliance, result FROM attestations", &[])
        .unwrap();
    assert_eq!(rows[0].text("compliance").unwrap(), "modified");
    assert_eq!(rows[0].text("result").unwrap(), "PASSED");
}

#[tokio::test]
async fn bundle_published_mid_run_is_ok() {
    let (app, key) = server().await;
    let device = Device::new(&app);
    let old = device.run(&device.nonce(&app).await);
    let mut new = device.run(&device.nonce(&app).await);
    publish(&app, &sign_bundle(&payload(8), &key)).await;
    device.accepted(&app, &device.sign(&old)).await;
    // The run may also have picked up the new one.
    new.bundle_version = 8;
    device.accepted(&app, &device.sign(&new)).await;
}

#[tokio::test]
async fn older_bundle_than_nonce_is_stale() {
    let (app, key) = server().await;
    publish(&app, &sign_bundle(&payload(8), &key)).await;
    let device = Device::new(&app);
    // Older, none at all, and versions this server never had.
    for version in [7, 0, 9, u64::MAX] {
        let mut run = device.run(&device.nonce(&app).await);
        run.bundle_version = version;
        let env = device.sign(&run);
        device.refused(&app, &env, Refusal::Stale).await;
        run.bundle_version = 8;
        nonce_is_gone(&app, &device, &run).await;
    }
}

#[tokio::test]
async fn expired_bundle_is_refused() {
    let (app, key) = server().await;
    let mut short = payload(8);
    short.expires_at = START + 60;
    publish(&app, &sign_bundle(&short, &key)).await;
    let device = Device::new(&app);
    let mut run = device.run(&device.nonce(&app).await);
    run.bundle_version = 8;
    advance(&app, 60);
    let env = device.sign(&run);
    device.refused(&app, &env, Refusal::ExpiredBundle).await;
    nonce_is_gone(&app, &device, &run).await;
}

#[tokio::test]
async fn other_config_format_says_update() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let mut run = device.run(&device.nonce(&app).await);
    run.config_format = CONFIG_FORMAT + 1;
    // A newer preci may also label the run differently; the version comes first.
    run.compliance = Compliance::Modified;
    let env = device.sign(&run);
    device.refused(&app, &env, Refusal::OtherFormat).await;
    run.config_format = CONFIG_FORMAT;
    nonce_is_gone(&app, &device, &run).await;

    // A statement so new that it can't be read.
    let env = dsse::sign(RUN_TYPE, br#"{"_type":"new"}"#, &device.key);
    device.refused(&app, &env, Refusal::OtherFormat).await;

    let (what, _) = Refusal::OtherFormat.message();
    assert!(what.contains("Update preci"), "{what}");
    for blame in ["edit", "modified", "changed"] {
        assert!(!what.contains(blame), "{what}");
    }
}

#[tokio::test]
async fn digest_over_1600_chars_is_cut() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let env = device.sign(&device.run(&device.nonce(&app).await));
    // Characters, not bytes. Postgres can't store a NUL.
    let digest = format!("\0{}", "é".repeat(5000));
    let answer = device.submit_with(&app, &env, &digest).await;
    assert_eq!(answer.body["accepted"], true, "{}", answer.body);
    let rows = app
        .store
        .query("SELECT digest FROM attestations", &[])
        .unwrap();
    assert_eq!(rows[0].text("digest").unwrap(), "é".repeat(1600));
}

/// After a refusal, a correct run with the same nonce is refused too.
async fn nonce_is_gone(app: &App, device: &Device, good: &RunPredicate) {
    let env = device.sign(good);
    device.refused(app, &env, Refusal::UsedNonce).await;
}

#[tokio::test]
async fn refused_nonce_is_still_consumed() {
    let (app, _) = server().await;
    let device = Device::new(&app);
    let run = device.run(&device.nonce(&app).await);
    let env = sign_run("acme/api", SHA, &run, &device.key);
    device.refused(&app, &env, Refusal::WrongRepo).await;
    nonce_is_gone(&app, &device, &run).await;
    assert!(newest_for(&app, REPO, SHA).unwrap().is_none());
    // A new nonce works.
    let run = device.run(&device.nonce(&app).await);
    device.accepted(&app, &device.sign(&run)).await;
}

#[test]
fn every_refusal_says_what_to_run() {
    for refusal in [
        Refusal::BadSignature,
        Refusal::DeviceInactive,
        Refusal::UnknownNonce,
        Refusal::UsedNonce,
        Refusal::ExpiredNonce,
        Refusal::WrongRepo,
        Refusal::WrongCommit,
        Refusal::WrongDevice,
        Refusal::Stale,
        Refusal::OtherFormat,
        Refusal::ExpiredBundle,
        Refusal::GuardText,
    ] {
        let (what, next) = refusal.message();
        assert!(what.ends_with('.'), "{what}");
        assert!(next.starts_with("preci "), "{next}");
    }
}

// ---- Postgres ---------------------------------------------------------------

/// Postgres calls block, which panics on an async thread. The server makes them inside
/// `blocking`; this lets the tests' own queries work too.
struct OffAsync(Arc<dyn Store>);

impl Store for OffAsync {
    fn exec(&self, sql: &str, args: &[Val]) -> anyhow::Result<u64> {
        std::thread::scope(|s| s.spawn(|| self.0.exec(sql, args)).join().unwrap())
    }

    fn query(&self, sql: &str, args: &[Val]) -> anyhow::Result<Vec<Row>> {
        std::thread::scope(|s| s.spawn(|| self.0.query(sql, args)).join().unwrap())
    }

    fn tx(&self, f: &mut dyn FnMut(&dyn Store) -> anyhow::Result<()>) -> anyhow::Result<()> {
        // `f` can't go to another thread.
        tokio::task::block_in_place(|| self.0.tx(f))
    }
}

/// The other tests run on SQLite. This one runs every statement of both modules on Postgres, when
/// `PRECI_TEST_POSTGRES_URL` is set (CI's Linux job sets it).
#[test]
fn intake_works_on_postgres() {
    let Some(base) = std::env::var("PRECI_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        eprintln!("PRECI_TEST_POSTGRES_URL is not set: SQLite only");
        return;
    };
    let admin = open_postgres(&DatabaseUrl::new(&base)).expect("connect to the test Postgres");
    let schema = format!("preci_intake_{}", std::process::id());
    admin.exec(&format!("CREATE SCHEMA {schema}"), &[]).unwrap();
    let joiner = if base.contains('?') { '&' } else { '?' };
    let url = format!("{base}{joiner}options=-c%20search_path%3D{schema}");
    let store = OffAsync(open_postgres(&DatabaseUrl::new(&url)).unwrap());
    let clock = Arc::new(ManualClock::new(START));
    let urls = Urls::new("http://127.0.0.1:8787").unwrap();
    let app = App::new(Arc::new(store), clock, urls).unwrap();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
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
    let (app, key) = server_on(app).await;
    let old = sign_bundle(&payload(6), &key);
    assert_eq!(publish(&app, &old).await.status, StatusCode::CONFLICT);

    let device = Device::new(&app);
    let auth = [("authorization", device.bearer.as_str())];
    let path = "/api/v1/bundles/latest";
    let answer = call(&app, Method::GET, path, &auth, Value::Null).await;
    assert_eq!(answer.headers[header::ETAG], "\"7\"");

    let env = device.sign(&device.run("a\0b"));
    device.refused(&app, &env, Refusal::UnknownNonce).await;
    let mut stale = device.run(&device.nonce(&app).await);
    stale.bundle_version = u64::MAX;
    let env = device.sign(&stale);
    device.refused(&app, &env, Refusal::Stale).await;
    device.refused(&app, &env, Refusal::UsedNonce).await;

    let mut run = device.run(&device.nonce(&app).await);
    run.agent = Some("claude\0".into());
    let env = device.sign(&run);
    let (a, b) = tokio::join!(
        device.submit_with(&app, &env, "\0digest"),
        device.submit_with(&app, &env, "\0digest"),
    );
    let accepted = [&a, &b].map(|answer| answer.body["accepted"] == true);
    assert!(
        accepted[0] != accepted[1],
        "exactly one: {} {}",
        a.body,
        b.body
    );
    assert_eq!(kept(&app).0, 1);

    let app = tokio::task::spawn_blocking(move || {
        let newest = newest_for(&app, REPO, SHA).unwrap().unwrap();
        assert_eq!(newest.statement.predicate, run);
        assert_eq!(payload_of(bundles::latest(&app)), Some(payload(7)));
        assert_eq!(payload_of(bundles::version(&app, 7)), Some(payload(7)));
        app
    })
    .await
    .unwrap();

    let leaked = SecretKey::generate();
    register(&app, &leaked).await;
    let answer = publish(&app, &sign_bundle(&payload(8), &leaked)).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
    revoke(&app, &leaked).await;
    let answer = device.ask_nonce(&app, REPO, SHA).await;
    assert_eq!(answer.body["bundle_version"], 7);
    let answer = publish(&app, &sign_bundle(&payload(8), &key)).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
}

#[tokio::test]
async fn publish_rejects_bad_conditions_and_long_quarantines() {
    let (app, key) = server().await;
    let quarantine = |until: &str| {
        format!("quarantine: [{{repo: app, check: test, test: a, until: {until}, reason: r}}]")
    };
    let condition = ORG_YML.replace("run: [npm, test]\n", "run: [npm, test]\n    when: files.\n");
    assert_ne!(condition, ORG_YML);
    for (file, content, part) in [
        ("org.yml", condition, "`when`"),
        ("quarantine.yml", quarantine("2999-01-01"), "30 is the most"),
        ("quarantine.yml", quarantine("never"), "never"),
    ] {
        let mut bad = payload(8);
        bad.files.insert(file.into(), content);
        let env = sign_bundle(&bad, &key);
        let said = publish_refused(
            &app,
            &env,
            StatusCode::UNPROCESSABLE_ENTITY,
            "policy_broken",
        )
        .await;
        assert!(said.contains(file) && said.contains(part), "{said}");
    }
    // One that ended doesn't hold up a release.
    let mut old = payload(8);
    old.files
        .insert("quarantine.yml".into(), quarantine("2020-01-01"));
    let answer = publish(&app, &sign_bundle(&old, &key)).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
}
