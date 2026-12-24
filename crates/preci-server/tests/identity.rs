//! Sign-in, device enrollment and CLI sessions, driven over the real router.

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use base64::Engine;
use preci_attest::SESSION_TYPE;
use preci_attest::dsse::{Envelope, sign};
use preci_attest::keys::SecretKey;
use preci_server::auth::{SESSION_COOKIE, hash_secret};
use preci_server::clock::ManualClock;
use preci_server::identity::{devices, oidc};
use preci_server::settings::{DatabaseUrl, Urls};
use preci_server::store::{Row, Store, Val, open_postgres, open_sqlite};
use preci_server::testutil::{
    START, admin_cookie, admin_id, advance, device_session, outcome, setup_token, signed_in_admin,
    test_app, user_cookie,
};
use preci_server::{App, router, vals};
use preci_stubs::{StubOidc, TokenFault};
use serde_json::{Value, json};
use tower::ServiceExt;
use url::Url;

const ADMIN: &str = "admin@acme.test";
const DAY: i64 = 24 * 3600;

// RFC 7636, appendix B.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.body))
    }

    fn text(&self, field: &str) -> String {
        self.json()[field]
            .as_str()
            .unwrap_or_else(|| panic!("no {field} in {}", self.body))
            .to_string()
    }

    /// Checks the status and that the body says what happened and what next. Returns the code.
    #[track_caller]
    fn refused(&self, status: StatusCode) -> String {
        assert_eq!(self.status, status, "{}", self.body);
        assert!(!self.text("message").is_empty());
        assert!(!self.text("next").is_empty());
        self.text("error")
    }

    #[track_caller]
    fn ok(self) -> Self {
        assert!(self.status.is_success(), "{} {}", self.status, self.body);
        self
    }

    #[track_caller]
    fn location(&self) -> Url {
        assert_eq!(self.status, StatusCode::SEE_OTHER, "{}", self.body);
        Url::parse(self.headers[header::LOCATION].to_str().unwrap()).expect("a full address")
    }

    /// The `Set-Cookie` line of one cookie.
    fn set_cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .find(|line| line.starts_with(&format!("{name}=")))
    }
}

async fn send(router: Router, request: Request<Body>) -> Answer {
    let response = router.oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8(body.to_vec()).unwrap(),
    }
}

async fn get(app: &App, path: &str, cookie: &str) -> Answer {
    let request = Request::get(path)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    send(router(app.clone()), request).await
}

/// A JSON request without a login, as the CLI sends it.
async fn post(app: &App, path: &str, body: Value) -> Answer {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(router(app.clone()), request).await
}

/// A form sent by a page of `origin`.
async fn form_from(
    app: &App,
    origin: &str,
    path: &str,
    cookie: &str,
    fields: &[(&str, &str)],
) -> Answer {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, origin)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    send(router(app.clone()), request).await
}

async fn form(app: &App, path: &str, cookie: &str, fields: &[(&str, &str)]) -> Answer {
    form_from(app, &app.urls.origin(), path, cookie, fields).await
}

fn path_of(url: &Url) -> String {
    format!("{}?{}", url.path(), url.query().unwrap_or_default())
}

fn param(url: &Url, name: &str) -> String {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .unwrap_or_else(|| panic!("no {name} in {url}"))
        .1
        .into_owned()
}

// --- Web sign-in ---------------------------------------------------------------------------------

async fn setup_oidc(app: &App, issuer: &str, oidc: &StubOidc) -> Answer {
    let request = Request::post("/api/v1/setup/oidc")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", setup_token(app)),
        )
        .body(Body::from(
            json!({
                "issuer": issuer,
                "client_id": oidc.client_id(),
                "client_secret": oidc.client_secret(),
                "admin_email": ADMIN,
            })
            .to_string(),
        ))
        .unwrap();
    send(router(app.clone()), request).await
}

/// An [`Answer`] of an admin function.
fn answered((status, body): (StatusCode, Value)) -> Answer {
    Answer {
        status,
        headers: HeaderMap::new(),
        body: body.to_string(),
    }
}

async fn as_admin(app: &App, cookie: &str) -> Answer {
    answered(signed_in_admin(app, cookie).await)
}

async fn with_oidc(app: &App) -> StubOidc {
    let oidc = StubOidc::start();
    let saved = setup_oidc(app, &oidc.issuer(), &oidc).await;
    assert_eq!(saved.status, StatusCode::NO_CONTENT, "{}", saved.body);
    oidc
}

/// Follows a redirect to the sign-in provider. Returns our callback address and the cookie to send.
fn at_provider(started: &Answer) -> (Url, String) {
    let location = started.location();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .build()
        .into();
    let response = agent.get(location.as_str()).call().expect("the provider");
    let back = response.headers()["location"].to_str().unwrap();
    let cookie = started.headers[header::SET_COOKIE].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap().to_string();
    (Url::parse(back).unwrap(), cookie)
}

async fn sign_in(app: &App) -> Answer {
    let (back, cookie) = at_provider(&get(app, "/auth/login", "").await);
    get(app, &path_of(&back), &cookie).await
}

fn session_cookie(answer: &Answer) -> String {
    let line = answer.set_cookie(SESSION_COOKIE).expect("a session cookie");
    line.split(';').next().unwrap().to_string()
}

#[tokio::test]
async fn oidc_login_creates_session() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.sign_in_as(ADMIN);

    let done = sign_in(&app).await;
    assert_eq!(done.location().as_str(), "http://127.0.0.1:8787/");
    let line = done.set_cookie(SESSION_COOKIE).unwrap();
    assert!(line.contains("; HttpOnly"), "{line}");
    assert!(line.contains("; SameSite=Lax"), "{line}");
    assert!(!line.contains("Secure"), "{line}");

    // The session works, and the configured address is an admin.
    let cookie = session_cookie(&done);
    as_admin(&app, &cookie).await.ok();

    // Signing in again is the same person.
    sign_in(&app).await.location();
    let users = app.store.query("SELECT id FROM users", &[]).unwrap();
    assert_eq!(users.len(), 1);

    // Signing out ends it.
    form(&app, "/auth/logout", &cookie, &[]).await.location();
    as_admin(&app, &cookie)
        .await
        .refused(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cookies_are_secure_on_https() {
    let mut app = test_app();
    app.urls = Urls::new("https://preci.acme.test").unwrap();
    let _oidc = with_oidc(&app).await;
    let started = get(&app, "/auth/login", "").await;
    let line = started.headers[header::SET_COOKIE].to_str().unwrap();
    assert!(line.starts_with("__Host-"), "{line}");
    assert!(line.contains("; Secure"), "{line}");
    let line = sign_in(&app).await;
    let line = line.set_cookie("__Host-preci_session").unwrap();
    assert!(line.contains("; Secure"), "{line}");
}

#[tokio::test]
async fn sign_in_before_setup_says_so() {
    let app = test_app();
    let answer = get(&app, "/auth/login", "").await;
    assert_eq!(
        answer.refused(StatusCode::SERVICE_UNAVAILABLE),
        "sign_in_not_set_up"
    );
}

async fn faulty_token_is_rejected(fault: TokenFault) {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.next_token(fault);
    let answer = sign_in(&app).await;
    assert_eq!(answer.refused(StatusCode::UNAUTHORIZED), "sign_in_failed");
    assert!(answer.set_cookie(SESSION_COOKIE).is_none());
    let sessions = app.store.query("SELECT * FROM web_sessions", &[]).unwrap();
    assert!(sessions.is_empty());
}

#[tokio::test]
async fn oidc_wrong_nonce_rejected() {
    faulty_token_is_rejected(TokenFault::WrongNonce).await;
}

#[tokio::test]
async fn oidc_wrong_audience_rejected() {
    faulty_token_is_rejected(TokenFault::WrongAudience).await;
}

#[tokio::test]
async fn oidc_expired_rejected() {
    faulty_token_is_rejected(TokenFault::Expired).await;
}

#[tokio::test]
async fn oidc_bad_signature_rejected() {
    faulty_token_is_rejected(TokenFault::BadSignature).await;
}

#[tokio::test]
async fn oidc_wrong_issuer_rejected() {
    faulty_token_is_rejected(TokenFault::WrongIssuer).await;
}

#[tokio::test]
async fn sign_in_uses_pkce() {
    let app = test_app();
    let _oidc = with_oidc(&app).await;
    let at = get(&app, "/auth/login", "").await.location();
    assert_eq!(param(&at, "code_challenge_method"), "S256");
    assert_eq!(param(&at, "code_challenge").len(), 43);
}

#[tokio::test]
async fn oidc_wrong_state_rejected() {
    let app = test_app();
    let _oidc = with_oidc(&app).await;
    let (back, cookie) = at_provider(&get(&app, "/auth/login", "").await);
    let code = param(&back, "code");

    let wrong = format!("/auth/callback?code={code}&state=wrong");
    let answer = get(&app, &wrong, &cookie).await;
    assert_eq!(answer.refused(StatusCode::BAD_REQUEST), "wrong_state");

    // The right address in another browser: without the cookie, and with that browser's own.
    let answer = get(&app, &path_of(&back), "").await;
    assert_eq!(answer.refused(StatusCode::BAD_REQUEST), "wrong_state");
    let (_, other) = at_provider(&get(&app, "/auth/login", "").await);
    let answer = get(&app, &path_of(&back), &other).await;
    assert_eq!(answer.refused(StatusCode::BAD_REQUEST), "wrong_state");
}

#[tokio::test]
async fn unverified_email_is_not_admin() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.sign_in_as(ADMIN);
    oidc.email_verified(false);
    let cookie = session_cookie(&sign_in(&app).await);
    let answer = as_admin(&app, &cookie).await;
    assert_eq!(answer.refused(StatusCode::FORBIDDEN), "admin_only");
}

