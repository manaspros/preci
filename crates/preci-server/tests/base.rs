//! HTTP basics: who may call, what errors look like, and what never reaches a log.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::routing::{get, post};
use preci_server::auth::{DeviceCaller, SetupCaller, WebCaller};
use preci_server::http::{ApiError, MAX_BODY, blocking, finish};
use preci_server::settings::{self, DatabaseUrl, Options, Urls};
use preci_server::testutil::{
    admin_cookie, advance, device_session, host_session, setup_token, test_app, user_cookie,
};
use preci_server::{App, router, vals};
use serde_json::Value;
use tower::ServiceExt;

/// Routes that need each kind of caller, with the same layers as the real router.
fn probe(app: &App) -> Router {
    let routes = Router::new()
        .route(
            "/device",
            get(|caller: DeviceCaller| async move { caller.device_id }),
        )
        .route(
            "/web",
            get(|caller: WebCaller| async move { caller.admin.to_string() })
                .post(|_: WebCaller| async { "written" }),
        )
        .route("/setup-only", post(|_: SetupCaller| async { "setup" }))
        .route("/ignores-body", post(|| async { "ok" }))
        .route("/reads-body", post(|body: String| async move { body }))
        .route(
            "/broken",
            get(
                |axum::extract::State(app): axum::extract::State<App>| async move {
                    blocking(&app, |app| {
                        app.store.exec("SELECT secret_detail FROM nowhere", &[])?;
                        Ok(())
                    })
                    .await
                },
            ),
        );
    finish(routes, app.clone())
}

fn request(method: Method, path: &str) -> axum::http::request::Builder {
    Request::builder().method(method).uri(path)
}

fn empty(builder: axum::http::request::Builder) -> Request<Body> {
    builder.body(Body::empty()).unwrap()
}

async fn send(router: Router, request: Request<Body>) -> (StatusCode, String) {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

/// Sends a request that must be refused, and returns the error body.
async fn refused(router: Router, request: Request<Body>, status: StatusCode) -> Value {
    let (got, body) = send(router, request).await;
    assert_eq!(got, status, "{body}");
    let body: Value = serde_json::from_str(&body).expect("errors are JSON");
    for field in ["error", "message", "next"] {
        assert!(
            body[field].as_str().is_some_and(|text| !text.is_empty()),
            "{field} missing in {body}"
        );
    }
    body
}

fn bearer(path: &str, token: &str) -> Request<Body> {
    empty(request(Method::GET, path).header(header::AUTHORIZATION, format!("Bearer {token}")))
}

#[tokio::test]
async fn device_token_is_accepted() {
    let app = test_app();
    let (_key, token) = device_session(&app);
    let (status, device) = send(probe(&app), bearer("/device", &token)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!device.is_empty());
    // The scheme's case doesn't matter.
    let lower = empty(
        request(Method::GET, "/device").header(header::AUTHORIZATION, format!("bearer {token}")),
    );
    assert_eq!(send(probe(&app), lower).await.0, StatusCode::OK);
}

#[tokio::test]
async fn expired_or_unknown_token_is_401() {
    let app = test_app();
    let next = format!("preci login {}", app.urls.public);
    let unauthorized = StatusCode::UNAUTHORIZED;

    let none = empty(request(Method::GET, "/device"));
    assert_eq!(refused(probe(&app), none, unauthorized).await["next"], next);
    let unknown = bearer("/device", "nope");
    assert_eq!(
        refused(probe(&app), unknown, unauthorized).await["next"],
        next
    );

    let (_key, token) = device_session(&app);
    // A value the device should sign is not a token.
    app.store
        .exec("UPDATE tokens SET kind = 'challenge'", &[])
        .unwrap();
    refused(probe(&app), bearer("/device", &token), unauthorized).await;
    app.store
        .exec("UPDATE tokens SET kind = 'session'", &[])
        .unwrap();
    assert_eq!(
        send(probe(&app), bearer("/device", &token)).await.0,
        StatusCode::OK
    );

    advance(&app, 3600);
    let expired = bearer("/device", &token);
    assert_eq!(
        refused(probe(&app), expired, unauthorized).await["next"],
        next
    );
}

#[tokio::test]
async fn revoked_or_expired_device_is_401() {
    for change in [
        "UPDATE devices SET revoked_at = 1",
        "UPDATE devices SET expires_at = 1",
    ] {
        let app = test_app();
        let (_key, token) = device_session(&app);
        app.store.exec(change, &[]).unwrap();
        refused(
            probe(&app),
            bearer("/device", &token),
            StatusCode::UNAUTHORIZED,
        )
        .await;
    }
}

#[tokio::test]
async fn secrets_are_stored_only_as_hashes() {
    let app = test_app();
    let (_key, token) = device_session(&app);
    let cookie = admin_cookie(&app);
    let setup = setup_token(&app);
    let session = cookie.split_once('=').unwrap().1;
    for (table, column) in [
        ("tokens", "token_hash"),
        ("web_sessions", "token_hash"),
        ("settings", "value"),
    ] {
        let rows = app
            .store
            .query(&format!("SELECT {column} AS v FROM {table}"), &[])
            .unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            let value = row.text("v").unwrap();
            assert!(![token.as_str(), session, setup.as_str()].contains(&value));
        }
    }
}

