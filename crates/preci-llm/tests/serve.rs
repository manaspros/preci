//! The proxy between an eval tool and a provider. The provider is an axum server in this file.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Response, StatusCode, Uri};
use futures_util::StreamExt;
use preci_core::config::{Budget, Price};
use preci_llm::{ForwardRequest, Ledger, Meter, Provider, Upstream, send};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

const KEY: &str = "sk-provider-key-1234567890";
const WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
struct Seen {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }
}

struct Fake {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Fake {
    fn start(
        rt: &Runtime,
        answer: impl Fn(&Seen) -> Response<Body> + Clone + Send + Sync + 'static,
    ) -> Fake {
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let store = seen.clone();
        let app = Router::new()
            .fallback(move |method, uri, headers, body: Bytes| {
                let request = Seen {
                    method,
                    uri,
                    headers,
                    body,
                };
                let reply = answer(&request);
                store.lock().unwrap().push(request);
                async move { reply }
            })
            .layer(axum::extract::DefaultBodyLimit::disable());
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        rt.spawn(async move { axum::serve(listener, app).await });
        Fake { url, seen }
    }

    fn upstream(&self) -> Upstream {
        Upstream {
            anthropic: self.url.clone(),
            openai: self.url.clone(),
            bearer: None,
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn only(&self) -> Seen {
        let mut seen = self.seen();
        assert_eq!(seen.len(), 1, "{seen:?}");
        seen.remove(0)
    }
}

fn answer(status: u16, kind: &str, body: impl Into<Body>) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", kind)
        .body(body.into())
        .unwrap()
}

fn message() -> Response<Body> {
    let body = json!({"type": "message", "usage": {"input_tokens": 80, "output_tokens": 20}});
    answer(200, "application/json", body.to_string())
}

/// An event stream that the test feeds. It ends when the sender is dropped.
fn held() -> (
    mpsc::UnboundedSender<String>,
    impl Fn(&Seen) -> Response<Body> + Clone + Send + Sync + 'static,
) {
    let (send, receive) = mpsc::unbounded_channel::<String>();
    let receive = Arc::new(Mutex::new(Some(receive)));
    let reply = move |_: &Seen| {
        let receive = receive.lock().unwrap().take().expect("one call");
        let stream = futures_util::stream::unfold(receive, |mut receive| async {
            Some((receive.recv().await?, receive))
        });
        let body = Body::from_stream(stream.map(Ok::<_, std::io::Error>));
        answer(200, "text/event-stream", body)
    };
    (send, reply)
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn ledger(tokens: u64) -> Arc<Ledger> {
    let budget = Budget {
        tokens: Some(tokens),
        micro_usd: None,
    };
    Arc::new(Ledger::new(budget, BTreeMap::new()))
}

struct Setup {
    rt: Runtime,
    fake: Fake,
    ledger: Arc<Ledger>,
    meter: Meter,
}

fn setup(
    tokens: u64,
    reply: impl Fn(&Seen) -> Response<Body> + Clone + Send + Sync + 'static,
) -> Setup {
    let rt = runtime();
    let fake = Fake::start(&rt, reply);
    let ledger = ledger(tokens);
    let meter = rt
        .block_on(Meter::start(fake.upstream(), ledger.clone()))
        .unwrap();
    Setup {
        rt,
        fake,
        ledger,
        meter,
    }
}

impl Setup {
    fn anthropic(&self, path: &str) -> String {
        format!("{}{path}", self.meter.env()["ANTHROPIC_BASE_URL"])
    }

    fn openai(&self, path: &str) -> String {
        format!("{}{path}", self.meter.env()["OPENAI_BASE_URL"])
    }

    fn wait_for(&self, what: &str, done: impl Fn(&Setup) -> bool) {
        let end = Instant::now() + WAIT;
        while !done(self) {
            assert!(Instant::now() < end, "waited too long for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The eval tool: a client without a proxy that shows every status as it is.
fn client() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into()
}

fn post(url: &str, body: &Value) -> (u16, String) {
    let mut reply = client()
        .post(url)
        .header("x-api-key", KEY)
        .header("content-type", "application/json")
        .send(body.to_string())
        .unwrap();
    let text = reply.body_mut().read_to_string().unwrap();
    (reply.status().as_u16(), text)
}

fn prompt() -> Value {
    json!({"model": "m", "max_tokens": 50, "messages": [{"role": "user", "content": "hi"}]})
}

#[test]
fn call_is_forwarded_and_counted() {
    let s = setup(1000, |_| message());
    let (status, text) = post(&s.anthropic("/v1/messages?beta=true"), &prompt());
    assert_eq!(status, 200);
    assert!(text.contains("input_tokens"));
    let seen = s.fake.only();
    assert_eq!(seen.uri, "/v1/messages?beta=true");
    assert_eq!(seen.body, prompt().to_string());
    let spent = s.ledger.spent();
    assert_eq!((spent.tokens, spent.calls), (100, 1));
}

#[test]
fn openai_address_has_the_version_in_it() {
    let s = setup(100_000, |_| {
        let body =
            json!({"usage": {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7}});
        answer(200, "application/json", body.to_string())
    });
    assert_eq!(post(&s.openai("/chat/completions"), &prompt()).0, 200);
    assert_eq!(s.fake.only().uri, "/v1/chat/completions");
    assert_eq!(s.ledger.spent().tokens, 7);
}

#[test]
fn upstream_address_may_end_in_the_version() {
    // OPENAI_BASE_URL is usually set with it.
    let s = setup(1000, |_| message());
    let mut up = s.fake.upstream();
    up.openai = format!("{}/api/v1/", s.fake.url);
    let request = ForwardRequest {
        method: Method::GET,
        path: "/v1/models".into(),
        headers: HeaderMap::new(),
        body: Vec::new(),
    };
    send(&up, Provider::Openai, request).unwrap();
    assert_eq!(s.fake.only().uri, "/api/v1/models");
}

#[test]
fn spent_budget_is_403_in_the_providers_shape() {
    let s = setup(200, |_| message());
    let mut big = prompt();
    big["max_tokens"] = json!(5000);
    let (status, text) = post(&s.anthropic("/v1/messages"), &big);
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(status, 403);
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "permission_error");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("preci: this eval's budget is spent"),
        "{message}"
    );

    let (status, text) = post(&s.openai("/responses"), &json!({"model": "m"}));
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(status, 403);
    for field in ["message", "type", "param", "code"] {
        assert!(body["error"].get(field).is_some(), "{body}");
    }
    assert!(s.fake.seen().is_empty(), "a refused call must not be sent");
    assert!(s.ledger.refused().is_some());
}

#[test]
fn paid_tool_is_403_under_a_dollar_cap_only() {
    let rt = runtime();
    let fake = Fake::start(&rt, |_| message());
    let mut body = prompt();
    body["tools"] = json!([{"type": "web_search_20260318", "name": "web_search"}]);
    let price = Price {
        input: 1,
        output: 1,
        cache_write: None,
    };
    let prices = BTreeMap::from([("m".to_string(), price)]);
    let ask = |budget: Budget| {
        let ledger = Arc::new(Ledger::new(budget, prices.clone()));
        let meter = rt
            .block_on(Meter::start(fake.upstream(), ledger.clone()))
            .unwrap();
        let url = format!("{}/v1/messages", meter.env()["ANTHROPIC_BASE_URL"]);
        (post(&url, &body), ledger.spent())
    };
    let ((status, text), spent) = ask(Budget {
        tokens: None,
        micro_usd: Some(1_000_000),
    });
    assert_eq!(status, 403);
    assert!(text.contains("`web_search_20260318`"), "{text}");
    assert_eq!(spent.calls, 0);
    assert!(fake.seen().is_empty());

    let ((status, _), spent) = ask(Budget {
        tokens: Some(1000),
        micro_usd: None,
    });
    assert_eq!(status, 200);
    assert_eq!((spent.tokens, spent.micro_usd), (100, None));
}

#[test]
fn unsupported_path_is_refused_but_is_not_a_spent_budget() {
    let s = setup(1000, |_| message());
    let (status, text) = post(&s.openai("/batches"), &json!({}));
    assert_eq!(status, 403);
    assert!(text.contains("/v1/chat/completions"), "{text}");
    assert_eq!(s.ledger.refused(), None);
    assert!(s.fake.seen().is_empty());
}

#[test]
fn stream_reaches_the_client_before_it_ends() {
    let (feed, reply) = held();
    let s = setup(1000, reply);
    let first = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7,\"output_tokens\":1}}}\n\n";
    feed.send(first.into()).unwrap();
    let mut body = prompt();
    body["stream"] = json!(true);
    let reply = client()
        .post(s.anthropic("/v1/messages"))
        .send(body.to_string())
        .unwrap();
    assert_eq!(reply.headers()["content-type"], "text/event-stream");
    let mut lines = BufReader::new(reply.into_body().into_reader()).lines();
    // The provider still holds the rest, so this would time out if the proxy waited for the end.
    assert_eq!(lines.next().unwrap().unwrap(), "event: message_start");

    let rest = "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    feed.send(rest.into()).unwrap();
    // Settled by the time the client sees the last event, though the stream is still open.
    assert!(lines.any(|line| line.unwrap().contains("message_stop\"")));
    assert_eq!(s.ledger.spent().tokens, 16);
    drop(feed);
    assert!(lines.all(|line| line.is_ok()));
}

#[test]
fn chat_stream_is_measured_and_looks_as_asked() {
    let events = "data: {\"choices\":[{\"delta\":{}}],\"usage\":null}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":6,\"total_tokens\":11}}\n\ndata: [DONE]\n\n";
    let s = setup(1000, move |_| answer(200, "text/event-stream", events));
    let mut body = prompt();
    body["stream"] = json!(true);
    let (_, text) = post(&s.openai("/chat/completions"), &body);
    let sent: Value = serde_json::from_slice(&s.fake.only().body).unwrap();
    assert_eq!(sent["stream_options"]["include_usage"], true);
    assert!(!text.contains("prompt_tokens"), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    assert_eq!(s.ledger.spent().tokens, 11);

    body["stream_options"] = json!({"include_usage": true});
    let (_, text) = post(&s.openai("/chat/completions"), &body);
    assert!(text.contains("prompt_tokens"), "{text}");
}

#[test]
fn wrong_secret_in_path_is_404() {
    let s = setup(1000, |_| message());
    let right = s.anthropic("/v1/messages");
    let (start, rest) = right.split_at(right.find("/anthropic").unwrap() - 32);
    let wrong = format!("{start}{}{}", "0".repeat(32), &rest[32..]);
    let short = format!("{start}{}", &rest[1..]);
    let none = format!("{start}anthropic/v1/messages");
    let other = right.replace("/anthropic/", "/other/");
    for url in [wrong, short, none, other] {
        let (status, text) = post(&url, &prompt());
        assert_eq!((status, text.as_str()), (404, ""), "{url}");
    }
    assert!(s.fake.seen().is_empty());
    let secret = &rest[..32];
    assert!(secret.bytes().all(|b| b.is_ascii_hexdigit()), "{secret}");
    let again =
        s.rt.block_on(Meter::start(s.fake.upstream(), s.ledger.clone()))
            .unwrap();
    assert!(!again.env()["ANTHROPIC_BASE_URL"].contains(secret));
    assert!(!format!("{:?}", s.meter).contains(secret));
}

#[test]
fn listens_on_loopback_only() {
    let s = setup(1000, |_| message());
    let env = s.meter.env();
    assert_eq!(env.len(), 2, "the tool gets two addresses and no key");
    let address = env["ANTHROPIC_BASE_URL"].strip_prefix("http://").unwrap();
    let address: SocketAddr = address.split('/').next().unwrap().parse().unwrap();
    assert_eq!(address.ip().to_string(), "127.0.0.1");
    TcpStream::connect(address).unwrap();
    // Sends nothing; it only picks this computer's address on the network, if it has one.
    let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
    if socket.connect("192.0.2.1:9").is_ok() {
        let mut outside = socket.local_addr().unwrap();
        if !outside.ip().is_loopback() {
            outside.set_port(address.port());
            assert!(TcpStream::connect_timeout(&outside, Duration::from_secs(2)).is_err());
        }
    }
}

#[test]
fn headers_pass_through() {
    let s = setup(1000, |_| {
        let mut reply = message();
        let headers = reply.headers_mut();
        headers.insert("request-id", "req_1".parse().unwrap());
        headers.insert("x-should-retry", "false".parse().unwrap());
        reply
    });
    let reply = client()
        .post(s.anthropic("/v1/messages"))
        .header("x-api-key", KEY)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "a-2026-01-01,b-2026-02-02")
        .header("x-custom", "kept")
        .header("proxy-authorization", "Basic abc")
        .send(prompt().to_string())
        .unwrap();
    assert_eq!(reply.headers()["request-id"], "req_1");
    assert_eq!(reply.headers()["x-should-retry"], "false");
    let seen = s.fake.only();
    assert_eq!(seen.header("x-api-key"), Some(KEY));
    assert_eq!(seen.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        seen.header("anthropic-beta"),
        Some("a-2026-01-01,b-2026-02-02")
    );
    assert_eq!(seen.header("x-custom"), Some("kept"));
    assert_eq!(seen.header("proxy-authorization"), None);
    assert_eq!(
        seen.header("host"),
        Some(s.fake.url.strip_prefix("http://").unwrap())
    );
}

#[test]
fn bearer_replaces_client_credentials() {
    let rt = runtime();
    let fake = Fake::start(&rt, |_| message());
    let up = Upstream {
        bearer: Some("org-token".into()),
        ..fake.upstream()
    };
    let meter = rt.block_on(Meter::start(up, ledger(100_000))).unwrap();
    let env = meter.env();
    assert!(!format!("{env:?}").contains("org-token"));
    for (name, path) in [
        ("ANTHROPIC_BASE_URL", "/v1/messages"),
        ("OPENAI_BASE_URL", "/chat/completions"),
    ] {
        client()
            .post(format!("{}{path}", env[name]))
            .header("x-api-key", KEY)
            .header("authorization", format!("Bearer {KEY}"))
            .header("cookie", KEY)
            .header("openai-organization", "org-mine")
            .send(prompt().to_string())
            .unwrap();
    }
    let seen = fake.seen();
    assert!(!format!("{seen:?}").contains(KEY));
    for call in &seen {
        assert_eq!(call.header("authorization"), Some("Bearer org-token"));
        assert_eq!(call.header("x-api-key"), None);
    }
    assert_eq!(seen[1].header("openai-organization"), None);
}

#[test]
fn redirect_is_not_followed() {
    let s = setup(1000, |seen| {
        assert_eq!(seen.uri, "/v1/messages");
        Response::builder()
            .status(307)
            .header("location", "/elsewhere")
            .body(Body::empty())
            .unwrap()
    });
    let mut reply = client()
        .post(s.anthropic("/v1/messages"))
        .send(prompt().to_string())
        .unwrap();
    // Passing it on would send the tool, and its key, past the budget.
    assert_eq!(reply.status(), StatusCode::BAD_GATEWAY);
    assert!(reply.headers().get("location").is_none());
    let text = reply.body_mut().read_to_string().unwrap();
    assert!(text.contains("redirect"), "{text}");
    assert_eq!(s.fake.seen().len(), 1);
    assert_eq!(s.ledger.spent().tokens, 0);
}

#[test]
fn key_never_in_errors_or_debug() {
    let mut texts = Vec::new();
    let request = || {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", KEY.parse().unwrap());
        ForwardRequest {
            method: Method::POST,
            path: "/v1/messages".into(),
            headers,
            body: prompt().to_string().into_bytes(),
        }
    };
    texts.push(format!("{:?}", request()));
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let bearers = [Some(KEY.to_string()), Some(format!("{KEY}\n")), None];
    for address in [
        format!("http://{closed}"),
        format!("http://user:{KEY}@{closed}"),
        format!("http://{closed}/?key={KEY}"),
        format!("http://example.invalid/{KEY}"),
        format!("not an address {KEY}"),
        String::new(),
    ] {
        for bearer in &bearers {
            let up = Upstream {
                anthropic: address.clone(),
                openai: address.clone(),
                bearer: bearer.clone(),
            };
            texts.push(format!("{up:?} {up:#?}"));
            // The last address never leaves this computer: the name can't exist (RFC 2606).
            let error = send(&up, Provider::Anthropic, request()).unwrap_err();
            texts.push(format!("{error} {error:?}"));
        }
    }
    for text in &texts {
        assert!(!text.contains(KEY), "{text}");
    }
}

#[test]
fn org_key_in_a_providers_error_is_removed() {
    let rt = runtime();
    let fake = Fake::start(&rt, |seen| {
        let key = seen.header("authorization").unwrap().to_string();
        let mut reply = answer(401, "application/json", format!("wrong key {key}, sorry"));
        reply.headers_mut().insert("x-echo", key.parse().unwrap());
        reply
    });
    let up = Upstream {
        bearer: Some(KEY.into()),
        ..fake.upstream()
    };
    let meter = rt.block_on(Meter::start(up, ledger(1000))).unwrap();
    let mut reply = client()
        .post(format!("{}/v1/messages", meter.env()["ANTHROPIC_BASE_URL"]))
        .send(prompt().to_string())
        .unwrap();
    assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
    assert!(!format!("{:?}", reply.headers()).contains(KEY));
    let text = reply.body_mut().read_to_string().unwrap();
    assert!(text.starts_with("wrong key ") && text.ends_with(", sorry"));
    assert!(!text.contains(KEY), "{text}");
}

#[test]
fn org_key_is_not_sent_without_https() {
    let up = Upstream {
        anthropic: "http://example.invalid".into(),
        openai: String::new(),
        bearer: Some(KEY.into()),
    };
    let request = ForwardRequest {
        method: Method::GET,
        path: "/v1/models".into(),
        headers: HeaderMap::new(),
        body: Vec::new(),
    };
    let error = send(&up, Provider::Anthropic, request).unwrap_err();
    assert!(error.to_string().contains("https"), "{error}");
    assert!(!error.may_have_cost());
}

#[test]
fn providers_error_passes_and_costs_nothing() {
    let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
    let s = setup(1000, move |_| {
        let mut reply = answer(429, "application/json", body);
        let headers = reply.headers_mut();
        headers.insert("retry-after", "7".parse().unwrap());
        reply
    });
    let reply = post(&s.anthropic("/v1/messages"), &prompt());
    assert_eq!(reply, (429, body.to_string()));
    let spent = s.ledger.spent();
    assert_eq!((spent.tokens, spent.calls), (0, 0));
}

#[test]
fn unreachable_provider_is_502_and_costs_nothing() {
    let rt = runtime();
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let up = Upstream {
        anthropic: format!("http://{closed}"),
        openai: String::new(),
        bearer: None,
    };
    let ledger = ledger(1000);
    let meter = rt.block_on(Meter::start(up, ledger.clone())).unwrap();
    let url = format!("{}/v1/messages", meter.env()["ANTHROPIC_BASE_URL"]);
    let (status, text) = post(&url, &prompt());
    assert_eq!(status, 502);
    assert!(text.contains(&closed.to_string()), "{text}");
    assert_eq!(ledger.spent().tokens, 0);
}

/// A provider that takes the request and closes the connection after `reply`.
fn abrupt(reply: &'static str) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut part = [0; 4096];
            // The prompt ends the request.
            while !request.ends_with(prompt().to_string().as_bytes()) {
                match stream.read(&mut part) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend(&part[..n]),
                }
            }
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    url
}

#[test]
fn answer_that_breaks_off_counts_the_estimate() {
    let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 500\r\n\r\n{\"usage\":";
    // The provider may have done the work in both cases.
    for reply in ["", head] {
        let rt = runtime();
        let up = Upstream {
            anthropic: abrupt(reply),
            openai: String::new(),
            bearer: None,
        };
        let ledger = ledger(1000);
        let meter = rt.block_on(Meter::start(up, ledger.clone())).unwrap();
        let url = format!("{}/v1/messages", meter.env()["ANTHROPIC_BASE_URL"]);
        let result = client().post(url).send(prompt().to_string());
        let whole = result
            .and_then(|mut reply| Ok((reply.status(), reply.body_mut().read_to_string()?)))
            .is_ok_and(|(status, _)| status.is_success());
        assert!(!whole, "a broken answer must not look complete");
        let estimate = (prompt().to_string().len() as u64).div_ceil(4) + 50;
        let spent = ledger.spent();
        assert_eq!((spent.tokens, spent.calls), (estimate, 1));
    }
}

#[test]
fn answer_without_usage_counts_the_estimate() {
    let s = setup(1000, |_| answer(200, "application/json", "{}"));
    post(&s.anthropic("/v1/messages"), &prompt());
    let estimate = (prompt().to_string().len() as u64).div_ceil(4) + 50;
    assert_eq!(s.ledger.spent().tokens, estimate);
}

#[test]
fn client_that_hangs_up_still_settles() {
    let (feed, reply) = held();
    let s = setup(1000, reply);
    let start = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":300,\"output_tokens\":1}}}\n\n";
    feed.send(start.into()).unwrap();
    let mut body = prompt();
    body["stream"] = json!(true);
    let reply = client()
        .post(s.anthropic("/v1/messages"))
        .send(body.to_string())
        .unwrap();
    let mut reader = reply.into_body().into_reader();
    reader.read_exact(&mut [0; 10]).unwrap();
    drop(reader);
    // The proxy notices on the next events, and then hangs up on the provider too.
    s.wait_for("the proxy to hang up", |_| {
        feed.send("data: {\"type\":\"ping\"}\n\n".into()).is_err()
    });
    // The input is known by then, and is more than was estimated.
    s.wait_for("the call to be settled", |s| {
        s.ledger.spent().tokens == 300 + 50
    });
    assert_eq!(s.ledger.spent().calls, 1);
}

#[test]
fn stop_ends_open_calls_and_closes_the_port() {
    let (feed, reply) = held();
    let s = setup(1000, reply);
    feed.send("data: {\"type\":\"ping\"}\n\n".into()).unwrap();
    let mut body = prompt();
    body["stream"] = json!(true);
    let url = s.anthropic("/v1/messages");
    let reply = client().post(&url).send(body.to_string()).unwrap();
    let mut reader = reply.into_body().into_reader();
    reader.read_exact(&mut [0; 10]).unwrap();

    let started = Instant::now();
    s.rt.block_on(s.meter.stop());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        reader.read_to_end(&mut Vec::new()).is_err(),
        "a cut stream must not look complete"
    );
    let estimate = (body.to_string().len() as u64).div_ceil(4) + 50;
    assert_eq!(s.ledger.spent().tokens, estimate);
    assert!(client().post(&url).send("{}").is_err());
    // The provider still holds the call. Shutting down must not wait for it.
    let started = Instant::now();
    drop(s.rt);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn large_bodies_pass_and_too_large_ones_are_413() {
    let s = setup(100_000_000, |_| message());
    let mut body = prompt();
    body["system"] = json!("x".repeat(20 << 20));
    assert_eq!(post(&s.anthropic("/v1/messages"), &body).0, 200);

    let size = preci_llm::MAX_BODY + 1;
    // Only the header: the answer must come without reading the rest.
    let url = s.anthropic("/v1/messages");
    let (address, path) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        stream,
        "POST /{path} HTTP/1.1\r\nhost: {address}\r\ncontent-length: {size}\r\n\r\n"
    )
    .unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    assert!(line.contains("413"), "{line}");
    assert_eq!(s.fake.seen().len(), 1);
}

#[test]
fn request_method_is_kept() {
    let s = setup(0, |_| answer(200, "application/json", "{\"data\":[]}"));
    let reply = client().get(s.anthropic("/v1/models")).call().unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(s.fake.only().method, Method::GET);
    assert_eq!(s.ledger.spent().calls, 0);
}

// ---- calls without an answer ----

/// How many calls got no answer in the end, and the status of the last one.
fn unanswered(s: Setup) -> (u64, Option<u16>) {
    let left = s.rt.block_on(s.meter.stop());
    (left.calls, left.status)
}

/// Fails the first `count` calls with `status`.
fn failing(count: usize, status: u16) -> impl Fn(&Seen) -> Response<Body> + Clone + Send + Sync {
    let left = Arc::new(Mutex::new(count));
    move |_| {
        let mut left = left.lock().unwrap();
        if *left == 0 {
            return message();
        }
        *left -= 1;
        answer(status, "application/json", "{}")
    }
}

fn asking(text: &str) -> Value {
    json!({"model": "m", "max_tokens": 50, "messages": [{"role": "user", "content": text}]})
}

#[test]
fn call_that_ends_in_an_error_is_unanswered() {
    let s = setup(10_000, failing(2, 401));
    for text in ["one", "two", "three"] {
        post(&s.anthropic("/v1/messages"), &asking(text));
    }
    assert_eq!(unanswered(s), (2, Some(401)));
}

#[test]
fn repeat_with_the_same_body_makes_up_for_errors() {
    let s = setup(10_000, failing(2, 529));
    for _ in 0..3 {
        post(&s.anthropic("/v1/messages"), &asking("one"));
    }
    assert_eq!(unanswered(s), (0, None));

    // Still without an answer after the last try, which counts once.
    let s = setup(10_000, failing(3, 529));
    for _ in 0..3 {
        post(&s.anthropic("/v1/messages"), &asking("one"));
    }
    assert_eq!(unanswered(s), (1, Some(529)));
}

/// Two cases that ask the same at the same time: the answer to one is not the answer to the other.
#[test]
fn answer_to_a_call_beside_it_is_no_repeat() {
    let (feed, first) = held();
    let calls = Arc::new(Mutex::new(0));
    let s = setup(10_000, move |seen| {
        let mut calls = calls.lock().unwrap();
        *calls += 1;
        match *calls {
            1 => first(seen),
            _ => answer(500, "application/json", "{}"),
        }
    });
    let mut body = asking("one");
    body["stream"] = json!(true);
    feed.send("data: {\"type\":\"ping\"}\n\n".into()).unwrap();
    let mut open = client()
        .post(s.anthropic("/v1/messages"))
        .send(body.to_string())
        .unwrap();
    // While the first one is still being answered.
    let (status, _) = post(&s.anthropic("/v1/messages"), &body);
    assert_eq!(status, 500);
    feed.send("data: {\"type\":\"message_stop\"}\n\n".into())
        .unwrap();
    drop(feed);
    let text = open.body_mut().read_to_string().unwrap();
    assert!(text.contains("message_stop"), "{text}");
    assert_eq!(unanswered(s), (1, Some(500)));
}

#[test]
fn error_inside_a_good_status_is_unanswered() {
    let stream = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n";
    let s = setup(10_000, move |_| answer(200, "text/event-stream", stream));
    let mut body = asking("one");
    body["stream"] = json!(true);
    post(&s.anthropic("/v1/messages"), &body);
    assert_eq!(unanswered(s), (1, None));

    let s = setup(10_000, |_| {
        answer(
            200,
            "application/json",
            r#"{"error":{"message":"no such model"}}"#,
        )
    });
    post(&s.openai("/chat/completions"), &asking("one"));
    assert_eq!(unanswered(s), (1, None));

    // The Responses API names the field in good answers, too.
    let s = setup(10_000, |_| {
        let body = r#"{"error":null,"usage":{"input_tokens":5,"output_tokens":5}}"#;
        answer(200, "application/json", body)
    });
    post(
        &s.openai("/responses"),
        &json!({"model": "m", "input": "hi"}),
    );
    assert_eq!(unanswered(s), (0, None));
}

#[test]
fn unreachable_provider_gives_no_answer() {
    let mut s = setup(10_000, |_| message());
    let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", nobody.local_addr().unwrap());
    drop(nobody);
    let up = Upstream {
        anthropic: url.clone(),
        openai: url,
        bearer: None,
    };
    s.meter = s.rt.block_on(Meter::start(up, s.ledger.clone())).unwrap();
    let (status, _) = post(&s.anthropic("/v1/messages"), &asking("one"));
    assert_eq!(status, 502);
    assert_eq!(unanswered(s), (1, None));
}

#[test]
fn client_that_left_early_got_no_answer() {
    let (feed, reply) = held();
    let s = setup(10_000, reply);
    let mut body = asking("one");
    body["stream"] = json!(true);
    feed.send("data: {\"type\":\"ping\"}\n\n".into()).unwrap();
    let reply = client()
        .post(s.anthropic("/v1/messages"))
        .send(body.to_string())
        .unwrap();
    drop(reply);
    assert_eq!(unanswered(s), (1, None));
}

#[test]
fn errors_of_free_calls_do_not_matter() {
    let s = setup(10_000, failing(1, 404));
    post(&s.anthropic("/v1/messages/count_tokens"), &asking("one"));
    assert_eq!(s.fake.only().uri, "/v1/messages/count_tokens");
    assert_eq!(unanswered(s), (0, None));
}
