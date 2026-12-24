//! A small stand-in for the org server, for the tests of `preci-client` and `preci-cli`.
//!
//! It checks what a real server would check about a session (the signature over the challenge) and
//! about PKCE. Everything else is set by the test.
#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use preci_attest::SESSION_TYPE;
use preci_attest::bundle::{BUNDLE_SCHEMA, BundlePayload, sign_bundle};
use preci_attest::dsse::{self, Envelope};
use preci_attest::keys::{PublicKey, SecretKey};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;

pub const DEVICE_ID: &str = "dev_1";
pub const NONCE: &str = "nonce-1";

#[derive(Default)]
pub struct Data {
    /// Every request, as `GET /api/v1/bundles/latest`.
    pub requests: Vec<String>,
    /// The enrolled device's public key.
    pub device_key: Option<String>,
    pub bundle: Option<Envelope>,
    /// What the server says its newest version is, when that isn't the bundle's own.
    pub etag: Option<u64>,
    /// Seconds the server's clock is ahead of this computer's.
    pub clock_ahead: i64,
    /// Tokens that work.
    pub tokens: Vec<String>,
    pub sessions: usize,
    /// How long a token says it lasts.
    pub token_seconds: i64,
    pub challenge: usize,
    /// PKCE challenge of the browser login that was agreed to.
    pub code_challenge: Option<String>,
    pub enroll_token: Option<String>,
    /// Answers of the device-code endpoint before it says yes.
    pub polls: VecDeque<String>,
    /// Refuse calls to this path with this status and error code.
    pub refuse: Option<(String, u16, String)>,
    /// Bodies of the submitted results.
    pub submitted: Vec<Value>,
    /// Turn submitted results down for this reason.
    pub not_accepted: Option<String>,
    /// The bodies of the fingerprint reports that were taken.
    pub reports: Vec<Value>,
    /// The fingerprints the server calls flaky.
    pub flaky: Vec<String>,
    /// The model runs that were asked for.
    pub llm_runs: Vec<Value>,
    /// How long the server takes to answer about fingerprints.
    pub slow: std::time::Duration,
}

pub struct Fake {
    pub url: String,
    pub data: Arc<Mutex<Data>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Fake {
    pub fn start() -> Fake {
        let data = Arc::new(Mutex::new(Data {
            token_seconds: 3600,
            ..Data::default()
        }));
        let app = Router::new().fallback(answer).with_state(data.clone());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                tokio::select! {
                    done = axum::serve(listener, app) => done.unwrap(),
                    _ = stopped => {}
                }
            });
        });
        Fake {
            url,
            data,
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut Data) -> T) -> T {
        f(&mut self.data.lock().unwrap())
    }

    pub fn publish(&self, envelope: Envelope) {
        self.with(|d| d.bundle = Some(envelope));
    }

    pub fn requests(&self) -> Vec<String> {
        self.with(|d| d.requests.clone())
    }

    /// Stop answering: the port refuses connections from here on.
    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(since.as_secs()).unwrap()
}

/// A bundle that is valid for 30 days.
pub fn bundle(version: u64, files: &[(&str, &str)], key: &SecretKey) -> Envelope {
    bundle_until(version, files, key, now() + 30 * 86_400)
}

pub fn bundle_until(
    version: u64,
    files: &[(&str, &str)],
    key: &SecretKey,
    expires_at: i64,
) -> Envelope {
    sign_bundle(&payload(version, files, expires_at), key)
}

/// A bundle that says which server it is for.
pub fn bundle_for(server: &str, version: u64, files: &[(&str, &str)], key: &SecretKey) -> Envelope {
    let mut payload = payload(version, files, now() + 30 * 86_400);
    payload.server = Some(server.into());
    sign_bundle(&payload, key)
}

fn payload(version: u64, files: &[(&str, &str)], expires_at: i64) -> BundlePayload {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, text)| (path.to_string(), text.to_string()))
        .collect();
    BundlePayload {
        schema: BUNDLE_SCHEMA,
        org: "acme".into(),
        server: None,
        version,
        issued_at: now() - 60,
        expires_at,
        source_commit: "c".repeat(40),
        files,
    }
}

