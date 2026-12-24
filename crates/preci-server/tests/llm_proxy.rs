//! The org model proxy: who may use it, what it may spend, and that the org's key stays inside.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use futures_util::StreamExt;
use preci_attest::bundle::{BUNDLE_SCHEMA, BundlePayload, sign_bundle};
use preci_attest::keys::SecretKey;
use preci_llm::Provider;
use preci_server::clock::ManualClock;
use preci_server::llm_proxy::{self, RunReceipts, receipts};
use preci_server::settings::{self, DatabaseUrl, Urls};
use preci_server::store::{Row, Store, Val, open_postgres, open_sqlite};
use preci_server::testutil::{
    START, admin_cookie, advance, device_session, host_session, outcome, test_app,
};
use preci_server::{App, router, vals};
use preci_stubs::StubLlm;
use serde_json::{Value, json};
use tower::ServiceExt;

const REPO: &str = "github.com/acme/app";
const SHA: &str = "1111111111111111111111111111111111111111";
const KEY: &str = "sk-org-0123456789abcdef-secret";
const MESSAGES: &str = "/llm/anthropic/v1/messages";
const CHAT: &str = "/llm/openai/v1/chat/completions";
const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
/// The proxy is on and nothing in it is limited.
const ON: &str = "  required: false\n";

// ---- helpers ----------------------------------------------------------------

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }

    #[track_caller]
    fn is(self, status: StatusCode) -> Self {
        assert_eq!(self.status, status, "{}", self.text);
        self
    }

    /// An error of our own API. Returns the whole text.
    #[track_caller]
    fn refused(self, status: StatusCode, code: &str) -> String {
        let answer = self.is(status);
        assert_eq!(answer.json()["error"], code, "{}", answer.text);
        assert!(!answer.json()["next"].as_str().unwrap().is_empty());
        answer.text
    }

    /// An error in the shape that the providers' SDKs read. Returns its message.
    #[track_caller]
    fn provider_error(self, status: StatusCode) -> String {
        let answer = self.is(status);
        let body = answer.json();
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.starts_with("preci: "), "{}", answer.text);
        assert!(body["error"]["type"].is_string(), "{}", answer.text);
        message.to_string()
    }
}

async fn send(app: &App, method: Method, path: &str, auth: &[(&str, &str)], body: Body) -> Answer {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in auth {
        request = request.header(*name, *value);
    }
    let request = request.body(body).unwrap();
    let response = router(app.clone()).oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    // A body that breaks off is what some tests are about.
    let mut bytes = Vec::new();
    let mut chunks = body.into_data_stream();
    while let Some(Ok(chunk)) = chunks.next().await {
        bytes.extend_from_slice(&chunk);
    }
    Answer {
        status: parts.status,
        headers: parts.headers,
        text: String::from_utf8(bytes).unwrap(),
    }
}

fn json_body(value: &Value) -> Body {
    Body::from(value.to_string())
}

/// Stores a policy as the publish route does. `proxy` is the inside of `model_proxy`.
fn publish(app: &App, version: i64, proxy: &str) {
    let proxy = match proxy {
        "" => String::new(),
        proxy => format!("model_proxy:\n{proxy}"),
    };
    let key = SecretKey::generate();
    let now = app.clock.now();
    let payload = BundlePayload {
        schema: BUNDLE_SCHEMA,
        org: "acme".into(),
        server: None,
        version: version as u64,
        issued_at: now,
        expires_at: now + 30 * DAY,
        source_commit: "2".repeat(40),
        files: BTreeMap::from([("org.yml".to_string(), format!("name: acme\n{proxy}"))]),
    };
    let public = key.public().to_string();
    app.store
        .exec(
            "INSERT INTO bundle_keys (public_key, created_at) VALUES ($1, $2)",
            &vals![&public, now],
        )
        .unwrap();
    app.store
        .exec(
            "INSERT INTO bundles (version, envelope, public_key, source_commit, issued_at, \
             expires_at, published_at) VALUES ($1, $2, $3, $4, $5, $6, $5)",
            &vals![
                version,
                serde_json::to_string(&sign_bundle(&payload, &key)).unwrap(),
                &public,
                "2".repeat(40),
                now,
                now + 30 * DAY
            ],
        )
        .unwrap();
}

/// An [`Answer`] of an admin function.
fn answered((status, body): (StatusCode, Value)) -> Answer {
    Answer {
        status,
        headers: HeaderMap::new(),
        text: body.to_string(),
    }
}

async fn save_provider(app: &App, provider: &str, url: &str, key: &str) -> Answer {
    let provider = match provider {
        "anthropic" => Provider::Anthropic,
        _ => Provider::Openai,
    };
    answered(outcome(llm_proxy::save_provider(app, provider, url, key)))
}

/// A server whose policy turns the proxy on, with `stub` behind both providers.
async fn proxied(proxy: &str) -> (App, StubLlm) {
    let app = test_app();
    let stub = StubLlm::start();
    stub.require_key(KEY);
    set_up(&app, &stub, proxy).await;
    (app, stub)
}

async fn set_up(app: &App, stub: &StubLlm, proxy: &str) {
    publish(app, 1, proxy);
    for provider in ["anthropic", "openai"] {
        save_provider(app, provider, &stub.url(), KEY)
            .await
            .is(StatusCode::NO_CONTENT);
    }
}

struct Device {
    id: String,
    bearer: String,
}

impl Device {
    fn new(app: &App) -> Self {
        Self::with(app, device_session(app))
    }

    fn host(app: &App) -> Self {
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
            id: rows[0].text("id").unwrap().into(),
            bearer: format!("Bearer {token}"),
        }
    }

    /// Asks for a run with `change` on top of a plain request.
    async fn ask(&self, app: &App, change: Value) -> Answer {
        let mut body = json!({
            "repo": REPO, "commit": SHA, "check": "evals", "trial": 1,
            "budget": {"tokens": 1_000_000},
        });
        for (key, value) in change.as_object().unwrap() {
            body[key] = value.clone();
        }
        let auth = [("authorization", self.bearer.as_str())];
        send(
            app,
            Method::POST,
            "/api/v1/llm/runs",
            &auth,
            json_body(&body),
        )
        .await
    }

    async fn run(&self, app: &App, change: Value) -> Run {
        let body = self.ask(app, change).await.is(StatusCode::OK).json();
        Run {
            id: body["id"].as_str().unwrap().into(),
            token: body["token"].as_str().unwrap().into(),
            budget: body["budget"].clone(),
        }
    }

    async fn read(&self, app: &App, run: &Run) -> Answer {
        let auth = [("authorization", self.bearer.as_str())];
        let path = format!("/api/v1/llm/runs/{}", run.id);
        send(app, Method::GET, &path, &auth, Body::empty()).await
    }

    /// `[tokens, calls, cached]` of a run.
    async fn spent(&self, app: &App, run: &Run) -> [u64; 3] {
        let body = self.read(app, run).await.is(StatusCode::OK).json();
        [&body["spent"]["tokens"], &body["calls"], &body["cached"]].map(|n| n.as_u64().unwrap())
    }
}

struct Run {
    id: String,
    token: String,
    budget: Value,
}