#[tokio::test]
async fn cookie_write_needs_same_origin() {
    let app = test_app();
    let cookie = admin_cookie(&app);
    let write = |origin: Option<&str>| {
        let mut builder = request(Method::POST, "/web").header(header::COOKIE, &cookie);
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        empty(builder)
    };
    let own = app.urls.origin();
    assert_eq!(
        send(probe(&app), write(Some(&own))).await,
        (StatusCode::OK, "written".into())
    );
    for foreign in [
        Some("https://evil.test"),
        Some("null"),
        Some("http://127.0.0.1:1"),
        None,
    ] {
        refused(probe(&app), write(foreign), StatusCode::FORBIDDEN).await;
    }
    // Reading needs no Origin: browsers don't send one.
    let read = empty(request(Method::GET, "/web").header(header::COOKIE, &cookie));
    assert_eq!(
        send(probe(&app), read).await,
        (StatusCode::OK, "true".into())
    );
}

#[tokio::test]
async fn web_session_expires_and_says_who_is_admin() {
    let app = test_app();
    let get = |path: &str, cookie: &str| {
        empty(
            request(Method::GET, path).header(header::COOKIE, format!("theme=dark; {cookie}; x=y")),
        )
    };
    let user = user_cookie(&app);
    assert_eq!(
        send(probe(&app), get("/web", &user)).await,
        (StatusCode::OK, "false".into())
    );
    let admin = admin_cookie(&app);
    assert_eq!(
        send(probe(&app), get("/web", &admin)).await,
        (StatusCode::OK, "true".into())
    );
    refused(
        probe(&app),
        empty(request(Method::GET, "/web")),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    advance(&app, 24 * 3600);
    refused(probe(&app), get("/web", &admin), StatusCode::UNAUTHORIZED).await;
}

#[tokio::test]
async fn setup_token_dies_after_setup() {
    let app = test_app();
    let first = setup_token(&app);
    let call = |token: &str| {
        empty(
            request(Method::POST, "/setup-only")
                .header(header::AUTHORIZATION, format!("Bearer {token}")),
        )
    };
    let (status, _) = send(probe(&app), call(&first)).await;
    assert_eq!(status, StatusCode::OK);
    refused(probe(&app), call("nope"), StatusCode::UNAUTHORIZED).await;

    // A restart before setup is finished prints a new link, and the old one stops working.
    let second = settings::start_setup(&app).unwrap().expect("not finished");
    refused(probe(&app), call(&first), StatusCode::UNAUTHORIZED).await;
    assert_eq!(send(probe(&app), call(&second)).await.0, StatusCode::OK);

    settings::finish_setup(app.store.as_ref()).unwrap();
    refused(probe(&app), call(&second), StatusCode::UNAUTHORIZED).await;
    assert_eq!(settings::start_setup(&app).unwrap(), None);
    refused(probe(&app), call(&second), StatusCode::UNAUTHORIZED).await;
}

/// The paths of a router, read from its `Debug` output: axum has no public list.
/// axum is pinned by Cargo.lock; if an update changes the format, the test fails on the empty set.
fn paths_of(router: &Router<App>) -> BTreeSet<String> {
    let debug = format!("{router:?}");
    // axum keeps its own entries, "/" among them, in the fallback router printed after ours.
    let debug = debug.split("fallback_router").next().unwrap();
    let mut paths = BTreeSet::new();
    for part in debug.split("RouteId(").skip(1) {
        let Some((_, rest)) = part.split_once("): \"") else {
            continue;
        };
        let path = rest.split('"').next().unwrap();
        paths.insert(path.to_string());
    }
    paths
}

#[tokio::test]
async fn every_route_is_in_openapi() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/api.openapi.yaml");
    let spec: Value = serde_norway::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let spec = spec["paths"].as_object().unwrap();
    let documented: BTreeSet<String> = spec.keys().cloned().collect();
    let served = paths_of(&preci_server::routes());
    assert!(served.contains("/healthz"), "can't read the router's paths");
    assert_eq!(served, documented);

    // And each path serves exactly the documented methods.
    let app = test_app();
    for (path, item) in spec {
        let url = path.replace(['{', '}'], "");
        for method in ["get", "post", "put", "delete", "patch"] {
            let documented = item.get(method).is_some();
            let method: Method = method.to_uppercase().parse().unwrap();
            let (status, body) =
                send(router(app.clone()), empty(request(method.clone(), &url))).await;
            let served = status != StatusCode::METHOD_NOT_ALLOWED;
            assert_eq!(served, documented, "{method} {path}");
            assert!(
                !body.contains("\"no_such_route\""),
                "{method} {path}: {body}"
            );
        }
    }
}

