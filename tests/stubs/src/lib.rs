//! Test doubles for what preci talks to: the GitHub API ([`StubGithub`]), an OIDC provider
//! ([`StubOidc`]), a model provider ([`StubLlm`]), `gh` (the `stub-gh` binary) and an eval tool
//! (the `stub-eval` binary).
//!
//! They listen on `127.0.0.1:0`, each on its own thread and runtime, so they work from plain
//! and from async tests. An unknown path answers 501 and is recorded.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, OnceLock};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Response, Uri};
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use rsa::traits::PublicKeyParts;

pub mod bitbucket;
mod github;
pub mod gitlab;
mod llm;
mod oidc;

pub use github::{StubCheckRun, StubDelivery, StubGithub, StubRequest, StubRun};
pub use llm::{HoldGuard, StubCall, StubLlm};
pub use oidc::{StubOidc, TokenFault};

/// The `stub-gh` binary, built with cargo first (a no-op when current). Copy it to `gh` in a
/// directory on `PATH` and set `PRECI_STUB_GITHUB` to [`StubGithub::url`].
pub fn gh_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_bin("stub-gh")).clone()
}

/// The `stub-eval` binary, built like [`gh_path`]'s. It asks `ANTHROPIC_BASE_URL` one question
/// per case and writes the results for `preci` to read.
pub fn eval_tool_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_bin("stub-eval")).clone()
}

/// The `stub-git` binary, built like [`gh_path`]'s: git that hangs on demand.
pub fn git_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_bin("stub-git")).clone()
}

fn build_bin(name: &str) -> PathBuf {
    let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.args(["build", "-p", "preci-stubs", "--bin", name])
        .arg("--message-format=json-render-diagnostics")
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    if !cfg!(debug_assertions) {
        cmd.arg("--release");
    }
    // As from a shell: see `preci_testkit::as_from_a_shell`.
    for (var, _) in std::env::vars_os() {
        let var_text = var.to_string_lossy();
        if var_text.starts_with("CARGO_PKG_") || var_text.starts_with("CARGO_MANIFEST_") {
            cmd.env_remove(var);
        }
    }
    let out = cmd.output().expect("run cargo build");
    assert!(
        out.status.success(),
        "building {name} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == name)
        .find_map(|m| m["executable"].as_str().map(PathBuf::from))
        .unwrap_or_else(|| panic!("cargo reported no {name} executable"))
}

pub(crate) struct TestKey {
    pub private_pem: String,
    /// Public modulus and exponent, big-endian.
    pub n: Vec<u8>,
    pub e: Vec<u8>,
}

/// One RSA key per test process, generated on first use and never written to disk.
pub(crate) fn test_key() -> &'static TestKey {
    static KEY: OnceLock<TestKey> = OnceLock::new();
    KEY.get_or_init(|| {
        let key = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).expect("RSA key");
        let public = key.to_public_key();
        TestKey {
            private_pem: key.to_pkcs1_pem(LineEnding::LF).expect("PEM").to_string(),
            n: public.n().to_bytes_be(),
            e: public.e().to_bytes_be(),
        }
    })
}

/// Random hex from the OS.
pub(crate) fn random_hex(bytes: usize) -> String {
    use rsa::rand_core::RngCore;
    let mut buf = vec![0; bytes];
    rsa::rand_core::OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

pub(crate) struct Request {
    pub method: Method,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn query(&self, name: &str) -> Option<&str> {
        lookup(&self.query, name)
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_default()
    }

    pub fn form(&self) -> Vec<(String, String)> {
        pairs(&String::from_utf8_lossy(&self.body))
    }
}

pub(crate) fn lookup<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

pub(crate) struct Reply {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(status: u16, body: serde_json::Value) -> Self {
        Reply {
            status,
            headers: vec![("content-type", "application/json".into())],
            body: body.to_string().into_bytes(),
        }
    }

    pub fn redirect(location: String) -> Self {
        Reply {
            status: 302,
            headers: vec![("location", location)],
            body: Vec::new(),
        }
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

/// Percent-decode; `plus` also turns `+` into a space, as in query strings and forms.
pub(crate) fn decode(s: &str, plus: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let escaped = (b[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(if plus && b[i] == b'+' { b' ' } else { b[i] });
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn pairs(s: &str) -> Vec<(String, String)> {
    s.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (decode(k, true), decode(v, true))
        })
        .collect()
}

/// A running HTTP server; dropping it stops the thread's runtime.
pub(crate) struct Server {
    pub addr: SocketAddr,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Server {
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn start(handler: impl Fn(Request) -> Reply + Send + Sync + 'static) -> Self {
        Self::start_at("127.0.0.1:0", handler)
    }

    pub fn start_at(
        address: &str,
        handler: impl Fn(Request) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let listener = std::net::TcpListener::bind(address).expect("bind stub server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local address");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("stub runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
                let app = axum::Router::new().fallback(
                    move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                        let handler = handler.clone();
                        async move {
                            let request = Request {
                                method,
                                path: uri.path().to_string(),
                                query: pairs(uri.query().unwrap_or_default()),
                                headers,
                                body,
                            };
                            // Handlers block (git, `hold`), so keep the accept loop free.
                            let reply = tokio::task::spawn_blocking(move || handler(request))
                                .await
                                .unwrap_or_else(|e| {
                                    Reply::json(500, serde_json::json!({"message": e.to_string()}))
                                });
                            let mut response = Response::builder().status(reply.status);
                            for (name, value) in reply.headers {
                                response = response.header(name, value);
                            }
                            response.body(Body::from(reply.body)).expect("response")
                        }
                    },
                );
                tokio::select! {
                    served = axum::serve(listener, app) => served.expect("stub server"),
                    _ = stopped => {}
                }
            });
        });
        Server { addr, _stop: stop }
    }
}