impl Run {
    async fn post(&self, app: &App, path: &str, body: &Value) -> Answer {
        let bearer = format!("Bearer {}", self.token);
        let auth = [("authorization", bearer.as_str())];
        send(app, Method::POST, path, &auth, json_body(body)).await
    }

    async fn say(&self, app: &App, text: &str) -> Answer {
        self.post(app, MESSAGES, &message(text)).await
    }
}

/// Estimated at about 125 tokens; the stub reports 100.
fn message(text: &str) -> Value {
    json!({"model": "m1", "max_tokens": 100, "messages": [{"role": "user", "content": text}]})
}

fn text_of(answer: &Answer) -> String {
    answer.json()["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

fn revoke(app: &App, device: &Device) {
    app.store
        .exec(
            "UPDATE devices SET revoked_at = $1 WHERE id = $2",
            &vals![app.clock.now(), &device.id],
        )
        .unwrap();
}

/// Everything in the database as text, by table.
fn dump(app: &App) -> BTreeMap<String, String> {
    let tables = app
        .store
        .query("SELECT name FROM sqlite_master WHERE type = 'table'", &[])
        .unwrap();
    tables
        .iter()
        .map(|table| table.text("name").unwrap().to_string())
        .map(|name| {
            let rows = app
                .store
                .query(&format!("SELECT * FROM {name}"), &[])
                .unwrap();
            (name, format!("{rows:?}"))
        })
        .collect()
}

/// Everything this process logs, at the most talkative level.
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

/// A dump of a request has 16 bytes on each line, so this looks for any 8 of the key's.
#[track_caller]
fn assert_key_not_logged() {
    let logged = String::from_utf8_lossy(&log().0.lock().unwrap()).into_owned();
    for part in KEY.as_bytes().windows(8) {
        let part = std::str::from_utf8(part).unwrap();
        let line = logged.lines().find(|line| line.contains(part));
        assert_eq!(line, None, "the log has the key");
    }
}

fn log() -> &'static Log {
    static LOG: OnceLock<Log> = OnceLock::new();
    LOG.get_or_init(|| {
        let log = Log::default();
        let writer = log.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
            .with_writer(move || writer.clone())
            .init();
        log
    })
}

/// Reads one request to its end. Closing a connection with unread data can lose the answer.
fn read_request(stream: &TcpStream) {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        if line == "\r\n" || line.is_empty() {
            break;
        }
    }
    reader.read_exact(&mut vec![0; length]).unwrap();
}

/// A provider that sends its answer piece by piece, when the test says so.
struct Slow {
    url: String,
    pieces: mpsc::Sender<String>,
}

impl Slow {
    /// Answers one request with an event stream. Dropping `pieces` breaks the answer off.
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (pieces, coming) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            read_request(&stream);
            let mut stream = stream;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
                .unwrap();
            for piece in coming {
                let chunk = format!("{:x}\r\n{piece}\r\n", piece.len());
                if stream.write_all(chunk.as_bytes()).is_err() {
                    return;
                }
            }
        });
        Self { url, pieces }
    }

    fn event(&self, event: Value) {
        let kind = event["type"].as_str().unwrap();
        let _ = self
            .pieces
            .send(format!("event: {kind}\ndata: {event}\n\n"));
    }

    fn begin(&self) {
        self.event(json!({"type": "message_start", "message": {"usage": {"input_tokens": 80, "output_tokens": 1}}}));
    }
}

fn streamed(text: &str) -> Value {
    let mut body = message(text);
    body["stream"] = json!(true);
    body
}

async fn open_stream(app: &App, run: &Run) -> axum::body::BodyDataStream {
    let request = Request::builder()
        .method(Method::POST)
        .uri(MESSAGES)
        .header("authorization", format!("Bearer {}", run.token))
        .body(json_body(&streamed("hi")))
        .unwrap();
    let response = router(app.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().into_data_stream()
}

async fn soon<T>(what: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), what)
        .await
        .expect("an answer within 20 seconds")
}

// ---- the key ----------------------------------------------------------------

#[tokio::test]
async fn call_is_forwarded_with_the_org_key() {
    let (app, stub) = proxied(ON).await;
    let run = Device::new(&app).run(&app, json!({})).await;
    // SDKs send their own key header, and tools bring headers that say something about the laptop.
    let auth = [
        ("x-api-key", run.token.as_str()),
        ("anthropic-version", "2023-06-01"),
        ("anthropic-beta", "some-beta"),
        ("cookie", "a=b"),
        ("x-forwarded-for", "10.1.2.3"),
        ("openai-organization", "someone"),
    ];
    let path = format!("{MESSAGES}?beta=true");
    let answer = send(
        &app,
        Method::POST,
        &path,
        &auth,
        json_body(&message("case 3")),
    )
    .await
    .is(StatusCode::OK);
    assert_eq!(text_of(&answer), "right");

    let call = &stub.calls()[0];
    assert_eq!(call.path, "/v1/messages");
    let bearer = format!("Bearer {KEY}");
    assert_eq!(call.header("authorization"), Some(bearer.as_str()));
    assert_eq!(call.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(call.header("anthropic-beta"), Some("some-beta"));
    for name in [
        "x-api-key",
        "cookie",
        "x-forwarded-for",
        "openai-organization",
    ] {
        assert_eq!(call.header(name), None, "{name}");
    }

    let chat = json!({"model": "m1", "messages": [{"role": "user", "content": "case 3"}]});
    let answer = run.post(&app, CHAT, &chat).await.is(StatusCode::OK);
    assert_eq!(answer.json()["choices"][0]["message"]["content"], "right");
    let bearer = [("authorization", format!("Bearer {}", run.token))];
    let auth = bearer.each_ref().map(|(name, value)| (*name, &**value));
    let models = "/llm/openai/v1/models";
    send(&app, Method::GET, models, &auth, Body::empty())
        .await
        .is(StatusCode::OK);
}

#[tokio::test]
async fn key_never_leaves_the_server() {
    let log = log();
    let (app, stub) = proxied(&format!("{ON}  cache_hours: 1\n")).await;
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    let mut seen = Vec::new();
    let mut keep = |answer: Answer| seen.push(format!("{:?} {}", answer.headers, answer.text));

    keep(run.say(&app, "PROMPT-TEXT").await.is(StatusCode::OK));
    for status in [400, 401, 403, 429, 500] {
        stub.fail_next(status);
        keep(run.say(&app, "again").await);
    }
    // A provider that quotes the key, in the body and in a header.
    let quoting = quoting_provider();
    let saved = save_provider(&app, "anthropic", &quoting, KEY).await;
    keep(saved.is(StatusCode::NO_CONTENT));
    let quoted = run.say(&app, "quote").await;
    assert_eq!(quoted.status, StatusCode::BAD_REQUEST);
    assert!(quoted.text.contains("[hidden]"), "{}", quoted.text);
    keep(quoted);
    // Nobody listens there any more.
    let port = TcpListener::bind("127.0.0.1:0").unwrap();
    let gone = format!("http://{}", port.local_addr().unwrap());
    drop(port);
    save_provider(&app, "anthropic", &gone, KEY)
        .await
        .is(StatusCode::NO_CONTENT);
    let unreachable = run.say(&app, "gone").await.is(StatusCode::BAD_GATEWAY);
    // An operator behind a mandatory proxy has to learn that it can't work.
    assert!(
        unreachable.text.contains("HTTP proxy"),
        "{}",
        unreachable.text
    );
    keep(unreachable);
    // Requests to save a key that are turned down.
    keep(save_provider(&app, "anthropic", "http://example.com", KEY).await);
    keep(save_provider(&app, "nobody", &gone, KEY).await);
    keep(save_provider(&app, "openai", &gone, &format!("{KEY}\n{KEY}")).await);

    // Every page and list that an admin or the device can read.
    let spec: Value = serde_norway::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../schemas/api.openapi.yaml"
        ))
        .unwrap(),
    )
    .unwrap();
    let admin = admin_cookie(&app);
    for (path, item) in spec["paths"].as_object().unwrap() {
        if item.get("get").is_none() {
            continue;
        }
        let path = path.replace("{id}", &run.id).replace(['{', '}'], "");
        for auth in [
            ("cookie", admin.as_str()),
            ("authorization", device.bearer.as_str()),
        ] {
            keep(send(&app, Method::GET, &path, &[auth], Body::empty()).await);
        }
    }

    for text in &seen {
        assert!(!text.contains("sk-org"), "{text}");
    }
    for (table, rows) in dump(&app) {
        // Kept like the server's other credentials, which only an operator can read.
        assert_eq!(rows.contains("sk-org"), table == "settings", "{table}");
        assert!(!rows.contains("PROMPT-TEXT"), "{table}");
        assert!(!rows.contains(&run.token), "{table}");
    }
    let logged = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    assert!(!logged.is_empty());
    assert_key_not_logged();
    assert!(!logged.contains("PROMPT-TEXT"), "the log has a prompt");
    assert!(!logged.contains(&run.token), "the log has a run token");
}

