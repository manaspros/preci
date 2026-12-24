//! The setup wizard, the pages' headers and assets, and the end of first-run setup.

use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use preci_attest::bundle::{BUNDLE_SCHEMA, BundlePayload, sign_bundle};
use preci_attest::keys::SecretKey;
use preci_server::github::Credentials;
use preci_server::settings;
use preci_server::testutil::{advance, setup_token, test_app};
use preci_server::{App, bundles, router, vals};
use preci_stubs::StubGithub;
use serde_json::{Value, json};
use tower::ServiceExt;

const DAY: i64 = 24 * 3600;

const OTHER_SHA: &str = "2222222222222222222222222222222222222222";

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|_| panic!("not JSON: {}", self.text))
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
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Answer {
        status: parts.status,
        headers: parts.headers,
        text: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

async fn with_token(app: &App, method: Method, path: &str, token: &str, body: Value) -> Answer {
    let bearer = format!("Bearer {token}");
    call(app, method, path, &[("authorization", &bearer)], body).await
}

fn org_yml(stage: &str) -> String {
    format!(
        "name: acme\nstage: {stage}\nallow:\n  - [npm, test]\nchecks:\n  test:\n    run: [npm, test]\n"
    )
}

/// Registers a key and publishes version `version`, valid for 30 days from now.
async fn publish(app: &App, version: u64, stage: &str) {
    let key = SecretKey::generate();
    bundles::add_key(app, &key.public(), None).unwrap();
    let now = app.clock.now();
    let payload = BundlePayload {
        schema: BUNDLE_SCHEMA,
        org: "acme".into(),
        server: None,
        version,
        issued_at: now,
        expires_at: now + 30 * DAY,
        source_commit: OTHER_SHA.into(),
        files: BTreeMap::from([("org.yml".to_string(), org_yml(stage))]),
    };
    let body = serde_json::to_value(sign_bundle(&payload, &key)).unwrap();
    let answer = call(app, Method::PUT, "/api/v1/bundles", &[], body).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.text);
}

fn register_app(app: &App, gh: &StubGithub) {
    Credentials {
        app_id: gh.app_id(),
        client_id: gh.client_id().into(),
        slug: "preci-stub".into(),
        private_key: gh.private_key_pem().into(),
        webhook_secret: gh.webhook_secret().into(),
    }
    .save(app.store.as_ref())
    .unwrap();
}

/// Setup doesn't count a policy that no longer counts.
#[tokio::test]
async fn setup_needs_a_policy_that_counts() {
    let (app, token) = almost_set_up().await;
    app.store
        .exec("UPDATE bundle_keys SET revoked_at = 1", &[])
        .unwrap();
    let status = with_token(
        &app,
        Method::GET,
        "/api/v1/setup/status",
        &token,
        Value::Null,
    )
    .await;
    assert_eq!(status.json()["bundle_key"], false);
    assert_eq!(status.json()["first_bundle"], false);
}

#[tokio::test]
async fn csp_blocks_inline_script() {
    let app = test_app();
    for (path, kind) in [
        ("/", "text/html"),
        ("/setup?token=x", "text/html"),
        ("/assets/main.js", "text/javascript"),
        ("/assets/style.css", "text/css"),
    ] {
        let page = call(&app, Method::GET, path, &[], Value::Null).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        // Only the setup wizard has a script.
        let scripts = usize::from(path.starts_with("/setup"));
        let of = |name: header::HeaderName| page.headers[name].to_str().unwrap().to_string();
        assert!(of(header::CONTENT_TYPE).starts_with(kind), "{path}");
        assert_eq!(of(header::X_CONTENT_TYPE_OPTIONS), "nosniff");
        let policy = of(header::CONTENT_SECURITY_POLICY);
        let rules: Vec<&str> = policy.split(';').map(str::trim).collect();
        // The start page and the sign-in pages load nothing at all.
        let default = if path == "/" {
            "default-src 'none'"
        } else {
            "default-src 'self'"
        };
        for rule in [default, "frame-ancestors 'none'", "base-uri 'none'"] {
            assert!(rules.contains(&rule), "{path}: {policy}");
        }
        assert!(!policy.contains("unsafe"), "{policy}");
        assert!(
            !policy.contains("script-src"),
            "scripts follow default-src: {policy}"
        );
        if kind == "text/html" {
            // The pages work under that policy: every script is a file, and nothing is inline.
            assert_eq!(page.text.matches("<script").count(), scripts, "{path}");
            assert_eq!(
                page.text
                    .contains("<script type=\"module\" src=\"assets/main.js\"></script>"),
                scripts == 1,
            );
            // The start page has one style, and its policy names that style by hash.
            let styled = page.text.contains("<style") || page.text.contains("style=");
            assert!(scripts == 0 || !styled);
            // The start page shows the server's own address, in the command to run.
            let others = page.text.replace(&app.urls.public, "");
            assert!(!others.contains("://"), "nothing from another site");
        }
    }
    for path in [
        "/assets/index.html",
        "/assets/nope.js",
        "/assets/..%2Fmain.js",
    ] {
        let page = call(&app, Method::GET, path, &[], Value::Null).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{path}");
    }
}