#[tokio::test]
async fn other_people_are_not_admin() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.sign_in_as("dev@acme.test");
    let cookie = session_cookie(&sign_in(&app).await);
    as_admin(&app, &cookie).await.refused(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn issuer_must_be_https_unless_loopback() {
    let app = test_app();
    let oidc = StubOidc::start();
    for issuer in [
        "http://id.acme.test",
        "http://127.0.0.1.evil.test",
        "ftp://127.0.0.1",
        "id.acme.test",
    ] {
        let answer = setup_oidc(&app, issuer, &oidc).await;
        let code = answer.refused(StatusCode::BAD_REQUEST);
        assert_eq!(code, "issuer_not_https", "{issuer}");
    }
    // The stub is on loopback, so plain http is fine there.
    assert_eq!(
        setup_oidc(&app, &oidc.issuer(), &oidc).await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn unreachable_provider_is_not_saved() {
    let app = test_app();
    let oidc = StubOidc::start();
    let nothing_there = format!("{}/nope", oidc.issuer());
    let answer = setup_oidc(&app, &nothing_there, &oidc).await;
    assert_eq!(answer.refused(StatusCode::BAD_REQUEST), "provider_failed");
    get(&app, "/auth/login", "")
        .await
        .refused(StatusCode::SERVICE_UNAVAILABLE);
}

// --- Browser login of the CLI (PKCE) -------------------------------------------------------------

const REDIRECT: &str = "http://127.0.0.1:49152/callback";

fn cli_fields<'a>(key: &'a str, redirect: &'a str) -> Vec<(&'static str, &'a str)> {
    vec![
        ("redirect_uri", redirect),
        ("code_challenge", CHALLENGE),
        ("code_challenge_method", "S256"),
        ("state", "cli state&1"),
        ("device_name", "Ada's laptop"),
        ("public_key", key),
    ]
}

fn cli_path(fields: &[(&str, &str)]) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    format!("/login/cli?{query}")
}

/// Agrees on the consent page and returns the one-time code.
async fn login_code(app: &App, cookie: &str, key: &SecretKey) -> String {
    let key = key.public().to_string();
    let back = form(app, "/login/cli", cookie, &cli_fields(&key, REDIRECT))
        .await
        .location();
    param(&back, "code")
}

async fn swap(app: &App, code: &str, verifier: &str) -> Answer {
    let body = json!({"code": code, "code_verifier": verifier});
    post(app, "/api/v1/login/token", body).await
}

#[tokio::test]
async fn pkce_login_enrolls_device() {
    let app = test_app();
    let _oidc = with_oidc(&app).await;
    let key = SecretKey::generate();
    let public = key.public().to_string();
    let path = cli_path(&cli_fields(&public, REDIRECT));

    // Signed out: sign in first, then come back to the same page.
    let (back, cookie) = at_provider(&get(&app, &path, "").await);
    let signed_in = get(&app, &path_of(&back), &cookie).await;
    let cookie = session_cookie(&signed_in);
    let page = get(&app, &path_of(&signed_in.location()), &cookie)
        .await
        .ok();
    assert!(page.body.contains(&key.public().fingerprint()));

    let back = form(&app, "/login/cli", &cookie, &cli_fields(&public, REDIRECT))
        .await
        .location();
    assert!(
        back.as_str()
            .starts_with("http://127.0.0.1:49152/callback?")
    );
    assert_eq!(param(&back, "state"), "cli state&1");

    let enrolled = swap(&app, &param(&back, "code"), VERIFIER).await.ok();
    assert_eq!(enrolled.json()["expires_at"], START + 30 * DAY);
    assert_eq!(enrolled.headers[header::CACHE_CONTROL], "no-store");
    new_session(&app, &enrolled.text("device_id"), &key)
        .await
        .ok();
}

#[tokio::test]
async fn consent_needs_our_own_page_and_a_login() {
    let app = test_app();
    let key = SecretKey::generate().public().to_string();
    let fields = cli_fields(&key, REDIRECT);
    let cookie = user_cookie(&app);
    form_from(&app, "https://evil.test", "/login/cli", &cookie, &fields)
        .await
        .refused(StatusCode::FORBIDDEN);
    form(&app, "/login/cli", "", &fields)
        .await
        .refused(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn code_without_verifier_rejected() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let key = SecretKey::generate();

    let code = login_code(&app, &cookie, &key).await;
    let answer = post(&app, "/api/v1/login/token", json!({"code": code})).await;
    assert_eq!(answer.refused(StatusCode::BAD_REQUEST), "invalid_request");

    for wrong in ["", CHALLENGE, "x"] {
        let code = login_code(&app, &cookie, &key).await;
        let answer = swap(&app, &code, wrong).await;
        assert_eq!(answer.refused(StatusCode::BAD_REQUEST), "invalid_grant");
        // A wrong guess uses the code up.
        swap(&app, &code, VERIFIER)
            .await
            .refused(StatusCode::BAD_REQUEST);
    }
    assert_eq!(devices(&app), 0);
}

fn devices(app: &App) -> usize {
    app.store
        .query("SELECT id FROM devices", &[])
        .unwrap()
        .len()
}

/// Sends the same request 8 times at once. Exactly one may succeed.
async fn only_one_wins(app: &App, path: &str, body: Value) {
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let (app, path, body) = (app.clone(), path.to_string(), body.clone());
            tokio::spawn(async move { post(&app, &path, body).await.status })
        })
        .collect();
    let mut won = 0;
    for task in tasks {
        let status = task.await.unwrap();
        assert!(!status.is_server_error(), "{status}");
        won += usize::from(status.is_success());
    }
    assert_eq!(won, 1, "{path}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn code_reused_rejected() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let code = login_code(&app, &cookie, &SecretKey::generate()).await;
    swap(&app, &code, VERIFIER).await.ok();
    let answer = swap(&app, &code, VERIFIER).await;
    assert_eq!(answer.refused(StatusCode::BAD_REQUEST), "invalid_grant");

    let code = login_code(&app, &cookie, &SecretKey::generate()).await;
    let body = json!({"code": code, "code_verifier": VERIFIER});
    only_one_wins(&app, "/api/v1/login/token", body).await;
}

#[tokio::test]
async fn code_older_than_60s_rejected() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let key = SecretKey::generate();
    let code = login_code(&app, &cookie, &key).await;
    advance(&app, 59);
    swap(&app, &code, VERIFIER).await.ok();
    let code = login_code(&app, &cookie, &key).await;
    advance(&app, 61);
    let answer = swap(&app, &code, VERIFIER).await;
    assert_eq!(answer.refused(StatusCode::BAD_REQUEST), "invalid_grant");
}