/// Answers every request with a 400 that repeats the caller's key.
fn quoting_provider() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            read_request(&stream);
            let body = format!("{{\"error\":{{\"message\":\"bad key {KEY}\"}}}}");
            let _ = write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nrequest-id: {KEY}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

/// Providers show part of a key they refuse, so their text isn't passed on.
#[tokio::test]
async fn refused_org_key_is_reported_without_the_providers_text() {
    let (app, stub) = proxied(ON).await;
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    stub.require_key("another key");
    let answer = run.say(&app, "hi").await;
    assert!(!answer.text.contains("stub error"), "{}", answer.text);
    let message = answer.provider_error(StatusCode::BAD_GATEWAY);
    assert!(message.contains("admin"), "{message}");
    assert_eq!(device.spent(&app, &run).await, [0, 0, 0]);
}

#[tokio::test]
async fn a_key_that_no_provider_gives_is_refused() {
    let app = test_app();
    for key in ["", " ", "with space", "line\nbreak", "ключ"] {
        save_provider(&app, "openai", "https://api.openai.com", key)
            .await
            .refused(StatusCode::BAD_REQUEST, "bad_key");
    }
}

// ---- where calls go ---------------------------------------------------------

#[tokio::test]
async fn base_url_must_be_https_unless_loopback() {
    let app = test_app();
    for url in [
        "http://api.example.com",
        "ftp://api.example.com",
        "api.example.com",
        "",
        "https://user:pw@api.example.com",
        "https://api.example.com/?a=b",
        "https://api.example.com/#a",
        // Inside our own network.
        "http://10.0.0.1",
        "https://10.0.0.1",
        "https://172.16.0.1",
        "https://192.168.1.1/v1",
        "https://169.254.169.254",
        "https://100.64.0.1",
        "https://0.0.0.0",
        "https://[fd00::1]",
        "https://[fe80::1]",
        "https://[::ffff:10.0.0.1]",
        "https://[64:ff9b::a00:1]",
        "https://2852039166",
    ] {
        save_provider(&app, "anthropic", url, KEY)
            .await
            .refused(StatusCode::BAD_REQUEST, "bad_address");
    }
    for url in [
        "https://1.1.1.1",
        "https://1.1.1.1/v1/",
        "http://127.0.0.1:9",
        "http://[::1]:9",
    ] {
        save_provider(&app, "anthropic", url, KEY)
            .await
            .is(StatusCode::NO_CONTENT);
    }
}

/// A name can lead somewhere else than when it was saved.
#[tokio::test]
async fn address_is_checked_again_on_each_call() {
    let (app, _stub) = proxied(ON).await;
    let run = Device::new(&app).run(&app, json!({})).await;
    let moved = json!({"base_url": "https://169.254.169.254", "api_key": KEY}).to_string();
    settings::set(app.store.as_ref(), "model_provider_anthropic", &moved).unwrap();
    let message = run
        .say(&app, "hi")
        .await
        .provider_error(StatusCode::BAD_GATEWAY);
    assert!(message.contains("admin"), "{message}");
}

#[tokio::test]
async fn path_cannot_leave_the_provider() {
    let (app, stub) = proxied(ON).await;
    let run = Device::new(&app).run(&app, json!({})).await;
    for path in [
        "/llm/anthropic/../v1/messages",
        "/llm/anthropic/v1/../v1/messages",
        "/llm/anthropic/%2e%2e/v1/messages",
        "/llm/anthropic/v1/%2e%2e/v1/messages",
        "/llm/anthropic//evil.test/v1/messages",
        "/llm/anthropic/https://evil.test/v1/messages",
        "/llm/anthropic/v1/messages/",
        "/llm/anthropic/v1%2fmessages",
        "/llm/anthropic/@evil.test/v1/messages",
        "/llm/anthropic/v1/files",
        "/llm/anthropic/v1/messages/batches",
        "/llm/anthropic/v1/chat/completions",
        "/llm/openai/v1/messages",
        "/llm/openai/v1/organization/admin_api_keys",
        "/llm/evil.test/v1/messages",
    ] {
        let answer = run.post(&app, path, &message("hi")).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert!(stub.calls().is_empty());
}

#[tokio::test]
async fn redirect_is_not_followed() {
    let (app, stub) = proxied(ON).await;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let to = stub.url();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&stream);
        let _ = write!(
            stream,
            "HTTP/1.1 307 Moved\r\nlocation: {to}/v1/messages\r\ncontent-length: 0\r\n\r\n"
        );
    });
    save_provider(&app, "anthropic", &url, KEY)
        .await
        .is(StatusCode::NO_CONTENT);
    let run = Device::new(&app).run(&app, json!({})).await;
    run.say(&app, "hi")
        .await
        .provider_error(StatusCode::BAD_GATEWAY);
    assert!(stub.calls().is_empty());
}

#[tokio::test]
async fn model_not_on_the_list_is_403() {
    let (app, stub) = proxied("  models: [m1, m2]\n").await;
    let run = Device::new(&app).run(&app, json!({})).await;
    run.say(&app, "hi").await.is(StatusCode::OK);
    let tokens = "/llm/anthropic/v1/messages/count_tokens";
    let refused = [
        (MESSAGES, json!({"model": "m3", "messages": []})),
        (MESSAGES, json!({"messages": []})),
        (MESSAGES, json!({"model": "M1", "messages": []})),
        (tokens, json!({"model": "m3", "messages": []})),
        // A tool that calls a model of its own.
        (
            MESSAGES,
            json!({"model": "m1", "messages": [], "tools": [{"type": "advisor_20260301", "name": "advisor", "model": "m3"}]}),
        ),
    ];
    for (path, body) in refused {
        let message = run
            .post(&app, path, &body)
            .await
            .provider_error(StatusCode::FORBIDDEN);
        assert!(message.contains("m1, m2"), "{message}");
    }
    // Which of the two counts depends on who reads it.
    let twice = r#"{"model": "m3", "model": "m1", "max_tokens": 5, "messages": []}"#;
    let bearer = format!("Bearer {}", run.token);
    let auth = [("authorization", bearer.as_str())];
    send(&app, Method::POST, MESSAGES, &auth, Body::from(twice))
        .await
        .provider_error(StatusCode::BAD_REQUEST);
    assert_eq!(stub.calls().len(), 1);
}