/// The provider as setup stores it.
fn save_provider(app: &App, admin_email: &str) {
    let provider = json!({
        "issuer": "https://id.test",
        "client_id": "preci",
        "client_secret": "s3cret",
        "admin_email": admin_email,
    });
    settings::set(app.store.as_ref(), "oidc", &provider.to_string()).unwrap();
}

fn sign_in(app: &App, email: &str, admin: bool) {
    app.store
        .exec(
            "INSERT INTO users (issuer, subject, email, admin, created_at, last_login_at) \
             VALUES ('https://id.test', $1, $1, $2, $3, $3)",
            &vals![email, admin, app.clock.now()],
        )
        .unwrap();
}

/// Everything the wizard asks for, except that nobody signed in.
async fn almost_set_up() -> (App, String) {
    let app = test_app();
    let gh = StubGithub::start();
    save_provider(&app, "ana@acme.test");
    register_app(&app, &gh);
    publish(&app, 1, "draft").await;
    let token = setup_token(&app);
    (app, token)
}

#[tokio::test]
async fn wizard_resumes_after_restart() {
    let app = test_app();
    let first = setup_token(&app);
    let status = with_token(
        &app,
        Method::GET,
        "/api/v1/setup/status",
        &first,
        Value::Null,
    )
    .await;
    let status = status.json();
    for step in [
        "oidc",
        "admin_signed_in",
        "github_app",
        "bundle_key",
        "first_bundle",
    ] {
        assert_eq!(status[step], false, "{step}");
    }
    assert_eq!(status["repos"], 0);
    assert_eq!(status["install_url"], Value::Null);

    save_provider(&app, "ana@acme.test");
    register_app(&app, &StubGithub::start());

    // The server starts again: a new link, and the wizard goes on where it was.
    let app = App::new(app.store.clone(), app.clock.clone(), app.urls.clone()).unwrap();
    let second = setup_token(&app);
    let old = with_token(
        &app,
        Method::GET,
        "/api/v1/setup/status",
        &first,
        Value::Null,
    )
    .await;
    assert_eq!(old.status, StatusCode::UNAUTHORIZED);
    let status = with_token(
        &app,
        Method::GET,
        "/api/v1/setup/status",
        &second,
        Value::Null,
    )
    .await;
    let status = status.json();
    assert_eq!(status["oidc"], true);
    assert_eq!(status["github_app"], true);
    assert_eq!(status["bundle_key"], false);
    assert_eq!(
        status["install_url"],
        "https://github.com/apps/preci-stub/installations/new"
    );
    assert!(!status.to_string().contains("s3cret"));

    // The wizard's next step: the key that `preci policy key` printed, with the setup token.
    let key = SecretKey::generate().public().to_string();
    let body = json!({"public_key": key});
    let added = with_token(&app, Method::POST, "/api/v1/bundle-keys", &second, body).await;
    assert_eq!(added.status, StatusCode::NO_CONTENT, "{}", added.text);
    let status = with_token(
        &app,
        Method::GET,
        "/api/v1/setup/status",
        &second,
        Value::Null,
    )
    .await;
    assert_eq!(status.json()["bundle_key"], true);
}