/// Both the page and its form refuse the request.
async fn cli_login_refused(app: &App, fields: &[(&str, &str)]) {
    let cookie = user_cookie(app);
    let page = get(app, &cli_path(fields), &cookie).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{fields:?}");
    page.refused(StatusCode::BAD_REQUEST);
    form(app, "/login/cli", &cookie, fields)
        .await
        .refused(StatusCode::BAD_REQUEST);
    // Also before sign-in, so nobody is sent through it for nothing.
    get(app, &cli_path(fields), "")
        .await
        .refused(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn plain_challenge_rejected() {
    let app = test_app();
    let key = SecretKey::generate().public().to_string();
    for (field, value) in [
        ("code_challenge_method", Some("plain")),
        ("code_challenge_method", None),
        ("code_challenge", Some("too-short")),
        ("code_challenge", None),
    ] {
        let mut fields = cli_fields(&key, REDIRECT);
        fields.retain(|(name, _)| *name != field);
        fields.extend(value.map(|value| (field, value)));
        cli_login_refused(&app, &fields).await;
    }
}

#[tokio::test]
async fn non_loopback_redirect_rejected() {
    let app = test_app();
    let key = SecretKey::generate().public().to_string();
    for bad in [
        "http://evil.test",
        "http://localhost:1",
        "http://127.0.0.1.evil.test",
        "http://127.0.0.1@evil.test/",
        "http://user@127.0.0.1:1/",
        "http://127.0.0.2:1/",
        "http://[::2]:1/",
        "https://127.0.0.1:1/",
        "http://127.0.0.1:1/#fragment",
        "javascript:alert(1)",
        "//127.0.0.1:1/",
        "",
    ] {
        cli_login_refused(&app, &cli_fields(&key, bad)).await;
    }
    let cookie = user_cookie(&app);
    for good in [
        "http://127.0.0.1:1/",
        "http://127.0.0.1:65535/callback",
        "http://[::1]:50000/callback",
    ] {
        let fields = cli_fields(&key, good);
        get(&app, &cli_path(&fields), &cookie).await.ok();
        let back = form(&app, "/login/cli", &cookie, &fields).await.location();
        assert!(back.as_str().starts_with(good), "{back}");
    }
}

#[tokio::test]
async fn consent_shows_name_and_fingerprint_escaped() {
    let app = test_app();
    let key = SecretKey::generate().public();
    let text = key.to_string();
    let mut fields = cli_fields(&text, REDIRECT);
    fields[3].1 = "\"><img src=x>";
    fields[4].1 = "<script>alert('1')</script>";
    let page = get(&app, &cli_path(&fields), &user_cookie(&app)).await.ok();
    assert!(page.body.contains("&lt;script&gt;alert(&#39;1&#39;)"));
    assert!(!page.body.contains("<script"));
    assert!(!page.body.contains("<img"));
    assert!(page.body.contains(&key.fingerprint()));
    assert!(
        page.body
            .contains("Only continue if you started this on your own machine.")
    );
    let policy = page.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(policy.contains("default-src 'none'"));
    assert!(policy.contains("frame-ancestors 'none'"));
}

#[tokio::test]
async fn misleading_device_names_rejected() {
    let app = test_app();
    let key = SecretKey::generate().public().to_string();
    let long = "x".repeat(101);
    for name in ["", "  ", "a\nb", "laptop\u{202e}gpj", &long] {
        let body = json!({"device_name": name, "public_key": key});
        let answer = post(&app, "/api/v1/login/device", body).await;
        assert_eq!(
            answer.refused(StatusCode::BAD_REQUEST),
            "invalid_request",
            "{name:?}"
        );
    }
    let body = json!({"device_name": "laptop", "public_key": "ed25519:zz"});
    post(&app, "/api/v1/login/device", body)
        .await
        .refused(StatusCode::BAD_REQUEST);
}

// --- Device codes --------------------------------------------------------------------------------

async fn device_code(app: &App, key: &SecretKey) -> (String, String) {
    let body = json!({"device_name": "build box", "public_key": key.public().to_string()});
    let started = post(app, "/api/v1/login/device", body).await.ok();
    let answer = started.json();
    assert_eq!(answer["interval"], 5);
    assert_eq!(answer["expires_in"], 900);
    assert_eq!(
        answer["verification_uri"],
        format!("{}/login/device", app.urls.public)
    );
    (started.text("device_code"), started.text("user_code"))
}

async fn poll(app: &App, code: &str) -> Answer {
    let body = json!({"device_code": code});
    post(app, "/api/v1/login/device/token", body).await
}

async fn decide(app: &App, cookie: &str, user_code: &str, decision: &str) -> Answer {
    let fields = [("user_code", user_code), ("decision", decision)];
    form(app, "/login/device", cookie, &fields).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn device_code_flow_enrolls() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let key = SecretKey::generate();
    let (code, user_code) = device_code(&app, &key).await;
    let letters: Vec<char> = user_code.chars().collect();
    assert_eq!(letters.len(), 9, "{user_code}");
    assert_eq!(letters[4], '-');
    assert!(
        letters
            .iter()
            .enumerate()
            .all(|(i, c)| i == 4 || "BCDFGHJKLMNPQRSTVWXZ".contains(*c))
    );

    assert_eq!(
        poll(&app, &code).await.refused(StatusCode::BAD_REQUEST),
        "authorization_pending"
    );

    get(&app, "/login/device", &cookie).await.ok();
    // Typed the way people type; this only shows what would be connected.
    let typed = user_code.to_lowercase().replace('-', " ");
    let page = form(&app, "/login/device", &cookie, &[("user_code", &typed)])
        .await
        .ok();
    assert!(page.body.contains("build box"));
    assert!(page.body.contains(&key.public().fingerprint()));
    assert!(
        page.body
            .contains("Only continue if you started this on your own machine.")
    );
    advance(&app, 5);
    assert_eq!(
        poll(&app, &code).await.refused(StatusCode::BAD_REQUEST),
        "authorization_pending"
    );

    decide(&app, &cookie, &user_code, "approve").await.ok();
    advance(&app, 5);
    let body = json!({"device_code": code});
    only_one_wins(&app, "/api/v1/login/device/token", body).await;
    assert_eq!(devices(&app), 1);
    assert_eq!(
        poll(&app, &code).await.refused(StatusCode::BAD_REQUEST),
        "invalid_grant"
    );
}

#[tokio::test]
async fn device_page_needs_our_own_page_and_a_login() {
    let app = test_app();
    let _oidc = with_oidc(&app).await;
    let (_, user_code) = device_code(&app, &SecretKey::generate()).await;
    let fields = [("user_code", user_code.as_str()), ("decision", "approve")];
    let cookie = user_cookie(&app);
    form_from(&app, "null", "/login/device", &cookie, &fields)
        .await
        .refused(StatusCode::FORBIDDEN);
    form(&app, "/login/device", "", &fields)
        .await
        .refused(StatusCode::UNAUTHORIZED);
    // The page itself sends people through sign-in and back.
    let (back, cookie) = at_provider(&get(&app, "/login/device", "").await);
    let signed_in = get(&app, &path_of(&back), &cookie).await;
    assert_eq!(signed_in.location().path(), "/login/device");
}

#[tokio::test]
async fn device_code_polling_too_fast_is_slow_down() {
    let app = test_app();
    let (code, _) = device_code(&app, &SecretKey::generate()).await;
    let bad = StatusCode::BAD_REQUEST;
    assert_eq!(
        poll(&app, &code).await.refused(bad),
        "authorization_pending"
    );
    advance(&app, 4);
    assert_eq!(poll(&app, &code).await.refused(bad), "slow_down");
    // The interval is now 10 seconds.
    advance(&app, 9);
    assert_eq!(poll(&app, &code).await.refused(bad), "slow_down");
    advance(&app, 15);
    assert_eq!(
        poll(&app, &code).await.refused(bad),
        "authorization_pending"
    );
}

#[tokio::test]
async fn device_code_denied() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let (code, user_code) = device_code(&app, &SecretKey::generate()).await;
    decide(&app, &cookie, &user_code, "deny").await.ok();
    assert_eq!(
        poll(&app, &code).await.refused(StatusCode::BAD_REQUEST),
        "access_denied"
    );
    // A decision is final.
    decide(&app, &cookie, &user_code, "approve")
        .await
        .refused(StatusCode::NOT_FOUND);
    advance(&app, 5);
    poll(&app, &code).await.refused(StatusCode::BAD_REQUEST);
    assert_eq!(devices(&app), 0);
}

#[tokio::test]
async fn device_code_expired() {
    let app = test_app();
    let (code, user_code) = device_code(&app, &SecretKey::generate()).await;
    let (approved, approved_user_code) = device_code(&app, &SecretKey::generate()).await;
    decide(&app, &user_cookie(&app), &approved_user_code, "approve")
        .await
        .ok();
    advance(&app, 901);
    for code in [code, approved] {
        assert_eq!(
            poll(&app, &code).await.refused(StatusCode::BAD_REQUEST),
            "expired_token"
        );
    }
    decide(&app, &user_cookie(&app), &user_code, "approve")
        .await
        .refused(StatusCode::NOT_FOUND);
    assert_eq!(
        poll(&app, "unknown").await.refused(StatusCode::BAD_REQUEST),
        "invalid_grant"
    );
}

#[tokio::test]
async fn user_code_guessing_is_limited() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let (_, user_code) = device_code(&app, &SecretKey::generate()).await;
    // Right codes don't count.
    for _ in 0..6 {
        form(&app, "/login/device", &cookie, &[("user_code", &user_code)])
            .await
            .ok();
    }
    for _ in 0..5 {
        form(
            &app,
            "/login/device",
            &cookie,
            &[("user_code", "BBBB-BBBB")],
        )
        .await
        .refused(StatusCode::NOT_FOUND);
    }
    // Now even the right one is refused.
    decide(&app, &cookie, &user_code, "approve")
        .await
        .refused(StatusCode::TOO_MANY_REQUESTS);
    // Someone else isn't affected.
    decide(&app, &user_cookie(&app), &user_code, "approve")
        .await
        .ok();
}