/// The kinds of login one operation accepts, from its `security` list.
fn logins(operation: &Value) -> Vec<String> {
    let security = operation["security"].as_array().expect("a security list");
    let names = |one: &Value| one.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    security.iter().flat_map(names).collect()
}

/// Each route turns away every kind of caller its `security` doesn't name, and lets the named ones
/// past the login.
#[tokio::test]
async fn every_route_enforces_its_documented_login() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/api.openapi.yaml");
    let spec: Value = serde_norway::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let mut checked = 0;
    for (path, item) in spec["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            let accepted = logins(operation);
            for known in &accepted {
                // No route asks for an admin: that is `preci-server admin`, on the server's own machine.
                let kinds = ["device", "host", "web", "setup", "scim", "llm_run"];
                assert!(kinds.contains(&known.as_str()), "{known}");
            }
            if accepted.is_empty() {
                continue;
            }
            let app = test_app();
            let url = path.replace(['{', '}'], "");
            let method: Method = method.to_uppercase().parse().unwrap();
            let origin = app.urls.origin();
            let call = |name: Option<(header::HeaderName, String)>, origin: &str| {
                let mut builder = request(method.clone(), &url).header(header::ORIGIN, origin);
                if let Some((name, value)) = name {
                    builder = builder.header(name, value);
                }
                send(router(app.clone()), empty(builder))
            };
            let bearer = |token: String| Some((header::AUTHORIZATION, format!("Bearer {token}")));
            let cookie = |cookie: String| Some((header::COOKIE, cookie));

            let (status, body) = call(None, &origin).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}: {body}");
            checked += 1;

            let admin = admin_cookie(&app);
            for (kind, credential) in [
                ("wrong", bearer("0".repeat(64))),
                ("device", bearer(device_session(&app).1)),
                ("host", bearer(host_session(&app).1)),
                ("web", cookie(user_cookie(&app))),
                ("admin", cookie(admin.clone())),
                // Last: once an admin exists, the setup link can do less.
                ("setup", bearer(setup_token(&app))),
            ] {
                // An admin is also a signed-in person.
                let allowed = accepted.iter().any(|name| name == kind)
                    || (kind == "admin" && accepted.iter().any(|name| name == "web"));
                if kind == "setup" {
                    app.store.exec("UPDATE users SET admin = 0", &[]).unwrap();
                }
                let (status, body) = call(credential, &origin).await;
                let refused = matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN);
                assert_eq!(
                    !refused, allowed,
                    "{method} {path} as {kind}: {status} {body}"
                );
                assert!(
                    !status.is_server_error(),
                    "{method} {path} as {kind}: {body}"
                );
            }
            // A cookie counts for a write only from our own pages.
            if !method.is_safe() && accepted.iter().any(|name| name == "web") {
                app.store.exec("UPDATE users SET admin = 1", &[]).unwrap();
                let fresh = cookie(admin_cookie(&app));
                let (status, body) = call(fresh, "https://evil.test").await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
            }
        }
    }
    assert!(checked >= 10, "only {checked} routes were looked at");
}