#[tokio::test]
async fn setup_cant_finish_with_a_step_missing() {
    let app = test_app();
    let token = setup_token(&app);
    let finish = async |app: &App, token: &str| {
        with_token(
            app,
            Method::POST,
            "/api/v1/setup/finish",
            token,
            Value::Null,
        )
        .await
    };
    let answer = finish(&app, &token).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    let said = answer.json();
    assert_eq!(said["error"], "setup_incomplete");
    let message = said["message"].as_str().unwrap();
    for step in [
        "sign-in provider",
        "as the admin",
        "GitHub App",
        "public key",
        "first policy",
    ] {
        assert!(message.contains(step), "{step}: {message}");
    }
    assert_eq!(said["next"], "Next: save the sign-in provider.");

    // Only the sign-in is missing, and somebody else's isn't enough.
    let (app, token) = almost_set_up().await;
    sign_in(&app, "bob@acme.test", false);
    let answer = finish(&app, &token).await.json();
    assert_eq!(
        answer["message"],
        "Setup can't be finished yet. Still to do: sign in once as the admin."
    );
    // The refusal changed nothing: the link still works.
    sign_in(&app, "Ana@acme.test", true);
    assert_eq!(finish(&app, &token).await.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn setup_says_who_signed_in_without_being_admin() {
    let (app, token) = almost_set_up().await;
    sign_in(&app, "bob@acme.test", false);
    advance(&app, 1);
    sign_in(&app, "Ana@acme.test", false);
    let status = async || {
        with_token(
            &app,
            Method::GET,
            "/api/v1/setup/status",
            &token,
            Value::Null,
        )
        .await
        .json()
    };
    let now = status().await;
    assert_eq!(now["admin_signed_in"], false);
    let bob = json!({
        "issuer": "https://id.test", "subject": "bob@acme.test", "email": "bob@acme.test",
        "name": null, "expected": "ana@acme.test", "why": "other_address",
    });
    let ana = json!({
        "issuer": "https://id.test", "subject": "Ana@acme.test", "email": "Ana@acme.test",
        "name": null, "expected": "ana@acme.test", "why": "not_verified",
    });
    assert_eq!(now["not_admin"], json!([ana, bob]));

    // However many others sign in, the one who can be confirmed stays on the page.
    advance(&app, 1);
    for n in 0..9 {
        sign_in(&app, &format!("dev{n}@acme.test"), false);
    }
    let now = status().await;
    assert_eq!(now["not_admin"][0], ana);
    assert_eq!(now["not_admin"].as_array().unwrap().len(), 4);

    // The wizard's button sends what the status said.
    let body = json!({"issuer": ana["issuer"], "subject": ana["subject"]});
    let path = "/api/v1/setup/admin";
    let answer = with_token(&app, Method::POST, path, &token, body).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.text);
    let now = status().await;
    assert_eq!(now["admin_signed_in"], true);
    assert_eq!(now["not_admin"], json!([]));
}

#[tokio::test]
async fn wizard_closed_after_setup() {
    let (app, token) = almost_set_up().await;
    sign_in(&app, "ana@acme.test", true);

    // Two clicks at once: one of them finishes setup.
    let finish = || {
        with_token(
            &app,
            Method::POST,
            "/api/v1/setup/finish",
            &token,
            Value::Null,
        )
    };
    let (one, two) = tokio::join!(finish(), finish());
    let done = [&one, &two]
        .iter()
        .filter(|answer| answer.status == StatusCode::NO_CONTENT)
        .count();
    assert_eq!(done, 1, "{} {}", one.text, two.text);

    // Every setup call is refused from now on, and changes nothing.
    let provider = settings::get(app.store.as_ref(), "oidc").unwrap();
    let key = SecretKey::generate().public().to_string();
    for (method, path, body) in [
        (Method::GET, "/api/v1/setup/status", Value::Null),
        (Method::POST, "/api/v1/setup/finish", Value::Null),
        (
            Method::POST,
            "/api/v1/setup/oidc",
            json!({"issuer": "https://evil.test", "client_id": "x", "client_secret": "x", "admin_email": "eve@evil.test"}),
        ),
        (Method::GET, "/api/v1/setup/github-app", Value::Null),
        (
            Method::POST,
            "/api/v1/bundle-keys",
            json!({"public_key": key}),
        ),
    ] {
        let answer = with_token(&app, method, path, &token, body).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(answer.json()["error"], "setup_link_invalid", "{path}");
    }
    let callback = "/setup/github-app/callback?code=x&state=y";
    let answer = call(&app, Method::GET, callback, &[], Value::Null).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(settings::get(app.store.as_ref(), "oidc").unwrap(), provider);

    // The page leads to the start page, and a restart prints no new link.
    let page = call(&app, Method::GET, "/setup", &[], Value::Null).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(page.headers[header::LOCATION], "http://127.0.0.1:8787/");
    assert_eq!(settings::start_setup(&app).unwrap(), None);
}