// --- Enrollment tokens ---------------------------------------------------------------------------

async fn enroll_token(app: &App) -> String {
    devices::new_enroll_token(app, admin_id(app)).unwrap()
}

fn enroll_body(token: &str, key: &SecretKey) -> Value {
    json!({"token": token, "device_name": "ci-1", "public_key": key.public().to_string()})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enroll_token_works_once() {
    let app = test_app();
    let token = enroll_token(&app).await;
    let key = SecretKey::generate();
    let path = "/api/v1/login/enroll";
    let enrolled = post(&app, path, enroll_body(&token, &key)).await.ok();
    new_session(&app, &enrolled.text("device_id"), &key)
        .await
        .ok();
    let again = post(&app, path, enroll_body(&token, &SecretKey::generate())).await;
    assert_eq!(again.refused(StatusCode::BAD_REQUEST), "invalid_token");

    let token = enroll_token(&app).await;
    only_one_wins(&app, path, enroll_body(&token, &SecretKey::generate())).await;
}

#[tokio::test]
async fn enroll_token_expires_after_1h() {
    let app = test_app();
    let token = enroll_token(&app).await;
    advance(&app, 3601);
    let body = enroll_body(&token, &SecretKey::generate());
    let answer = post(&app, "/api/v1/login/enroll", body).await;
    assert_eq!(answer.refused(StatusCode::BAD_REQUEST), "invalid_token");
    assert_eq!(devices(&app), 0);
}

// --- Devices and sessions ------------------------------------------------------------------------

async fn challenge(app: &App, device: &str) -> String {
    let body = json!({"device_id": device});
    let answer = post(app, "/api/v1/session/challenge", body).await.ok();
    answer.text("challenge")
}

fn proof(device: &str, challenge: &str, key: &SecretKey) -> Envelope {
    let body = json!({"device_id": device, "challenge": challenge}).to_string();
    sign(SESSION_TYPE, body.as_bytes(), key)
}

async fn session(app: &App, envelope: &Envelope) -> Answer {
    post(app, "/api/v1/session", json!({"envelope": envelope})).await
}

async fn new_session(app: &App, device: &str, key: &SecretKey) -> Answer {
    let challenge = challenge(app, device).await;
    session(app, &proof(device, &challenge, key)).await
}

/// An enrolled device: its id and key.
async fn enrolled(app: &App) -> (String, SecretKey) {
    let key = SecretKey::generate();
    let token = enroll_token(app).await;
    let answer = post(app, "/api/v1/login/enroll", enroll_body(&token, &key))
        .await
        .ok();
    (answer.text("device_id"), key)
}

/// The status a device's token gets from a route that needs one.
async fn token_status(app: &App, token: &str) -> StatusCode {
    use axum::extract::FromRequestParts;
    let (mut parts, ()) = Request::get("/")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(())
        .unwrap()
        .into_parts();
    match preci_server::auth::EnrolledCaller::from_request_parts(&mut parts, app).await {
        Ok(_) => StatusCode::OK,
        Err(error) => error.status,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn challenge_replay_rejected() {
    let app = test_app();
    let (device, key) = enrolled(&app).await;
    let envelope = proof(&device, &challenge(&app, &device).await, &key);
    session(&app, &envelope).await.ok();
    session(&app, &envelope)
        .await
        .refused(StatusCode::UNAUTHORIZED);

    let envelope = proof(&device, &challenge(&app, &device).await, &key);
    only_one_wins(&app, "/api/v1/session", json!({"envelope": envelope})).await;

    // Made up, too old, and a CLI token in place of a challenge.
    session(&app, &proof(&device, "made up", &key))
        .await
        .refused(StatusCode::UNAUTHORIZED);
    let old = challenge(&app, &device).await;
    advance(&app, 61);
    session(&app, &proof(&device, &old, &key))
        .await
        .refused(StatusCode::UNAUTHORIZED);
    let token = new_session(&app, &device, &key).await.ok().text("token");
    session(&app, &proof(&device, &token, &key))
        .await
        .refused(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn session_signed_by_other_device_rejected() {
    let app = test_app();
    let (device, key) = enrolled(&app).await;
    let (other, other_key) = enrolled(&app).await;
    let value = challenge(&app, &device).await;
    for envelope in [
        // Another device's key, that device's own name, and a stranger's key.
        proof(&device, &value, &other_key),
        proof(&other, &value, &other_key),
        proof(&device, &value, &SecretKey::generate()),
        // Signed for another purpose.
        sign(
            "application/vnd.in-toto+json",
            json!({"device_id": device, "challenge": value})
                .to_string()
                .as_bytes(),
            &key,
        ),
    ] {
        session(&app, &envelope)
            .await
            .refused(StatusCode::UNAUTHORIZED);
    }
    // None of those used the challenge up.
    session(&app, &proof(&device, &value, &key)).await.ok();
}

#[tokio::test]
async fn unknown_devices_and_garbage_are_refused() {
    let app = test_app();
    let body = json!({"device_id": "dev_unknown"});
    let answer = post(&app, "/api/v1/session/challenge", body).await;
    answer.refused(StatusCode::UNAUTHORIZED);
    assert_eq!(
        answer.text("next"),
        format!("preci login {}", app.urls.public)
    );
    for payload in ["", "!!!", "bm90IGpzb24="] {
        let envelope = json!({"payload": payload, "payloadType": SESSION_TYPE, "signatures": []});
        post(&app, "/api/v1/session", json!({"envelope": envelope}))
            .await
            .refused(StatusCode::UNAUTHORIZED);
    }
    for path in [
        "/api/v1/session",
        "/api/v1/session/challenge",
        "/api/v1/login/token",
        "/api/v1/login/enroll",
        "/api/v1/login/device/token",
    ] {
        post(&app, path, json!([]))
            .await
            .refused(StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn expired_token_rejected() {
    let app = test_app();
    let (device, key) = enrolled(&app).await;
    let answer = new_session(&app, &device, &key).await.ok();
    assert_eq!(answer.json()["expires_at"], START + 3600);
    assert_eq!(answer.headers[header::CACHE_CONTROL], "no-store");
    let token = answer.text("token");
    assert_eq!(token_status(&app, &token).await, StatusCode::OK);
    advance(&app, 3601);
    assert_eq!(token_status(&app, &token).await, StatusCode::UNAUTHORIZED);
}

async fn on_device(app: &App, device: &str, action: &str) -> Answer {
    let done = match action {
        "revoke" => devices::revoke(app, device),
        _ => devices::restore(app, device),
    };
    answered(outcome(done))
}

/// A head of `acme/web` that a result of the device `by` turned green.
fn green_head(app: &App, sha: &str, by: &str, closed: Option<i64>) {
    app.store
        .exec(
            "INSERT INTO heads (repo, sha, pr, first_seen_at, decision, closed_at) \
             VALUES ('github.com/acme/web', $1, 1, $2, 'success', $3)",
            &vals![sha, START, closed],
        )
        .unwrap();
    app.store
        .exec(
            "INSERT INTO attestations (repo, sha, device_id, nonce, bundle_version, compliance, \
             result, envelope, digest, received_at) \
             VALUES ('github.com/acme/web', $1, $2, $1, 1, 'compliant', 'PASSED', '{}', '', $3)",
            &vals![sha, by, START],
        )
        .unwrap();
}

/// The evaluations that wait for heads of `acme/web`.
fn queued_heads(app: &App) -> Vec<String> {
    let sql = "SELECT job FROM jobs WHERE state = 'pending' AND job LIKE '%acme/web%'";
    let rows = app.store.query(sql, &[]).unwrap();
    let job = |row: &preci_server::store::Row| row.text("job").unwrap().to_string();
    rows.iter().map(job).collect()
}

/// A pull request that is green because of the device must not stay green until some later sweep.
#[tokio::test]
async fn revoking_a_device_looks_at_its_open_heads_again() {
    let app = test_app();
    let (device, _) = enrolled(&app).await;
    let (other, _) = enrolled(&app).await;
    for (sha, by, closed) in [
        ("open", &device, None),
        ("closed", &device, Some(START)),
        ("of-another-device", &other, None),
    ] {
        green_head(&app, sha, by, closed);
    }

    let revoked = on_device(&app, &device, "revoke").await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    let queued = queued_heads(&app);
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(queued[0].contains("\"open\""), "{queued:?}");
}

#[tokio::test]
async fn revoked_device_rejected() {
    let app = test_app();
    let (device, key) = enrolled(&app).await;
    let token = new_session(&app, &device, &key).await.ok().text("token");
    let waiting = challenge(&app, &device).await;

    let revoked = on_device(&app, &device, "revoke").await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    assert_eq!(token_status(&app, &token).await, StatusCode::UNAUTHORIZED);
    session(&app, &proof(&device, &waiting, &key))
        .await
        .refused(StatusCode::UNAUTHORIZED);
    post(
        &app,
        "/api/v1/session/challenge",
        json!({"device_id": device}),
    )
    .await
    .refused(StatusCode::UNAUTHORIZED);

    // Neither a new login with that key nor `restore` brings it back.
    let login = enroll_body(&enroll_token(&app).await, &key);
    post(&app, "/api/v1/login/enroll", login)
        .await
        .refused(StatusCode::FORBIDDEN);
    on_device(&app, &device, "restore")
        .await
        .refused(StatusCode::CONFLICT);
    on_device(&app, "dev_unknown", "revoke")
        .await
        .refused(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn suspended_device_is_restored_only_by_an_admin() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let key = SecretKey::generate();
    let code = login_code(&app, &cookie, &key).await;
    let device = swap(&app, &code, VERIFIER).await.ok().text("device_id");
    app.store
        .exec(
            "UPDATE devices SET suspended_at = 5, suspended_reason = 'spot check' WHERE id = $1",
            &vals![&device],
        )
        .unwrap();
    let suspended = |app: &App| {
        let rows = app
            .store
            .query("SELECT suspended_at FROM devices", &[])
            .unwrap();
        rows[0].opt_int("suspended_at").unwrap().is_some()
    };
    // Logging in again doesn't clear it.
    let code = login_code(&app, &cookie, &key).await;
    swap(&app, &code, VERIFIER).await.ok();
    assert!(suspended(&app));

    let listed = &devices::all(&app).unwrap()[0];
    assert_eq!(listed.id, device);
    assert_eq!(listed.name, "Ada's laptop");
    assert_eq!(listed.fingerprint, key.public().fingerprint());
    assert_eq!(listed.suspended_reason.as_deref(), Some("spot check"));

    let restored = on_device(&app, &device, "restore").await;
    assert_eq!(restored.status, StatusCode::NO_CONTENT);
    assert!(!suspended(&app));
}

/// The person, not the device, is what a suspension is about.
#[tokio::test]
async fn a_new_device_of_a_suspended_person_waits_for_an_admin() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let login = async |key: &SecretKey| {
        let code = login_code(&app, &cookie, key).await;
        swap(&app, &code, VERIFIER).await.ok()
    };
    let first = login(&SecretKey::generate()).await;
    assert!(first.json()["suspended"].is_null());
    let first = first.text("device_id");
    app.store
        .exec(
            "UPDATE devices SET suspended_at = $1, suspended_reason = 'spot check' WHERE id = $2",
            &vals![START, &first],
        )
        .unwrap();
    // Not even after the suspended device is gone.
    on_device(&app, &first, "revoke").await;
    let second = login(&SecretKey::generate()).await;
    let said = second.text("suspended");
    assert!(said.contains("admin"), "{said}");

    let second = second.text("device_id");
    let restored = on_device(&app, &second, "restore").await;
    assert_eq!(restored.status, StatusCode::NO_CONTENT);
    let third = login(&SecretKey::generate()).await;
    assert!(third.json()["suspended"].is_null());
}

#[tokio::test]
async fn a_restore_ends_the_suspension_for_every_device_of_the_person() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let keys = [SecretKey::generate(), SecretKey::generate()];
    let login = async |key: &SecretKey| {
        let code = login_code(&app, &cookie, key).await;
        swap(&app, &code, VERIFIER).await.ok()
    };
    let first = login(&keys[0]).await.text("device_id");
    let second = login(&keys[1]).await.text("device_id");
    let (colleague, _) = enrolled(&app).await;
    for (sha, by) in [
        ("of-first", &first),
        ("of-second", &second),
        ("of-colleague", &colleague),
    ] {
        green_head(&app, sha, by, None);
    }
    app.store
        .exec(
            "UPDATE devices SET suspended_at = $1, suspended_reason = 'spot check' WHERE id = $2",
            &vals![START, &first],
        )
        .unwrap();

    let shown = || {
        let list = devices::all(&app).unwrap();
        move |id: &str| {
            let device = list.iter().find(|device| device.id == id).unwrap();
            device.suspended_reason.clone()
        }
    };
    let reasons = shown();
    assert_eq!(reasons(&first).unwrap(), "spot check");
    let why = reasons(&second).unwrap();
    assert!(
        why.contains("Ada's laptop") && why.contains("spot check"),
        "{why}"
    );
    assert_eq!(reasons(&colleague), None);
    // Logging in again with the spare device doesn't help, and says so.
    let said = login(&keys[1]).await.text("suspended");
    assert!(said.contains("Only an admin"), "{said}");

    let restored = on_device(&app, &second, "restore").await;
    assert_eq!(restored.status, StatusCode::NO_CONTENT);
    let reasons = shown();
    assert_eq!((reasons(&first), reasons(&second)), (None, None));
    assert!(login(&keys[0]).await.json()["suspended"].is_null());
    let queued = queued_heads(&app);
    assert_eq!(queued.len(), 2, "{queued:?}");
    assert!(
        !queued.iter().any(|job| job.contains("of-colleague")),
        "{queued:?}"
    );
}

#[tokio::test]
async fn device_expires_after_30_days() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let key = SecretKey::generate();
    let code = login_code(&app, &cookie, &key).await;
    let device = swap(&app, &code, VERIFIER).await.ok().text("device_id");

    // A token never outlives its device.
    advance(&app, 30 * DAY - 60);
    let last = new_session(&app, &device, &key).await.ok();
    assert_eq!(last.json()["expires_at"], START + 30 * DAY);
    advance(&app, 61);
    assert_eq!(
        token_status(&app, &last.text("token")).await,
        StatusCode::UNAUTHORIZED
    );
    let body = json!({"device_id": device});
    post(&app, "/api/v1/session/challenge", body)
        .await
        .refused(StatusCode::UNAUTHORIZED);

    // Logging in again brings the same device back.
    app.store
        .exec(
            "INSERT INTO web_sessions (token_hash, user_id, created_at, expires_at) \
             SELECT $1, user_id, $2, $3 FROM devices",
            &vals![hash_secret("later"), app.clock.now(), app.clock.now() + 60],
        )
        .unwrap();
    let code = login_code(&app, &format!("{SESSION_COOKIE}=later"), &key).await;
    let again = swap(&app, &code, VERIFIER).await.ok();
    assert_eq!(again.text("device_id"), device);
    new_session(&app, &device, &key).await.ok();
}

#[tokio::test]
async fn logging_in_again_keeps_the_device_but_only_for_its_owner() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let key = SecretKey::generate();
    let code = login_code(&app, &cookie, &key).await;
    let first = swap(&app, &code, VERIFIER).await.ok();
    advance(&app, 3600);
    let code = login_code(&app, &cookie, &key).await;
    let second = swap(&app, &code, VERIFIER).await.ok();
    assert_eq!(first.text("device_id"), second.text("device_id"));
    assert_eq!(second.json()["expires_at"], START + 3600 + 30 * DAY);

    // Someone else can't take over a device by naming its public key.
    let code = login_code(&app, &user_cookie(&app), &key).await;
    swap(&app, &code, VERIFIER)
        .await
        .refused(StatusCode::CONFLICT);
    assert_eq!(devices(&app), 1);
}

#[tokio::test]
async fn token_from_testutil_matches_the_real_one() {
    let app = test_app();
    let (_, token) = device_session(&app);
    assert_eq!(token_status(&app, &token).await, StatusCode::OK);
}

// --- Changing the provider -----------------------------------------------------------------------

async fn save_provider(app: &App, login: (header::HeaderName, String), body: Value) -> Answer {
    let request = Request::post("/api/v1/setup/oidc")
        .header(login.0, login.1)
        .header(header::ORIGIN, app.urls.origin())
        .body(Body::from(body.to_string()))
        .unwrap();
    send(router(app.clone()), request).await
}

/// What `preci-server admin sign-in` does with what it read.
fn replace_provider(app: &App, body: Value) -> Answer {
    let provider = serde_json::from_value(body).unwrap();
    answered(outcome(oidc::save(app, provider, oidc::By::Operator)))
}

fn provider_body(oidc: &StubOidc, admin: &str) -> Value {
    json!({
        "issuer": oidc.issuer(),
        "client_id": oidc.client_id(),
        "client_secret": oidc.client_secret(),
        "admin_email": admin,
    })
}

fn setup_login(app: &App) -> (header::HeaderName, String) {
    (
        header::AUTHORIZATION,
        format!("Bearer {}", setup_token(app)),
    )
}

#[tokio::test]
async fn after_an_admin_signed_in_only_the_server_changes_the_provider() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    // Someone who isn't the admin signing in changes nothing: a wrong address can still be fixed.
    oidc.sign_in_as("dev@acme.test");
    let dev = session_cookie(&sign_in(&app).await);
    let same = provider_body(&oidc, ADMIN);
    save_provider(&app, setup_login(&app), same.clone())
        .await
        .ok();

    oidc.sign_in_as(ADMIN);
    let admin = session_cookie(&sign_in(&app).await);
    let evil = StubOidc::start();
    let stolen = provider_body(&evil, "evil@evil.test");
    let answer = save_provider(&app, setup_login(&app), stolen.clone()).await;
    assert_eq!(answer.refused(StatusCode::FORBIDDEN), "admin_needed");
    // A browser session changes nothing over the network, whoever it is.
    for cookie in [dev, admin.clone()] {
        save_provider(&app, (header::COOKIE, cookie), stolen.clone())
            .await
            .refused(StatusCode::UNAUTHORIZED);
    }
    // Nothing changed.
    as_admin(&app, &admin).await.ok();
    sign_in(&app).await.location();

    // On the server it can, also when setup is finished: a rotated secret keeps everyone signed in.
    preci_server::settings::finish_setup(app.store.as_ref()).unwrap();
    replace_provider(&app, same).ok();
    as_admin(&app, &admin).await.ok();
}

#[tokio::test]
async fn another_issuer_or_admin_ends_what_the_old_one_allowed() {
    for new_issuer in [true, false] {
        let app = test_app();
        let oidc = with_oidc(&app).await;
        oidc.sign_in_as(ADMIN);
        let admin = session_cookie(&sign_in(&app).await);
        let token = enroll_token(&app).await;
        let waiting_code = login_code(&app, &admin, &SecretKey::generate()).await;
        let (device_code, user_code) = device_code(&app, &SecretKey::generate()).await;
        decide(&app, &admin, &user_code, "approve").await.ok();

        let other = StubOidc::start();
        let body = if new_issuer {
            provider_body(&other, ADMIN)
        } else {
            provider_body(&oidc, "new-admin@acme.test")
        };
        replace_provider(&app, body).ok();

        as_admin(&app, &admin)
            .await
            .refused(StatusCode::UNAUTHORIZED);
        let enroll = enroll_body(&token, &SecretKey::generate());
        post(&app, "/api/v1/login/enroll", enroll)
            .await
            .refused(StatusCode::BAD_REQUEST);
        swap(&app, &waiting_code, VERIFIER)
            .await
            .refused(StatusCode::BAD_REQUEST);
        poll(&app, &device_code)
            .await
            .refused(StatusCode::BAD_REQUEST);
        assert_eq!(devices(&app), 0);
        let admins = app.store.query("SELECT id FROM users WHERE admin = 1", &[]);
        assert!(admins.unwrap().is_empty());
    }
}

/// The provider is replaced while someone is on its sign-in page.
#[tokio::test]
async fn a_sign_in_started_with_the_old_provider_is_refused() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.sign_in_as(ADMIN);
    let (back, cookie) = at_provider(&get(&app, "/auth/login", "").await);
    let other = StubOidc::start();
    save_provider(&app, setup_login(&app), provider_body(&other, ADMIN))
        .await
        .ok();
    get(&app, &path_of(&back), &cookie)
        .await
        .refused(StatusCode::UNAUTHORIZED);
}

/// And while the old provider answers for that sign-in.
#[tokio::test]
async fn a_provider_replaced_during_the_exchange_signs_nobody_in() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.sign_in_as(ADMIN);
    let (back, cookie) = at_provider(&get(&app, "/auth/login", "").await);
    let store = app.store.clone();
    let other = json!({"issuer": "https://id.acme.test", "client_id": "x", "client_secret": "x", "admin_email": ADMIN});
    oidc.during_next_token(move || {
        store
            .exec(
                "UPDATE settings SET value = $1 WHERE key = 'oidc'",
                &vals![other.to_string()],
            )
            .unwrap();
    });
    get(&app, &path_of(&back), &cookie)
        .await
        .refused(StatusCode::UNAUTHORIZED);
    for table in ["users", "web_sessions"] {
        let rows = app.store.query(&format!("SELECT * FROM {table}"), &[]);
        assert!(rows.unwrap().is_empty(), "{table}");
    }
}

#[tokio::test]
async fn reset_setup_lets_a_new_link_replace_a_broken_provider() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.sign_in_as(ADMIN);
    let admin = session_cookie(&sign_in(&app).await);
    preci_server::settings::finish_setup(app.store.as_ref()).unwrap();

    let token = preci_server::settings::reset_setup(app.store.as_ref()).unwrap();
    // Only the operator's new link counts now, until the admin signs in again.
    as_admin(&app, &admin)
        .await
        .refused(StatusCode::UNAUTHORIZED);
    let login = (header::AUTHORIZATION, format!("Bearer {token}"));
    let other = StubOidc::start();
    save_provider(&app, login.clone(), provider_body(&other, ADMIN))
        .await
        .ok();
    other.sign_in_as(ADMIN);
    let admin = session_cookie(&sign_in(&app).await);
    as_admin(&app, &admin).await.ok();
    save_provider(&app, login, provider_body(&oidc, ADMIN))
        .await
        .refused(StatusCode::FORBIDDEN);
}

// --- An admin whose address the provider doesn't call verified -----------------------------------

async fn confirm(app: &App, login: (header::HeaderName, String), who: &Value) -> Answer {
    let request = Request::post("/api/v1/setup/admin")
        .header(login.0, login.1)
        .body(Body::from(who.to_string()))
        .unwrap();
    send(router(app.clone()), request).await
}

async fn candidates(app: &App) -> Vec<Value> {
    let (name, value) = setup_login(app);
    let request = Request::get("/api/v1/setup/admin")
        .header(name, value)
        .body(Body::empty())
        .unwrap();
    let answer = send(router(app.clone()), request).await.ok();
    answer.json()["people"].as_array().unwrap().clone()
}

#[tokio::test]
async fn setup_link_confirms_an_admin_the_provider_does_not_vouch_for() {
    let log = log();
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.no_email_verified();
    oidc.sign_in_as("dev@acme.test");
    sign_in(&app).await.location();
    assert!(
        candidates(&app).await.is_empty(),
        "nobody has the address yet"
    );
    let made_up = json!({"issuer": oidc.issuer(), "subject": "made-up"});
    let answer = confirm(&app, setup_login(&app), &made_up).await;
    assert_eq!(answer.refused(StatusCode::NOT_FOUND), "no_such_sign_in");

    oidc.sign_in_as(ADMIN);
    let cookie = session_cookie(&sign_in(&app).await);
    as_admin(&app, &cookie).await.refused(StatusCode::FORBIDDEN);
    assert!(
        log.text().contains("sent no `email_verified`"),
        "the log says why the admin isn't one"
    );

    let people = candidates(&app).await;
    assert_eq!(people.len(), 1);
    assert_eq!(people[0]["email"], ADMIN);
    assert_eq!(people[0]["issuer"], oidc.issuer());
    let who = json!({"issuer": people[0]["issuer"], "subject": people[0]["subject"]});
    confirm(&app, (header::COOKIE, cookie.clone()), &who)
        .await
        .refused(StatusCode::UNAUTHORIZED);
    confirm(&app, setup_login(&app), &who).await.ok();
    as_admin(&app, &cookie).await.ok();
    // It holds at the next sign-in too, and after a new client secret was saved.
    let body = provider_body(&oidc, ADMIN);
    replace_provider(&app, body).ok();
    let cookie = session_cookie(&sign_in(&app).await);
    as_admin(&app, &cookie).await.ok();
    // Only the first admin is made this way.
    let answer = confirm(&app, setup_login(&app), &who).await;
    assert_eq!(answer.refused(StatusCode::CONFLICT), "admin_exists");
}

#[tokio::test]
async fn setup_link_does_not_confirm_another_address() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.sign_in_as("dev@acme.test");
    sign_in(&app).await.location();
    let users = app.store.query("SELECT subject FROM users", &[]).unwrap();
    let who = json!({"issuer": oidc.issuer(), "subject": users[0].text("subject").unwrap()});
    let answer = confirm(&app, setup_login(&app), &who).await;
    assert_eq!(answer.refused(StatusCode::CONFLICT), "other_address");
}