fn refusal(status: u16, error: &str) -> Response {
    let body = json!({
        "error": error,
        "message": format!("the server said {error}"),
        "next": "preci login",
    });
    (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
}

fn ok(body: Value) -> Response {
    axum::Json(body).into_response()
}

async fn answer(
    State(data): State<Arc<Mutex<Data>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut d = data.lock().unwrap();
    let path = uri.path().to_string();
    d.requests.push(format!("{method} {path}"));
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut response = reply(&mut d, &method, &path, &headers, &body);
    let date = OffsetDateTime::from_unix_timestamp(now() + d.clock_ahead).unwrap();
    let date = date.format(&Rfc2822).unwrap().replace("+0000", "GMT");
    response.headers_mut().insert("date", date.parse().unwrap());
    response
}

fn reply(d: &mut Data, method: &Method, path: &str, headers: &HeaderMap, body: &Value) -> Response {
    if let Some((refused, status, error)) = &d.refuse
        && refused == path
    {
        return refusal(*status, error);
    }
    let text = |field: &str| body[field].as_str().unwrap_or_default().to_string();
    let enrolled = json!({"device_id": DEVICE_ID, "expires_at": now() + 30 * 86_400});
    match (method.as_str(), path) {
        ("POST", "/api/v1/login/token") => {
            use sha2::Digest;
            let hash = sha2::Sha256::digest(text("code_verifier").as_bytes());
            let challenge = d.code_challenge.as_deref().map(from_base64);
            if text("code") != "the-code" || challenge.as_deref() != Some(&hash[..]) {
                return refusal(400, "invalid_grant");
            }
            ok(enrolled)
        }
        ("POST", "/api/v1/login/device") => {
            d.device_key = Some(text("public_key"));
            ok(json!({
                "device_code": "secret-device-code",
                "user_code": "WDJB-MJHT",
                "verification_uri": "https://preci.acme.test/login/device",
                "interval": 0,
                "expires_in": 900,
            }))
        }
        ("POST", "/api/v1/login/device/token") => match d.polls.pop_front() {
            Some(error) => refusal(400, &error),
            None if text("device_code") == "secret-device-code" => ok(enrolled),
            None => refusal(400, "invalid_grant"),
        },
        ("POST", "/api/v1/login/enroll") => {
            if d.enroll_token.take() != Some(text("token")) {
                return refusal(401, "bad_token");
            }
            d.device_key = Some(text("public_key"));
            ok(enrolled)
        }
        ("POST", "/api/v1/session/challenge") => {
            d.challenge += 1;
            ok(json!({"challenge": format!("challenge-{}", d.challenge)}))
        }
        ("POST", "/api/v1/session") => {
            let key = PublicKey::parse(d.device_key.as_deref().unwrap_or_default());
            let envelope = serde_json::from_value::<Envelope>(body["envelope"].clone());
            let proof = match (key, envelope) {
                (Ok(key), Ok(envelope)) => dsse::verify(&envelope, SESSION_TYPE, &[key]).ok(),
                _ => None,
            };
            let expected = json!({
                "device_id": DEVICE_ID,
                "challenge": format!("challenge-{}", d.challenge),
            });
            let proof = proof.and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            if proof != Some(expected) {
                return refusal(401, "bad_proof");
            }
            d.sessions += 1;
            let token = format!("secret-token-{}", d.sessions);
            d.tokens = vec![token.clone()];
            ok(json!({"token": token, "expires_at": now() + d.token_seconds}))
        }
        (_, device_path) => {
            let sent = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
            if !sent.is_some_and(|t| d.tokens.iter().any(|known| known == t)) {
                return refusal(401, "bad_token");
            }
            match (method.as_str(), device_path) {
                ("GET", "/api/v1/bundles/latest") => match &d.bundle {
                    Some(envelope) => {
                        let mut response = ok(serde_json::to_value(envelope).unwrap());
                        let version = d.etag.unwrap_or_else(|| version_of(envelope));
                        response
                            .headers_mut()
                            .insert("etag", format!("\"{version}\"").parse().unwrap());
                        response
                    }
                    None => refusal(404, "no_bundle"),
                },
                ("POST", "/api/v1/nonces") => ok(json!({
                    "nonce": NONCE,
                    "bundle_version": d.bundle.as_ref().map_or(7, version_of),
                    "expires_at": now() + 3600,
                })),
                ("POST", "/api/v1/attestations") => {
                    d.submitted.push(body.clone());
                    ok(
                        json!({"accepted": d.not_accepted.is_none(), "reason": d.not_accepted, "url": null}),
                    )
                }
                ("POST", "/api/v1/llm/runs") => {
                    d.llm_runs.push(body.clone());
                    ok(json!({
                        "id": "run_1",
                        "token": "secret-run-token",
                        "budget": {"tokens": 10_000},
                        "expires_at": 1_800_007_200,
                    }))
                }
                ("POST", "/api/v1/fingerprints") => {
                    std::thread::sleep(d.slow);
                    d.reports.push(body.clone());
                    StatusCode::NO_CONTENT.into_response()
                }
                ("GET", "/api/v1/fingerprints") => {
                    std::thread::sleep(d.slow);
                    ok(json!({"fingerprints": d.flaky}))
                }
                _ => refusal(404, "not_found"),
            }
        }
    }
}

/// Either alphabet, with or without padding. Written out because `preci-cli`, whose tests share
/// this file, has no base64 crate.
fn from_base64(text: &str) -> Vec<u8> {
    let (mut bytes, mut bits, mut held) = (Vec::new(), 0u32, 0);
    for c in text.bytes().filter(|c| *c != b'=') {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => panic!("not base64: {text}"),
        };
        bits = bits << 6 | u32::from(value);
        held += 6;
        if held >= 8 {
            held -= 8;
            bytes.push((bits >> held) as u8);
            bits &= (1 << held) - 1;
        }
    }
    bytes
}

fn version_of(envelope: &Envelope) -> u64 {
    let bytes = from_base64(&envelope.payload);
    serde_json::from_slice::<Value>(&bytes).unwrap()["version"]
        .as_u64()
        .unwrap()
}