#[tokio::test]
async fn proxy_off_says_how_to_turn_it_on() {
    let app = test_app();
    let device = Device::new(&app);
    device
        .ask(&app, json!({}))
        .await
        .refused(StatusCode::NOT_FOUND, "no_policy");
    publish(&app, 1, "");
    let text = device
        .ask(&app, json!({}))
        .await
        .refused(StatusCode::FORBIDDEN, "model_proxy_off");
    assert!(text.contains("model_proxy") && text.contains("org.yml"));

    // On, but nobody saved a key yet.
    publish(&app, 2, ON);
    device
        .ask(&app, json!({}))
        .await
        .refused(StatusCode::CONFLICT, "no_model_provider");
    let stub = StubLlm::start();
    save_provider(&app, "openai", &stub.url(), KEY)
        .await
        .is(StatusCode::NO_CONTENT);
    let run = device.run(&app, json!({})).await;
    let message = run
        .say(&app, "hi")
        .await
        .provider_error(StatusCode::CONFLICT);
    assert!(message.contains("anthropic"), "{message}");

    // Turned off while a run goes on.
    publish(&app, 3, "");
    let chat = json!({"model": "m1", "messages": []});
    run.post(&app, CHAT, &chat)
        .await
        .provider_error(StatusCode::FORBIDDEN);
    assert!(stub.calls().is_empty());

    // A policy that has expired allows nothing.
    publish(&app, 4, ON);
    app.store
        .exec("UPDATE devices SET expires_at = expires_at * 2", &[])
        .unwrap();
    app.store
        .exec("UPDATE tokens SET expires_at = expires_at * 2", &[])
        .unwrap();
    advance(&app, 30 * DAY);
    device
        .ask(&app, json!({}))
        .await
        .refused(StatusCode::CONFLICT, "bundle_expired");
}

// ---- budgets ----------------------------------------------------------------

#[tokio::test]
async fn org_cap_wins() {
    let (app, _stub) = proxied("  tokens_per_day: 10100\n").await;
    let device = Device::new(&app);
    let first = device.run(&app, json!({"budget": {"tokens": 200}})).await;
    assert_eq!(first.budget, json!({"tokens": 200}));
    first.say(&app, "hi").await.is(StatusCode::OK);

    let second = device
        .run(&app, json!({"budget": {"tokens": 1_000_000}}))
        .await;
    assert_eq!(second.budget, json!({"tokens": 10_000}));
    // Without a token cap of its own it still gets the org's.
    let third = device.run(&app, json!({"budget": {}})).await;
    assert_eq!(third.budget, json!({"tokens": 10_000}));
}

#[tokio::test]
async fn a_run_needs_a_budget() {
    let (app, _stub) = proxied(ON).await;
    let device = Device::new(&app);
    for budget in [json!({}), json!({"tokens": 0}), json!({"micro_usd": 0})] {
        device
            .ask(&app, json!({"budget": budget}))
            .await
            .refused(StatusCode::BAD_REQUEST, "bad_request");
    }
    // The server can count dollars only at the policy's prices.
    let text = device
        .ask(&app, json!({"budget": {"micro_usd": 5}}))
        .await
        .refused(StatusCode::CONFLICT, "no_prices");
    assert!(text.contains("prices"));
}

#[tokio::test]
async fn run_requests_are_checked() {
    let (app, _stub) = proxied(ON).await;
    let device = Device::new(&app);
    for change in [
        json!({"repo": "nothing"}),
        json!({"commit": "main"}),
        json!({"check": ""}),
        json!({"check": "a\nb"}),
        json!({"trial": 0}),
        json!({"trial": 1000}),
    ] {
        device
            .ask(&app, change)
            .await
            .refused(StatusCode::BAD_REQUEST, "bad_request");
    }
}

#[tokio::test]
async fn run_cap_holds() {
    let (app, stub) = proxied(ON).await;
    let device = Device::new(&app);
    let run = device.run(&app, json!({"budget": {"tokens": 250}})).await;
    run.say(&app, "one").await.is(StatusCode::OK);
    run.say(&app, "two").await.is(StatusCode::OK);
    let answer = run.say(&app, "three").await;
    assert_eq!(answer.headers["x-should-retry"], "false");
    let message = answer.provider_error(StatusCode::FORBIDDEN);
    assert!(message.contains("budget"), "{message}");
    assert_eq!(stub.calls().len(), 2);
    assert_eq!(device.spent(&app, &run).await, [200, 2, 0]);
}

#[tokio::test]
async fn day_cap_holds_across_runs_and_devices() {
    let (app, stub) = proxied("  tokens_per_day: 350\n").await;
    let (ann, bob) = (Device::new(&app), Device::new(&app));
    // Both were promised the whole day's budget.
    let first = ann.run(&app, json!({})).await;
    let second = bob.run(&app, json!({})).await;
    assert_eq!(second.budget, json!({"tokens": 350}));
    first.say(&app, "one").await.is(StatusCode::OK);
    second.say(&app, "two").await.is(StatusCode::OK);
    first.say(&app, "three").await.is(StatusCode::OK);
    let message = second
        .say(&app, "four")
        .await
        .provider_error(StatusCode::FORBIDDEN);
    assert!(message.contains("org") && message.contains("00:00 UTC"));
    assert_eq!(stub.calls().len(), 3);
}

/// Eight calls at once, all let through by a budget that has room for two.
#[tokio::test(flavor = "multi_thread")]
async fn parallel_calls_cannot_overspend() {
    let (app, stub) = proxied("  tokens_per_day: 300\n").await;
    let device = Device::new(&app);
    let mut runs = Vec::new();
    for _ in 0..8 {
        runs.push(device.run(&app, json!({})).await);
    }
    let calls = runs.into_iter().enumerate().map(|(n, run)| {
        let app = app.clone();
        tokio::spawn(async move { run.say(&app, &format!("call {n}")).await.status })
    });
    let mut passed = 0;
    for call in calls.collect::<Vec<_>>() {
        passed += usize::from(call.await.unwrap() == StatusCode::OK);
    }
    assert!((1..=2).contains(&passed), "{passed}");
    assert_eq!(stub.calls().len(), passed);
    assert!(stub.total_tokens() <= 300);
}