#[tokio::test]
async fn healthz_is_200_and_unknown_paths_are_json() {
    let app = test_app();
    let health = empty(request(Method::GET, "/healthz"));
    assert_eq!(send(router(app.clone()), health).await.0, StatusCode::OK);
    let missing = empty(request(Method::GET, "/nope"));
    refused(router(app.clone()), missing, StatusCode::NOT_FOUND).await;
    let method = empty(request(Method::DELETE, "/healthz"));
    refused(router(app), method, StatusCode::METHOD_NOT_ALLOWED).await;
}

#[tokio::test]
async fn body_over_1_mib_is_413() {
    let app = test_app();
    assert_eq!(MAX_BODY, 1024 * 1024);
    for path in ["/ignores-body", "/reads-body"] {
        let post = |size: usize| {
            request(Method::POST, path)
                .body(Body::from(vec![b'a'; size]))
                .unwrap()
        };
        assert_eq!(send(probe(&app), post(MAX_BODY)).await.0, StatusCode::OK);
        refused(
            probe(&app),
            post(MAX_BODY + 1),
            StatusCode::PAYLOAD_TOO_LARGE,
        )
        .await;
    }
}

/// A body that is announced but never comes.
struct Stalled;

impl axum::body::HttpBody for Stalled {
    type Data = axum::body::Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        std::task::Poll::Pending
    }
}

#[tokio::test(start_paused = true)]
async fn a_body_that_never_comes_is_given_up() {
    let app = test_app();
    let stalled = request(Method::POST, "/ignores-body")
        .body(Body::new(Stalled))
        .unwrap();
    let answer = refused(probe(&app), stalled, StatusCode::REQUEST_TIMEOUT);
    // The clock is virtual, so neither limit takes real time.
    let answer = tokio::time::timeout(std::time::Duration::from_secs(120), answer).await;
    assert_eq!(answer.expect("an answer")["error"], "body_too_slow");
}

#[tokio::test]
async fn text_with_a_nul_is_a_400_on_every_database() {
    let app = test_app();
    let challenge = request(Method::POST, "/api/v1/session/challenge")
        .body(Body::from("{\"device_id\": \"\\u0000\"}"))
        .unwrap();
    refused(router(app), challenge, StatusCode::BAD_REQUEST).await;
}