// --- Load, and what the provider can do to us ----------------------------------------------------

/// A provider that takes connections and never answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stuck_provider_does_not_stop_other_requests() {
    let app = test_app();
    let _oidc = with_oidc(&app).await;
    let stuck = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let issuer = format!("http://{}", stuck.local_addr().unwrap());
    app.store
        .exec(
            "UPDATE settings SET value = $1 WHERE key = 'oidc'",
            &vals![
                json!({"issuer": issuer, "client_id": "x", "client_secret": "x", "admin_email": ADMIN})
                    .to_string()
            ],
        )
        .unwrap();
    let waiting: Vec<_> = (0..40)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move { get(&app, "/auth/login", "").await })
        })
        .collect();
    let mut busy = 0;
    let mut given_up = 0;
    for answer in waiting {
        let answer = answer.await.unwrap();
        match answer.status {
            StatusCode::SERVICE_UNAVAILABLE => {
                assert_eq!(answer.text("error"), "sign_in_busy");
                busy += 1;
            }
            _ => {
                answer.refused(StatusCode::UNAUTHORIZED);
                given_up += 1;
            }
        }
        // The rest of the server isn't held up.
        let started = std::time::Instant::now();
        post(&app, "/api/v1/session/challenge", json!({"device_id": "x"}))
            .await
            .refused(StatusCode::UNAUTHORIZED);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
    assert!(given_up <= 8, "{given_up} at once");
    assert!(busy >= 32, "{busy} were turned away");
}