#[tokio::test]
async fn day_starts_at_utc_midnight() {
    let (app, _stub) = proxied("  tokens_per_day: 130\n").await;
    // Two seconds before midnight.
    advance(&app, DAY - 2 - START.rem_euclid(DAY));
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    run.say(&app, "one").await.is(StatusCode::OK);
    run.say(&app, "two").await.is(StatusCode::FORBIDDEN);
    device
        .ask(&app, json!({"budget": {"tokens": 5}}))
        .await
        .is(StatusCode::OK);
    advance(&app, 1);
    run.say(&app, "two").await.is(StatusCode::FORBIDDEN);
    advance(&app, 1);
    let new = device.run(&app, json!({})).await;
    new.say(&app, "two").await.is(StatusCode::OK);
}

#[tokio::test]
async fn spent_day_starts_no_run() {
    let (app, stub) = proxied("  tokens_per_day: 130\n").await;
    stub.usage(100, 30);
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    run.say(&app, "one").await.is(StatusCode::OK);
    device
        .ask(&app, json!({}))
        .await
        .refused(StatusCode::FORBIDDEN, "org_budget_spent");
}

/// A server that stops in the middle of a call leaves the estimate behind.
#[tokio::test(flavor = "multi_thread")]
async fn running_call_is_counted_in_the_database() {
    let (app, stub) = proxied(ON).await;
    let device = Device::new(&app);
    let run = Arc::new(device.run(&app, json!({"budget": {"tokens": 200}})).await);
    let hold = stub.hold();
    let (task_app, task_run) = (app.clone(), run.clone());
    let call = tokio::spawn(async move { task_run.say(&task_app, "one").await.status });
    while stub.calls().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Another server on the same database sees it, because nothing is kept in memory.
    let [tokens, calls, _] = device.spent(&app, &run).await;
    assert!((101..200).contains(&tokens), "{tokens}");
    assert_eq!(calls, 1);
    run.say(&app, "two").await.is(StatusCode::FORBIDDEN);
    drop(hold);
    assert_eq!(call.await.unwrap(), StatusCode::OK);
    assert_eq!(device.spent(&app, &run).await, [100, 1, 0]);
}

#[tokio::test]
async fn failed_call_is_free_and_broken_one_is_not() {
    let (app, stub) = proxied(ON).await;
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    stub.fail_next(529);
    let answer = run.say(&app, "one").await;
    assert_eq!(answer.status.as_u16(), 529);
    assert_eq!(device.spent(&app, &run).await, [0, 0, 0]);

    let slow = Slow::start();
    save_provider(&app, "anthropic", &slow.url, KEY)
        .await
        .is(StatusCode::NO_CONTENT);
    let mut body = open_stream(&app, &run).await;
    slow.begin();
    soon(body.next()).await.unwrap().unwrap();
    drop(slow);
    assert!(soon(body.next()).await.unwrap().is_err());
    let [tokens, calls, _] = device.spent(&app, &run).await;
    assert!(tokens > 120, "{tokens}");
    assert_eq!(calls, 1);
}

const PRICED: &str = "  usd_per_day: \"1.00\"\n  prices:\n    m1: { input: \"100\", output: \"1000\", cache_write: \"100\" }\n";

#[tokio::test]
async fn dollar_cap_holds() {
    let (app, stub) = proxied(PRICED).await;
    let device = Device::new(&app);
    // A call costs 80 * 100 + 20 * 1000 = 28,000 micro-dollars and is estimated at about 102,000.
    let run = device
        .run(&app, json!({"budget": {"micro_usd": 125_000}}))
        .await;
    assert_eq!(run.budget, json!({"micro_usd": 125_000}));
    run.say(&app, "one").await.is(StatusCode::OK);
    let body = device.read(&app, &run).await.json();
    assert_eq!(body["spent"]["micro_usd"], 28_000);
    run.say(&app, "two").await.is(StatusCode::FORBIDDEN);
    let rich = device
        .run(&app, json!({"budget": {"micro_usd": 9_000_000}}))
        .await;
    assert_eq!(rich.budget, json!({"micro_usd": 972_000}));

    // Without a price nobody could say what it costs.
    let mut other = message("hi");
    other["model"] = json!("m2");
    let message = rich
        .post(&app, MESSAGES, &other)
        .await
        .provider_error(StatusCode::FORBIDDEN);
    assert!(message.contains("m2") && message.contains("model_proxy"));
    assert_eq!(stub.calls().len(), 1);
}

#[tokio::test]
async fn dollar_cap_refuses_what_costs_extra() {
    let (app, stub) = proxied(PRICED).await;
    let run = Device::new(&app).run(&app, json!({})).await;
    for (path, name, value) in [
        (MESSAGES, "speed", json!("fast")),
        (MESSAGES, "inference_geo", json!("us")),
        (
            MESSAGES,
            "tools",
            json!([{"type": "web_search_20260318", "name": "web_search"}]),
        ),
        (CHAT, "service_tier", json!("priority")),
        (CHAT, "service_tier", json!("fast")),
    ] {
        let mut body = message("hi");
        body[name] = value;
        let message = run
            .post(&app, path, &body)
            .await
            .provider_error(StatusCode::FORBIDDEN);
        assert!(message.contains("dollars"), "{message}");
    }
    assert!(stub.calls().is_empty());
    // Under a token cap alone they are fine. The first run keeps the cap it started with.
    publish(&app, 2, ON);
    let run = Device::new(&app).run(&app, json!({})).await;
    let mut body = message("hi");
    body["speed"] = json!("fast");
    run.post(&app, MESSAGES, &body).await.is(StatusCode::OK);
}

/// Numbers that don't fit the database can't break the org's sums.
#[tokio::test]
async fn huge_numbers_are_harmless() {
    let (app, stub) = proxied(PRICED).await;
    publish(&app, 2, ON);
    let device = Device::new(&app);
    let run = device
        .run(&app, json!({"budget": {"tokens": u64::MAX}}))
        .await;
    stub.usage(u64::MAX / 16, u64::MAX / 16);
    let mut body = message("hi");
    body["max_tokens"] = json!(1u64 << 61);
    for _ in 0..3 {
        run.post(&app, MESSAGES, &body).await.is(StatusCode::OK);
    }
    device.read(&app, &run).await.is(StatusCode::OK);
    device.run(&app, json!({})).await;
}

// ---- who may call -----------------------------------------------------------

#[tokio::test]
async fn run_token_expires() {
    let (app, stub) = proxied(ON).await;
    let device = Device::new(&app);
    let body = device.ask(&app, json!({})).await.is(StatusCode::OK).json();
    assert_eq!(body["expires_at"], START + 2 * HOUR);
    let run = device.run(&app, json!({})).await;
    advance(&app, 2 * HOUR - 1);
    run.say(&app, "hi").await.is(StatusCode::OK);
    advance(&app, 1);
    run.say(&app, "hi")
        .await
        .provider_error(StatusCode::UNAUTHORIZED);
    assert_eq!(stub.calls().len(), 1);
}