#[tokio::test]
async fn internal_errors_hide_their_detail() {
    let app = test_app();
    let broken = empty(request(Method::GET, "/broken"));
    let body = refused(probe(&app), broken, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(!body.to_string().contains("nowhere"), "{body}");
}

#[tokio::test]
async fn api_error_passes_through_blocking() {
    let app = test_app();
    let error = blocking(&app, |_| -> anyhow::Result<()> {
        Err(ApiError::new(StatusCode::CONFLICT, "older", "Older.", "preci status").into())
    })
    .await
    .unwrap_err();
    assert_eq!((error.status, error.code), (StatusCode::CONFLICT, "older"));
}

#[test]
fn public_url_is_checked_and_gives_the_browser_origin() {
    let origin = |url: &str| Urls::new(url).unwrap().origin();
    assert_eq!(
        origin("https://preci.acme.test/"),
        "https://preci.acme.test"
    );
    assert_eq!(
        origin("HTTPS://Preci.Acme.test:443"),
        "https://preci.acme.test"
    );
    assert_eq!(origin("http://localhost:8787"), "http://localhost:8787");
    assert_eq!(
        origin("https://acme.test:8443/preci"),
        "https://acme.test:8443"
    );
    assert_eq!(
        Urls::new("https://preci.acme.test/").unwrap().public,
        "https://preci.acme.test"
    );
    for bad in ["preci.acme.test", "ftp://a.test", "", "https://a.test/?x=1"] {
        assert!(Urls::new(bad).is_err(), "{bad}");
    }
}

#[test]
fn postgres_url_never_logged() {
    const PASSWORD: &str = "hunter2";
    // Port 1 refuses the connection, so the server stops with an error about the database.
    let urls = [
        "postgres://preci:hunter2@127.0.0.1:1/preci",
        "postgres://127.0.0.1:1/preci?user=preci&password=hunter2",
        "postgres://127.0.0.1:1/preci?user=preci&password=a@hunter2",
        "postgres://preci:hunter2@x@127.0.0.1:1/preci",
        "postgres://preci:hunter2@127.0.0.1:not-a-port/preci",
        "host=127.0.0.1 port=1 password=hunter2",
        "mysql://preci:hunter2@127.0.0.1/preci",
    ];
    let check = |url: &str| {
        let database = DatabaseUrl::new(url);
        assert!(!format!("{database:?} {database}").contains(PASSWORD));
        let options = <Options as clap::Parser>::parse_from([
            "preci-server",
            "--data",
            "x",
            "--database-url",
            url,
        ]);
        assert!(!format!("{options:?} {options:#?}").contains(PASSWORD));

        let data = tempfile::tempdir().unwrap();
        let server = |args: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_preci-server"))
                .args(args)
                .env("PRECI_DATABASE_URL", url)
                .env("PRECI_DATA", data.path())
                .env("PRECI_LISTEN", "127.0.0.1:0")
                .env("RUST_LOG", "trace")
                .output()
                .unwrap()
        };
        let output = server(&[]);
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success());
        assert!(!log.contains(PASSWORD), "{log}");
        assert!(
            log.contains("PRECI_DATABASE_URL"),
            "says what to fix: {log}"
        );

        let help = String::from_utf8(server(&["--help"]).stdout).unwrap();
        assert!(help.contains("PRECI_DATABASE_URL"));
        assert!(!help.contains(PASSWORD), "{help}");
    };
    // Side by side, because Windows takes seconds to give up on a closed port.
    std::thread::scope(|scope| {
        for url in urls {
            scope.spawn(move || check(url));
        }
    });
}

#[test]
fn first_start_prints_the_setup_link_and_serves_healthz() {
    use std::io::{BufRead, BufReader, Read, Write};

    let data = tempfile::tempdir().unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_preci-server"))
        .args(["--listen", "127.0.0.1:0", "--data"])
        .arg(data.path())
        .env_remove("PRECI_DATABASE_URL")
        .env_remove("PRECI_PUBLIC_URL")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let line = lines
        .find(|line| line.as_ref().is_ok_and(|line| line.starts_with("Open ")))
        .expect("the setup line")
        .unwrap();
    let url = line
        .strip_prefix("Open ")
        .and_then(|rest| rest.strip_suffix(" to finish setup"))
        .unwrap();
    let (base, token) = url.split_once("/setup?token=").unwrap();
    assert_eq!(token.len(), 64, "32 random bytes");

    // The printed address is the real one, although the port was picked by the system.
    let mut stream = std::net::TcpStream::connect(base.strip_prefix("http://").unwrap()).unwrap();
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let file = std::fs::read(data.path().join("preci.db")).unwrap();
    assert!(
        !file.windows(64).any(|bytes| bytes == token.as_bytes()),
        "the token is stored as a hash"
    );
}

#[test]
fn a_server_without_policy_or_app_never_reports_success() {
    let app = test_app();
    preci_server::evaluate::evaluate(&app, "github.com/acme/app", "aaa").unwrap();
    let heads = app.store.query("SELECT decision FROM heads", &[]).unwrap();
    assert!(heads.is_empty(), "nothing was decided");
    let pr = preci_server::app::PullRequest {
        number: 1,
        author: "dev".into(),
        head_sha: "aaa".into(),
        head_ref: "topic".into(),
        base_ref: "main".into(),
        from_fork: false,
        fork_hidden: false,
    };
    let files = ["a.rs".to_string()];
    let active = preci_server::overrides::active(&app, "github.com/acme/app", &pr, &files);
    assert!(active.unwrap().is_empty(), "nobody approved anything");
    // Nothing is waiting either.
    let rows = app
        .store
        .query("SELECT id FROM jobs WHERE state = $1", &vals!["pending"])
        .unwrap();
    assert!(rows.is_empty());
}