#[tokio::test]
async fn the_provider_is_read_once_until_it_has_new_keys() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    for _ in 0..5 {
        get(&app, "/auth/login", "").await.location();
    }
    sign_in(&app).await.location();
    assert_eq!(oidc.discoveries(), 1);
    // A token signed with a key we haven't seen.
    oidc.next_token(TokenFault::NewKey);
    assert!(sign_in(&app).await.set_cookie(SESSION_COOKIE).is_some());
    assert_eq!(oidc.discoveries(), 2);
    advance(&app, 3600);
    get(&app, "/auth/login", "").await.location();
    assert_eq!(oidc.discoveries(), 3);
}

#[tokio::test]
async fn waiting_device_codes_are_capped() {
    let app = test_app();
    app.store
        .exec(
            "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10000) \
             INSERT INTO device_codes (device_code_hash, user_code_hash, device_name, public_key, \
             interval_seconds, created_at, expires_at) \
             SELECT 'd' || i, 'u' || i, 'x', 'x', 5, $1, $1 + 900 FROM n",
            &vals![START],
        )
        .unwrap();
    let key = SecretKey::generate();
    let body = json!({"device_name": "one more", "public_key": key.public().to_string()});
    let answer = post(&app, "/api/v1/login/device", body).await;
    assert_eq!(
        answer.refused(StatusCode::SERVICE_UNAVAILABLE),
        "too_many_logins"
    );
    // Old ones make room.
    advance(&app, 1801);
    device_code(&app, &key).await;
}