#[tokio::test]
async fn run_token_of_revoked_device_is_401() {
    let (app, stub) = proxied(ON).await;
    // Revoked, suspended, expired, and a run that SCIM ended.
    for change in [
        "UPDATE devices SET revoked_at = 1 WHERE id = $1",
        "UPDATE devices SET suspended_at = 1 WHERE id = $1",
        "UPDATE devices SET expires_at = 1 WHERE id = $1",
        "UPDATE llm_runs SET expires_at = 1 WHERE device_id = $1",
    ] {
        let device = Device::new(&app);
        let run = device.run(&app, json!({})).await;
        app.store.exec(change, &vals![&device.id]).unwrap();
        run.say(&app, "hi")
            .await
            .provider_error(StatusCode::UNAUTHORIZED);
    }
    // Another device of the same person was suspended.
    let (device, other) = (Device::new(&app), Device::new(&app));
    let run = device.run(&app, json!({})).await;
    for sql in [
        "UPDATE devices SET user_id = (SELECT user_id FROM devices WHERE id = $1) WHERE id = $2",
        "UPDATE devices SET suspended_at = 1 WHERE id <> $1 AND id = $2",
    ] {
        app.store.exec(sql, &vals![&device.id, &other.id]).unwrap();
    }
    run.say(&app, "hi")
        .await
        .provider_error(StatusCode::UNAUTHORIZED);
    device
        .ask(&app, json!({}))
        .await
        .refused(StatusCode::FORBIDDEN, "device_inactive");
    assert!(stub.calls().is_empty());
    let device = Device::new(&app);
    app.store
        .exec(
            "UPDATE devices SET suspended_at = 1 WHERE id = $1",
            &vals![&device.id],
        )
        .unwrap();
    device
        .ask(&app, json!({}))
        .await
        .refused(StatusCode::FORBIDDEN, "device_inactive");
}

#[tokio::test]
async fn device_token_is_not_a_run_token() {
    let (app, stub) = proxied(ON).await;
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    let admin = admin_cookie(&app);
    let token = device.bearer.strip_prefix("Bearer ").unwrap();
    for auth in [
        vec![("authorization", device.bearer.as_str())],
        vec![("x-api-key", token)],
        vec![("cookie", admin.as_str())],
        vec![("authorization", run.token.as_str())],
        vec![("x-api-key", run.id.as_str())],
        vec![("x-api-key", KEY)],
        vec![],
    ] {
        let body = json_body(&message("hi"));
        send(&app, Method::POST, MESSAGES, &auth, body)
            .await
            .provider_error(StatusCode::UNAUTHORIZED);
    }
    assert!(stub.calls().is_empty());
    // Nor the other way round.
    let bearer = format!("Bearer {}", run.token);
    let path = format!("/api/v1/llm/runs/{}", run.id);
    let auth = [("authorization", bearer.as_str())];
    send(&app, Method::GET, &path, &auth, Body::empty())
        .await
        .is(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn another_device_cannot_read_a_run() {
    let (app, _stub) = proxied(ON).await;
    let (ann, bob) = (Device::new(&app), Device::new(&app));
    let run = ann.run(&app, json!({})).await;
    ann.read(&app, &run).await.is(StatusCode::OK);
    bob.read(&app, &run)
        .await
        .refused(StatusCode::NOT_FOUND, "no_such_run");
}

#[tokio::test]
async fn host_uses_the_proxy_only_for_a_job_it_holds() {
    let (app, stub) = proxied(ON).await;
    let (laptop, host) = (Device::new(&app), Device::host(&app));
    let refused = async |change: Value| {
        host.ask(&app, change)
            .await
            .refused(StatusCode::FORBIDDEN, "not_your_job");
    };
    refused(json!({})).await;
    app.store
        .exec(
            "INSERT INTO hosts (device_id, repos, labels, added_by, created_at) \
             SELECT id, $1, '[]', user_id, 0 FROM devices WHERE id = $2",
            &vals![format!("[\"{REPO}\"]"), &host.id],
        )
        .unwrap();
    app.store
        .exec(
            "INSERT INTO host_jobs (repo, sha, checks, labels, os, asked_by, state, created_at, \
             queue_until, host_id, nonce, claimed_at, lease_until) \
             VALUES ($1, $2, '[\"evals\"]', '[]', '[]', $3, 'running', 0, 0, $4, 'n', 0, $5)",
            &vals![REPO, SHA, &laptop.id, &host.id, app.clock.now() + 60],
        )
        .unwrap();
    // Another repo, commit or check than the job's.
    refused(json!({"repo": "github.com/acme/site"})).await;
    refused(json!({"commit": "2".repeat(40)})).await;
    refused(json!({"check": "test"})).await;

    let run = host.run(&app, json!({})).await;
    run.say(&app, "hi").await.is(StatusCode::OK);
    assert_eq!(host.spent(&app, &run).await, [100, 1, 0]);
    let proof = in_thread(&app, vec![run.id.clone()]).await;
    assert_eq!(proof[0].device_id, host.id);

    // A host sees the runs of its own jobs only, and another host has no part in this job.
    let other = Device::host(&app);
    let laptops = laptop.run(&app, json!({})).await;
    for (device, run) in [(&other, &run), (&host, &laptops), (&laptop, &run)] {
        device
            .read(&app, run)
            .await
            .refused(StatusCode::NOT_FOUND, "no_such_run");
    }
    other
        .ask(&app, json!({}))
        .await
        .refused(StatusCode::FORBIDDEN, "not_your_job");

    // Each of these ends the job for this host, and with it the run.
    for (end, undo) in [
        (
            "UPDATE host_jobs SET state = 'cancelled'",
            "UPDATE host_jobs SET state = 'running'",
        ),
        (
            "UPDATE host_jobs SET lease_until = 1",
            "UPDATE host_jobs SET lease_until = 9000000000",
        ),
        (
            "UPDATE hosts SET repos = '[]'",
            "UPDATE hosts SET repos = '[\"github.com/acme/app\"]'",
        ),
    ] {
        app.store.exec(end, &[]).unwrap();
        run.say(&app, "hi").await.is(StatusCode::UNAUTHORIZED);
        app.store.exec(undo, &[]).unwrap();
        run.say(&app, "hi").await.is(StatusCode::OK);
    }
    assert_eq!(stub.calls().len(), 4);
}

// ---- streams ----------------------------------------------------------------

#[tokio::test]
async fn stream_is_not_buffered() {
    let (app, _stub) = proxied(ON).await;
    let slow = Slow::start();
    save_provider(&app, "anthropic", &slow.url, KEY)
        .await
        .is(StatusCode::NO_CONTENT);
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    let mut body = open_stream(&app, &run).await;
    // The provider hasn't sent more than this.
    slow.begin();
    let first = soon(body.next()).await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("message_start"));
    slow.event(json!({"type": "message_delta", "usage": {"output_tokens": 7}}));
    slow.event(json!({"type": "message_stop"}));
    let mut rest = String::new();
    while !rest.contains("message_stop") {
        rest += &String::from_utf8_lossy(&soon(body.next()).await.unwrap().unwrap());
    }
    // Known before the answer has ended.
    assert_eq!(device.spent(&app, &run).await, [87, 1, 0]);
}

#[tokio::test]
async fn stream_ends_when_the_device_is_revoked() {
    let (app, _stub) = proxied(&format!("{ON}  cache_hours: 1\n")).await;
    let slow = Slow::start();
    save_provider(&app, "anthropic", &slow.url, KEY)
        .await
        .is(StatusCode::NO_CONTENT);
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    let mut body = open_stream(&app, &run).await;
    slow.begin();
    soon(body.next()).await.unwrap().unwrap();
    revoke(&app, &device);
    let pieces = slow.pieces.clone();
    std::thread::spawn(move || {
        while pieces
            .send("event: ping\ndata: {\"type\": \"ping\"}\n\n".into())
            .is_ok()
        {
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let ended = async { while let Some(Ok(_)) = body.next().await {} };
    soon(ended).await;
    assert!(dump(&app)["llm_cache"] == "[]");
}

#[tokio::test]
async fn openai_chat_usage_is_asked_for_and_hidden() {
    let (app, stub) = proxied(ON).await;
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    let chat =
        json!({"model": "m1", "stream": true, "messages": [{"role": "user", "content": "case 3"}]});
    let answer = run.post(&app, CHAT, &chat).await.is(StatusCode::OK);
    assert!(answer.text.contains("[DONE]"));
    assert!(!answer.text.contains("prompt_tokens"), "{}", answer.text);
    assert_eq!(
        stub.calls()[0].body["stream_options"]["include_usage"],
        true
    );
    assert_eq!(device.spent(&app, &run).await, [100, 1, 0]);
}

#[tokio::test]
async fn body_over_32_mib_is_413() {
    let (app, stub) = proxied(ON).await;
    let run = Device::new(&app).run(&app, json!({})).await;
    let bearer = format!("Bearer {}", run.token);
    let auth = [("authorization", bearer.as_str())];
    let mut body = message("hi").to_string().into_bytes();
    // Over the 1 MiB of all other routes.
    body.resize(2 << 20, b' ');
    let two = Body::from(body.clone());
    send(&app, Method::POST, MESSAGES, &auth, two)
        .await
        .is(StatusCode::OK);
    body.resize((32 << 20) + 1, b' ');
    let length = body.len().to_string();
    let named = [auth[0], ("content-length", length.as_str())];
    for auth in [&auth[..], &named] {
        send(&app, Method::POST, MESSAGES, auth, Body::from(body.clone()))
            .await
            .provider_error(StatusCode::PAYLOAD_TOO_LARGE);
    }
    assert_eq!(stub.calls().len(), 1);
}

#[tokio::test]
async fn requests_that_cannot_be_metered_are_refused() {
    let (app, stub) = proxied(ON).await;
    let run = Device::new(&app).run(&app, json!({})).await;
    let responses = "/llm/openai/v1/responses";
    for body in [
        json!([1]),
        json!({"model": "m1", "background": true, "input": "hi"}),
    ] {
        run.post(&app, responses, &body)
            .await
            .provider_error(StatusCode::BAD_REQUEST);
    }
    assert!(stub.calls().is_empty());
}

// ---- the cache --------------------------------------------------------------

/// A stub that never gives the same answer twice.
fn counting(stub: &StubLlm) {
    let count = Mutex::new(0);
    stub.answer(move |_| {
        let mut count = count.lock().unwrap();
        *count += 1;
        format!("answer {count}")
    });
}

fn cached(hours: u32) -> String {
    format!("{ON}  cache_hours: {hours}\n")
}

#[tokio::test]
async fn cache_is_off_by_default() {
    let (app, stub) = proxied(ON).await;
    counting(&stub);
    let device = Device::new(&app);
    for n in 1..=2 {
        let run = device.run(&app, json!({})).await;
        let answer = run.say(&app, "PROMPT-TEXT").await.is(StatusCode::OK);
        assert_eq!(text_of(&answer), format!("answer {n}"));
        assert!(!answer.headers.contains_key("x-preci-cached"));
    }
    // Neither the prompt nor the answer is anywhere.
    for (table, rows) in dump(&app) {
        assert!(!rows.contains("PROMPT-TEXT"), "{table}");
        assert!(!rows.contains("answer 1"), "{table}");
    }
    assert_eq!(dump(&app)["llm_cache"], "[]");
}

#[tokio::test]
async fn cached_answer_costs_nothing_and_is_marked() {
    let (app, stub) = proxied(&cached(1)).await;
    counting(&stub);
    let device = Device::new(&app);
    let first = device.run(&app, json!({})).await;
    first.say(&app, "hi").await.is(StatusCode::OK);
    // Its own budget would be too small for a real call.
    let second = device.run(&app, json!({"budget": {"tokens": 1}})).await;
    let answer = second.say(&app, "hi").await.is(StatusCode::OK);
    assert_eq!(text_of(&answer), "answer 1");
    assert_eq!(answer.headers["x-preci-cached"], "1");
    assert_eq!(answer.headers["content-type"], "application/json");
    assert_eq!(device.spent(&app, &second).await, [0, 0, 1]);
    assert_eq!(stub.calls().len(), 1);
    // The laptop's meter counts the usage in the answer, so the receipt has it too.
    let proof = in_thread(&app, vec![second.id.clone()]).await;
    assert_eq!((proof[0].tokens, proof[0].calls), (100, 1));

    // Streams as well, and the client sees the same bytes.
    let run = device.run(&app, json!({})).await;
    let fresh = run.post(&app, MESSAGES, &streamed("s")).await;
    let run = device.run(&app, json!({})).await;
    let again = run.post(&app, MESSAGES, &streamed("s")).await;
    assert_eq!(again.headers["x-preci-cached"], "1");
    assert_eq!(fresh.text, again.text);
}

#[tokio::test]
async fn trials_never_share_a_cached_answer() {
    let (app, stub) = proxied(&cached(1)).await;
    counting(&stub);
    let device = Device::new(&app);
    for trial in 1..=3 {
        let run = device.run(&app, json!({"trial": trial})).await;
        let answer = run.say(&app, "hi").await;
        assert_eq!(text_of(&answer), format!("answer {trial}"));
    }
}

#[tokio::test]
async fn repos_and_other_requests_never_share_a_cached_answer() {
    let (app, stub) = proxied(&cached(1)).await;
    counting(&stub);
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    assert_eq!(text_of(&run.say(&app, "hi").await), "answer 1");
    let other = json!({"repo": "github.com/acme/site"});
    let run = device.run(&app, other).await;
    assert_eq!(text_of(&run.say(&app, "hi").await), "answer 2");
    // The same name on another forge is another repo.
    let other = json!({"repo": "gitlab.com/acme/app"});
    let run = device.run(&app, other).await;
    assert_eq!(text_of(&run.say(&app, "hi").await), "answer 3");
    // A header can change the answer too.
    let run = device.run(&app, json!({})).await;
    let auth = [
        ("x-api-key", run.token.as_str()),
        ("anthropic-beta", "other"),
    ];
    let body = json_body(&message("hi"));
    let answer = send(&app, Method::POST, MESSAGES, &auth, body).await;
    assert_eq!(text_of(&answer), "answer 4");
}

#[tokio::test]
async fn same_request_twice_in_a_trial_is_two_answers() {
    let (app, stub) = proxied(&cached(1)).await;
    counting(&stub);
    let device = Device::new(&app);
    // A failed call in between doesn't make the third look like the second.
    let run = device.run(&app, json!({})).await;
    assert_eq!(text_of(&run.say(&app, "hi").await), "answer 1");
    stub.fail_next(500);
    run.say(&app, "hi")
        .await
        .is(StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(&run.say(&app, "hi").await), "answer 2");
    assert_eq!(text_of(&run.say(&app, "hi").await), "answer 3");
    let again = device.run(&app, json!({})).await;
    assert_eq!(text_of(&again.say(&app, "hi").await), "answer 1");
    assert_ne!(text_of(&again.say(&app, "hi").await), "answer 1");
}

#[tokio::test]
async fn failed_and_cut_off_answers_are_not_cached() {
    let (app, stub) = proxied(&cached(1)).await;
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    stub.fail_next(500);
    run.say(&app, "hi")
        .await
        .is(StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(dump(&app)["llm_cache"], "[]");

    let slow = Slow::start();
    save_provider(&app, "anthropic", &slow.url, KEY)
        .await
        .is(StatusCode::NO_CONTENT);
    let mut body = open_stream(&app, &run).await;
    slow.begin();
    drop(slow);
    let ended = async { while let Some(Ok(_)) = body.next().await {} };
    soon(ended).await;
    assert_eq!(dump(&app)["llm_cache"], "[]");
}

#[tokio::test]
async fn cache_entries_expire() {
    let (app, stub) = proxied(&cached(2)).await;
    counting(&stub);
    let device = Device::new(&app);
    let ask = async || {
        app.store
            .exec("UPDATE tokens SET expires_at = 9000000000", &[])
            .unwrap();
        let run = device.run(&app, json!({})).await;
        text_of(&run.say(&app, "hi").await)
    };
    assert_eq!(ask().await, "answer 1");
    advance(&app, 2 * HOUR - 1);
    assert_eq!(ask().await, "answer 1");
    advance(&app, 1);
    assert_eq!(ask().await, "answer 2");
    // A shorter time in the policy counts for older answers too.
    publish(&app, 2, &cached(1));
    advance(&app, HOUR);
    assert_eq!(ask().await, "answer 3");
    // Turning it off removes what was kept.
    publish(&app, 3, ON);
    device.run(&app, json!({})).await;
    assert_eq!(dump(&app)["llm_cache"], "[]");
}

// ---- receipts ---------------------------------------------------------------

/// `receipts` blocks, as the evaluation job that calls it does.
async fn in_thread(app: &App, runs: Vec<String>) -> Vec<RunReceipts> {
    let app = app.clone();
    tokio::task::spawn_blocking(move || receipts(&app, &runs).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn receipt_exists_for_every_answered_call() {
    let (app, stub) = proxied(PRICED).await;
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    let idle = device.run(&app, json!({"check": "other"})).await;
    for text in ["one", "two", "three"] {
        run.say(&app, text).await.is(StatusCode::OK);
    }
    stub.fail_next(500);
    run.say(&app, "failed").await;
    // Free, so there is nothing to prove.
    let tokens = "/llm/anthropic/v1/messages/count_tokens";
    run.post(&app, tokens, &message("hi"))
        .await
        .is(StatusCode::OK);

    let asked = vec![run.id.clone(), "run_unknown".into(), idle.id.clone()];
    let expected = |run: &Run, check: &str, calls: u64| RunReceipts {
        run: run.id.clone(),
        device_id: device.id.clone(),
        repo: REPO.into(),
        commit: SHA.into(),
        check: check.into(),
        trial: 1,
        tokens: calls * 100,
        micro_usd: Some(calls * 28_000),
        calls,
    };
    assert_eq!(
        in_thread(&app, asked).await,
        [expected(&run, "evals", 3), expected(&idle, "other", 0)]
    );
}

// ---- Postgres ---------------------------------------------------------------

/// The blocking Postgres client can't be used on an async thread, which the helpers here do.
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

/// Every statement on Postgres, when `PRECI_TEST_POSTGRES_URL` is set (CI's Linux job sets it), and
/// the race for a budget between two servers, which SQLite can't show because it takes turns.
#[test]
fn proxy_works_on_postgres() {
    let Some(base) = std::env::var("PRECI_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        eprintln!("PRECI_TEST_POSTGRES_URL is not set: SQLite only");
        return;
    };
    let admin = open_postgres(&DatabaseUrl::new(&base)).expect("connect to the test Postgres");
    let schema = format!("preci_llm_{}", std::process::id());
    admin.exec(&format!("CREATE SCHEMA {schema}"), &[]).unwrap();
    let joiner = if base.contains('?') { '&' } else { '?' };
    let url = format!("{base}{joiner}options=-c%20search_path%3D{schema}");
    let server = || {
        let store = OffAsync(open_postgres(&DatabaseUrl::new(&url)).unwrap());
        let urls = Urls::new("http://127.0.0.1:8787").unwrap();
        App::new(Arc::new(store), Arc::new(ManualClock::new(START)), urls).unwrap()
    };
    let servers = [server(), server()];
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap()
            .block_on(postgres_story(&servers));
    }));
    drop(servers);
    admin
        .exec(&format!("DROP SCHEMA {schema} CASCADE"), &[])
        .unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn postgres_story(servers: &[App; 2]) {
    // The Postgres client logs each statement at DEBUG. `Param` keeps the values out of it.
    log();
    let app = &servers[0];
    let stub = StubLlm::start();
    set_up(app, &stub, &cached(1)).await;
    let device = Device::new(app);
    let run = device.run(app, json!({})).await;
    run.say(app, "hi").await.is(StatusCode::OK);
    run.say(app, "hi").await.is(StatusCode::OK);
    assert_eq!(device.spent(app, &run).await, [200, 2, 0]);
    let run = device.run(app, json!({})).await;
    run.say(app, "hi").await.is(StatusCode::OK);
    assert_eq!(device.spent(app, &run).await, [0, 0, 1]);
    assert_eq!(in_thread(app, vec![run.id.clone()]).await[0].tokens, 100);
    let host = Device::host(app);
    host.ask(app, json!({}))
        .await
        .refused(StatusCode::FORBIDDEN, "not_your_job");

    // 200 tokens are spent, so three more calls fit.
    publish(app, 2, "  tokens_per_day: 530\n");
    let before = stub.calls().len();
    let mut runs = Vec::new();
    for _ in 0..16 {
        runs.push(device.run(app, json!({})).await);
    }
    let calls = runs.into_iter().enumerate().map(|(n, run)| {
        let app = servers[n % 2].clone();
        tokio::spawn(async move { run.say(&app, &format!("race {n}")).await.status })
    });
    let mut passed = 0;
    for call in calls.collect::<Vec<_>>() {
        passed += usize::from(call.await.unwrap() == StatusCode::OK);
    }
    assert!((2..=3).contains(&passed), "{passed}");
    assert_key_not_logged();
    assert_eq!(stub.calls().len() - before, passed);
}

/// Two servers on one SQLite file don't happen, but a restart does.
#[tokio::test]
async fn restart_keeps_what_was_spent() {
    let folder = tempfile::tempdir().unwrap();
    let open = || {
        let store = open_sqlite(&folder.path().join("preci.db")).unwrap();
        let urls = Urls::new("http://127.0.0.1:8787").unwrap();
        App::new(store, Arc::new(ManualClock::new(START)), urls).unwrap()
    };
    let stub = StubLlm::start();
    let app = open();
    set_up(&app, &stub, "  tokens_per_day: 200\n").await;
    let device = Device::new(&app);
    let run = device.run(&app, json!({})).await;
    run.say(&app, "one").await.is(StatusCode::OK);
    drop(app);
    let app = open();
    run.say(&app, "two").await.is(StatusCode::FORBIDDEN);
    assert_eq!(device.spent(&app, &run).await, [100, 1, 0]);
}