#[tokio::test]
async fn a_nul_in_the_persons_name_does_not_stop_the_sign_in() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.name("Ada\0 Lovelace");
    assert!(sign_in(&app).await.set_cookie(SESSION_COOKIE).is_some());
    let users = app.store.query("SELECT name FROM users", &[]).unwrap();
    assert_eq!(users[0].text("name").unwrap(), "Ada Lovelace");
}

#[tokio::test]
async fn the_log_names_the_cause_of_a_failed_token_request() {
    let log = log();
    let app = test_app();
    let oidc = with_oidc(&app).await;
    let (back, cookie) = at_provider(&get(&app, "/auth/login", "").await);
    // Its addresses are known by now, and nothing listens there any more.
    drop(oidc);
    get(&app, &path_of(&back), &cookie)
        .await
        .refused(StatusCode::UNAUTHORIZED);
    let text = log.text();
    let line = text
        .lines()
        .find(|line| line.contains("Request failed"))
        .expect("the failure is logged");
    assert!(line.contains("Request failed: "), "{line}");
}

#[tokio::test]
async fn sibling_sites_cannot_plant_a_session() {
    let mut app = test_app();
    app.urls = Urls::new("https://preci.acme.test").unwrap();
    let _oidc = with_oidc(&app).await;
    let done = sign_in(&app).await;
    let line = done
        .set_cookie("__Host-preci_session")
        .expect("a cookie that only this host can set");
    let value = line.split(['=', ';']).nth(1).unwrap().to_string();
    let good = format!("__Host-preci_session={value}");
    as_admin(&app, &good).await.refused(StatusCode::FORBIDDEN);
    // The name a sibling could set is ignored, also next to the real one.
    as_admin(&app, &format!("preci_session={value}"))
        .await
        .refused(StatusCode::UNAUTHORIZED);
    form(&app, "/auth/logout", &good, &[]).await.location();
    as_admin(&app, &good)
        .await
        .refused(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn consent_pages_say_who_is_signed_in() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    oidc.sign_in_as("ada&co@acme.test");
    let cookie = session_cookie(&sign_in(&app).await);
    let key = SecretKey::generate();
    let public = key.public().to_string();
    let page = get(&app, &cli_path(&cli_fields(&public, REDIRECT)), &cookie).await;
    assert!(page.ok().body.contains("ada&amp;co@acme.test"));
    let (_, user_code) = device_code(&app, &key).await;
    let page = form(&app, "/login/device", &cookie, &[("user_code", &user_code)]).await;
    assert!(page.ok().body.contains("ada&amp;co@acme.test"));
}

#[tokio::test]
async fn the_longest_login_address_fits_in_the_sign_in_cookie() {
    let app = test_app();
    let _oidc = with_oidc(&app).await;
    let key = SecretKey::generate().public().to_string();
    let redirect = format!("http://127.0.0.1:49152/{}", "%".repeat(177));
    let (state, name) = ("%".repeat(128), "\u{1f600}".repeat(100));
    let mut fields = cli_fields(&key, &redirect);
    fields[3].1 = &state;
    fields[4].1 = &name;
    let (back, cookie) = at_provider(&get(&app, &cli_path(&fields), "").await);
    // Browsers drop a cookie whose name and value are longer.
    assert!(cookie.len() <= 4096, "{}", cookie.len());
    let signed_in = get(&app, &path_of(&back), &cookie).await;
    assert_eq!(signed_in.location().path(), "/login/cli");

    let long = "x".repeat(129);
    fields[3].1 = &long;
    cli_login_refused(&app, &fields).await;
    let mut fields = cli_fields(&key, "");
    let long = format!("http://127.0.0.1:1/{}", "x".repeat(200));
    fields[0].1 = &long;
    cli_login_refused(&app, &fields).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_codes_sent_at_once_count_too() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let guesses: Vec<_> = (0..30)
        .map(|_| {
            let (app, cookie) = (app.clone(), cookie.clone());
            tokio::spawn(async move {
                let fields = [("user_code", "BBBB-BBBB")];
                form(&app, "/login/device", &cookie, &fields).await.status
            })
        })
        .collect();
    let mut looked_up = 0;
    for guess in guesses {
        match guess.await.unwrap() {
            StatusCode::NOT_FOUND => looked_up += 1,
            status => assert_eq!(status, StatusCode::TOO_MANY_REQUESTS),
        }
    }
    assert_eq!(looked_up, 5);
}

// --- Secrets stay secret -------------------------------------------------------------------------

/// Goes through every flow and returns each secret the server issued or received.
async fn issue_every_secret(app: &App, oidc: &StubOidc) -> Vec<String> {
    oidc.sign_in_as(ADMIN);
    let (back, login_cookie) = at_provider(&get(app, "/auth/login", "").await);
    let signed_in = get(app, &path_of(&back), &login_cookie).await;
    let cookie = session_cookie(&signed_in);
    let value = |cookie: &str| cookie.split_once('=').unwrap().1.to_string();
    let login_secret = value(&login_cookie).split('.').next().unwrap().to_string();
    let mut secrets = vec![
        value(&cookie),
        login_secret,
        param(&back, "code"),
        param(&back, "state"),
        setup_token(app),
    ];
    secrets.extend(oidc.last_id_token());

    let key = SecretKey::generate();
    // One code stays unused, so that a used row isn't the only one looked at.
    secrets.push(login_code(app, &cookie, &key).await);
    let code = login_code(app, &cookie, &key).await;
    let device = swap(app, &code, VERIFIER).await.ok().text("device_id");
    secrets.extend([code, VERIFIER.to_string()]);

    let box_key = SecretKey::generate();
    let (code, user_code) = device_code(app, &box_key).await;
    decide(app, &cookie, &user_code, "approve").await.ok();
    poll(app, &code).await.ok();
    secrets.extend([code, user_code.replace('-', ""), user_code]);

    let token = enroll_token(app).await;
    post(
        app,
        "/api/v1/login/enroll",
        enroll_body(&token, &SecretKey::generate()),
    )
    .await
    .ok();
    secrets.push(token);

    let value = challenge(app, &device).await;
    let answer = session(app, &proof(&device, &value, &key)).await.ok();
    secrets.extend([value, answer.text("token")]);
    secrets
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

#[tokio::test]
async fn tokens_not_stored_in_clear() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("preci.db");
    let app = App::new(
        open_sqlite(&file).unwrap(),
        Arc::new(ManualClock::new(START)),
        Urls::new("http://127.0.0.1:8787").unwrap(),
    )
    .unwrap();
    let secrets = issue_every_secret(&app, &with_oidc(&app).await).await;

    let read = |path: &Path| std::fs::read(path).unwrap_or_default();
    let mut stored = read(&file);
    stored.extend(read(&folder.path().join("preci.db-wal")));
    // The search works: other things from the same rows are found.
    assert!(contains(&stored, "build box"));
    for secret in &secrets {
        assert!(!contains(&stored, secret), "{secret} is in the database");
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// What this whole test program has logged. Tests run side by side, so look for lines that only
/// your own test can cause.
fn log() -> Log {
    static LOG: std::sync::OnceLock<Log> = std::sync::OnceLock::new();
    LOG.get_or_init(|| {
        let log = Log::default();
        let writer = log.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .init();
        log
    })
    .clone()
}

#[tokio::test]
async fn secrets_are_never_logged() {
    let log = log();
    let app = test_app();
    let oidc = with_oidc(&app).await;
    let mut secrets = issue_every_secret(&app, &oidc).await;
    // Kept in the database, so the other test can't look for it.
    secrets.push(oidc.client_secret().to_string());
    // As it goes to the provider: `Authorization: Basic …`.
    let login = format!("{}:{}", oidc.client_id(), oidc.client_secret());
    secrets.push(base64::engine::general_purpose::STANDARD.encode(login));
    // Failures are logged; their text must not carry secrets either.
    oidc.next_token(TokenFault::BadSignature);
    sign_in(&app).await;

    let log = log.text();
    assert!(
        !log.is_empty(),
        "nothing was logged, so this proves nothing"
    );
    for secret in &secrets {
        // A dump of a request has 16 bytes on each line, so look for any 8 of them.
        for part in secret.as_bytes().windows(8) {
            let part = std::str::from_utf8(part).unwrap();
            let line = log.lines().find(|line| line.contains(part));
            assert_eq!(line, None, "a secret was logged");
        }
    }
}

// --- Postgres ------------------------------------------------------------------------------------

/// The blocking Postgres client can't be used on an async thread, which the helpers here do.
struct InPlace(Arc<dyn Store>);

impl Store for InPlace {
    fn exec(&self, sql: &str, args: &[Val]) -> anyhow::Result<u64> {
        tokio::task::block_in_place(|| self.0.exec(sql, args))
    }

    fn query(&self, sql: &str, args: &[Val]) -> anyhow::Result<Vec<Row>> {
        tokio::task::block_in_place(|| self.0.query(sql, args))
    }

    fn tx(&self, f: &mut dyn FnMut(&dyn Store) -> anyhow::Result<()>) -> anyhow::Result<()> {
        tokio::task::block_in_place(|| self.0.tx(f))
    }
}

/// Every flow once, and the one-use rows under 8 requests at once. Postgres runs those in parallel,
/// where SQLite takes turns. Runs when `PRECI_TEST_POSTGRES_URL` is set, as in CI's Linux job.
#[test]
fn flows_and_one_use_rows_work_on_postgres() {
    let Some(base) = std::env::var("PRECI_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        eprintln!("PRECI_TEST_POSTGRES_URL is not set: skipped");
        return;
    };
    let admin = open_postgres(&DatabaseUrl::new(&base)).unwrap();
    let schema = format!("preci_identity_{}", std::process::id());
    admin.exec(&format!("CREATE SCHEMA {schema}"), &[]).unwrap();
    let joiner = if base.contains('?') { '&' } else { '?' };
    let url = format!("{base}{joiner}options=-c%20search_path%3D{schema}");
    let app = App::new(
        Arc::new(InPlace(open_postgres(&DatabaseUrl::new(&url)).unwrap())),
        Arc::new(ManualClock::new(START)),
        Urls::new("http://127.0.0.1:8787").unwrap(),
    )
    .unwrap();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        issue_every_secret(&app, &with_oidc(&app).await).await;

        let cookie = user_cookie(&app);
        let code = login_code(&app, &cookie, &SecretKey::generate()).await;
        let body = json!({"code": code, "code_verifier": VERIFIER});
        only_one_wins(&app, "/api/v1/login/token", body).await;

        let (code, user_code) = device_code(&app, &SecretKey::generate()).await;
        decide(&app, &cookie, &user_code, "approve").await.ok();
        let body = json!({"device_code": code});
        only_one_wins(&app, "/api/v1/login/device/token", body).await;

        let token = enroll_token(&app).await;
        let body = enroll_body(&token, &SecretKey::generate());
        only_one_wins(&app, "/api/v1/login/enroll", body).await;

        let (device, key) = enrolled(&app).await;
        let envelope = proof(&device, &challenge(&app, &device).await, &key);
        only_one_wins(&app, "/api/v1/session", json!({"envelope": envelope})).await;

        assert_eq!(devices::all(&app).unwrap().len(), 7);
        for (action, status) in [
            ("restore", StatusCode::NO_CONTENT),
            ("revoke", StatusCode::NO_CONTENT),
            ("restore", StatusCode::CONFLICT),
        ] {
            assert_eq!(on_device(&app, &device, action).await.status, status);
        }
    });
    drop(runtime);
    drop(app);
    admin
        .exec(&format!("DROP SCHEMA {schema} CASCADE"), &[])
        .unwrap();
}

// ---- review C ---------------------------------------------------------------

#[tokio::test]
async fn c8_a_suspended_person_cannot_just_log_in_with_a_new_key() {
    let app = test_app();
    let cookie = user_cookie(&app);
    let code = login_code(&app, &cookie, &SecretKey::generate()).await;
    let device = swap(&app, &code, VERIFIER).await.ok().text("device_id");
    app.store
        .exec(
            "UPDATE devices SET suspended_at = 5, suspended_reason = 'spot check' WHERE id = $1",
            &vals![&device],
        )
        .unwrap();
    let code = login_code(&app, &cookie, &SecretKey::generate()).await;
    swap(&app, &code, VERIFIER).await.ok();
    let list = preci_server::identity::devices::all(&app).unwrap();
    assert_eq!(list.len(), 2);
    assert!(
        list.iter().all(|device| device.suspended_at.is_some()),
        "the same person has a device that counts again"
    );
}

#[tokio::test]
async fn c9_the_setup_link_adds_no_signing_key_once_an_admin_signed_in() {
    let app = test_app();
    let token = preci_server::settings::start_setup(&app).unwrap().unwrap();
    admin_cookie(&app);
    let key = SecretKey::generate().public().to_string();
    let request = Request::post("/api/v1/bundle-keys")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(json!({"public_key": key}).to_string()))
        .unwrap();
    let answer = send(preci_server::app::router(app.clone()), request).await;
    let request = Request::get("/api/v1/setup/github-app")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let register = send(preci_server::app::router(app.clone()), request).await;
    assert_eq!(
        (answer.status, register.status),
        (StatusCode::FORBIDDEN, StatusCode::FORBIDDEN)
    );

    // The admin goes on in the browser that has the link. Neither is enough alone.
    let key = SecretKey::generate().public().to_string();
    let add = async |cookie: &str, link: Option<&str>| {
        let mut request = Request::post("/api/v1/bundle-keys")
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, app.urls.origin());
        if let Some(link) = link {
            request = request.header(header::AUTHORIZATION, format!("Bearer {link}"));
        }
        let body = Body::from(json!({"public_key": key}).to_string());
        let router = preci_server::app::router(app.clone());
        send(router, request.body(body).unwrap()).await.status
    };
    let (person, admin) = (user_cookie(&app), admin_cookie(&app));
    assert_eq!(add(&person, Some(&token)).await, StatusCode::FORBIDDEN);
    assert_eq!(add(&admin, None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(add(&admin, Some(&token)).await, StatusCode::NO_CONTENT);
}
