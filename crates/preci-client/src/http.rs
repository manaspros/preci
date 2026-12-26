//! Calls to the org server: 3 s to connect, 10 s in total.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use preci_attest::SESSION_TYPE;
use preci_attest::dsse::{self, Envelope};
use preci_attest::keys::{KeyError, SecretKey};
use preci_attest::statement::{RunPredicate, sign_run};
use preci_core::repo_name::RepoName;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;
use ureq::http::{Method, Request};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use url::{Host, Url};

use crate::state::{Saved, read_json, state_dir};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
/// Far more than any policy bundle needs.
const MAX_ANSWER: u64 = 16 * 1024 * 1024;
/// A clock that is off by more than this is worth a remark.
const CLOCK_LIMIT: i64 = 5 * 60;

/// The server's error body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiMessage {
    pub error: String,
    pub message: String,
    pub next: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClientError {
    #[error("this computer is not logged in to the org server. Run `preci login`.")]
    NotLoggedIn,
    #[error("the org server could not be reached. Check your network, then run `preci doctor`.")]
    Unreachable,
    #[error("{}", shown("refused", .0))]
    Refused(ApiMessage),
    /// The server had a problem of its own, so the same request can work later.
    #[error("{}", shown("had a problem", .0))]
    Broken(ApiMessage),
    #[error("{0}")]
    BadUrl(String),
    /// Something on this computer, such as the key file, can't be used.
    #[error("{0}")]
    Local(String),
}

fn shown(what: &str, m: &ApiMessage) -> String {
    let message = m.message.trim_end_matches('.');
    match m.next.as_str() {
        "" => format!("the org server {what}: {message}. Run `preci doctor`."),
        next => format!("the org server {what}: {message}. Next: {next}"),
    }
}

/// Text from a server, without characters that could move the cursor or reorder a line.
pub(crate) fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'))
        .take(500)
        .collect()
}

/// `url` as preci keeps it: `https`, or `http` on this computer only, without a slash at the end.
pub fn server_url(url: &str) -> Result<String, ClientError> {
    let bad = |why: &str| {
        Err(ClientError::BadUrl(format!(
            "`{}` can't be used as the org server: {why}. Use an address like https://preci.example.com, then run `preci login <address>`.",
            plain(url)
        )))
    };
    let Ok(parsed) = Url::parse(url.trim()) else {
        return bad("it is not a web address");
    };
    let loopback = match parsed.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(name)) => name == "localhost",
        None => return bad("it has no host name"),
    };
    match parsed.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => return bad("without https, others on the network could read your login"),
        _ => return bad("it does not start with https://"),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return bad("it has a user name or password in it");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return bad("it has a `?` or `#` part");
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// Whether two addresses mean the same server. The case of the host, the scheme's own port and a
/// slash at the end make no difference.
pub fn same_server(a: &str, b: &str) -> bool {
    match (Url::parse(a.trim()), Url::parse(b.trim())) {
        (Ok(a), Ok(b)) => a.as_str().trim_end_matches('/') == b.as_str().trim_end_matches('/'),
        _ => false,
    }
}

/// The name of a server's files: its address without the scheme, as a safe file name.
pub(crate) fn file_stem(server: &str) -> String {
    let address = server.split_once("://").map_or(server, |(_, rest)| rest);
    address
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' => c,
            _ => '_',
        })
        .collect()
}

pub(crate) fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

/// "This computer's clock is off by about 2 hours." when `skew` seconds are worth a remark.
pub(crate) fn clock_note(skew: i64) -> Option<String> {
    let off = skew.unsigned_abs();
    if off <= CLOCK_LIMIT.unsigned_abs() {
        return None;
    }
    let (count, unit) = match off {
        0..5_400 => ((off + 30) / 60, "minute"),
        5_400..129_600 => ((off + 1_800) / 3_600, "hour"),
        _ => ((off + 43_200) / 86_400, "day"),
    };
    let s = if count == 1 { "" } else { "s" };
    Some(format!(
        "This computer's clock is off by about {count} {unit}{s}. A policy can look expired because of that. Set the clock, then run `preci doctor`."
    ))
}

pub(crate) struct Answer {
    pub body: Vec<u8>,
    pub etag: Option<String>,
}

impl Answer {
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, ClientError> {
        serde_json::from_slice(&self.body).map_err(|_| {
            ClientError::Refused(ApiMessage {
                error: "bad_answer".into(),
                message:
                    "its answer was not what this preci expects; one of the two may need an update"
                        .into(),
                next: "preci doctor".into(),
            })
        })
    }
}

/// One server, without a login.
pub(crate) struct Http {
    pub base: String,
    agent: ureq::Agent,
    /// Seconds the server's clock is ahead of this one, from its last answer.
    skew: Mutex<Option<i64>>,
}

impl Http {
    pub fn new(url: &str) -> Result<Http, ClientError> {
        let base = server_url(url)?;
        // Deprecated only for its lack of post-quantum key exchange. The other provider needs a C
        // build on every OS (DECISIONS.md: "TLS uses rustls with ring").
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(Arc::new(provider))
            .build();
        let mut config = ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(TOTAL_TIMEOUT))
            .http_status_as_error(false)
            // A redirect could carry a token to another host.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .user_agent(concat!("preci/", env!("CARGO_PKG_VERSION")));
        // `server_url` allows http on this computer only, and no proxy leads there.
        if base.starts_with("http://") {
            config = config.proxy(None);
        }
        Ok(Http {
            base,
            agent: config.build().new_agent(),
            skew: Mutex::default(),
        })
    }

    pub fn skew(&self) -> Option<i64> {
        *self.skew.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn post(&self, path: &str, body: &Value) -> Result<Answer, ClientError> {
        self.send(Method::POST, path, Some(body), None)
            .map_err(|(_, e)| e)
    }

    /// The error comes with the HTTP status, 0 when there was no answer.
    pub fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        token: Option<&str>,
    ) -> Result<Answer, (u16, ClientError)> {
        let unreachable = (0, ClientError::Unreachable);
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base))
            .header("accept", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let sent = match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(body.to_string())
                .map(|r| self.agent.run(r)),
            None => request.body(()).map(|r| self.agent.run(r)),
        };
        let Ok(Ok(mut response)) = sent else {
            return Err(unreachable);
        };
        let header = |name: &str| {
            let value = response.headers().get(name)?;
            Some(value.to_str().ok()?.to_string())
        };
        if let Some(date) = header("date").and_then(|d| OffsetDateTime::parse(&d, &Rfc2822).ok()) {
            *self.skew.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(date.unix_timestamp() - now());
        }
        let etag = header("etag");
        let status = response.status().as_u16();
        // What a proxy answers when the server behind it is down.
        if matches!(status, 502..=504) {
            return Err((status, ClientError::Unreachable));
        }
        let Ok(body) = response
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER)
            .read_to_vec()
        else {
            return Err(unreachable);
        };
        if (200..300).contains(&status) {
            return Ok(Answer { body, etag });
        }
        let said: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let field = |name: &str| said[name].as_str().map(plain).unwrap_or_default();
        let mut message = ApiMessage {
            error: field("error"),
            message: field("message"),
            next: field("next"),
        };
        if message.message.is_empty() {
            message.message = format!("it answered with status {status}");
        }
        let error = match status {
            500.. => ClientError::Broken(message),
            _ => ClientError::Refused(message),
        };
        Err((status, error))
    }
}

/// What is saved about this computer's login, next to its key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DeviceFile {
    pub server: String,
    pub device_id: String,
    pub expires_at: i64,
}

pub(crate) fn key_file(state: &Path, server: &str) -> PathBuf {
    let name = format!("{}.key", file_stem(server));
    state.join("devices").join(name)
}

pub(crate) fn device_file(state: &Path, server: &str) -> PathBuf {
    let name = format!("{}.json", file_stem(server));
    state.join("devices").join(name)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nonce {
    pub nonce: String,
    pub bundle_version: u64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submitted {
    pub accepted: bool,
    pub reason: Option<String>,
    pub url: Option<String>,
}

#[derive(Deserialize)]
struct Token {
    token: String,
    expires_at: i64,
}

/// The org server, as this enrolled computer.
///
/// Its token is kept in memory only. A new one costs two requests and a signature.
pub struct Client {
    http: Http,
    key: SecretKey,
    device_id: String,
    token: Mutex<Option<Token>>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Client({} as {})", self.http.base, self.device_id)
    }
}

impl Client {
    /// Does no network call: a computer that isn't logged in never contacts the server.
    pub fn for_server(url: &str) -> Result<Client, ClientError> {
        let state = state_dir().ok_or(ClientError::NotLoggedIn)?;
        Self::for_server_in(&state, url)
    }

    /// [`Client::for_server`] with the login in `state` instead of the user's own folder.
    pub fn for_server_in(state: &Path, url: &str) -> Result<Client, ClientError> {
        let http = Http::new(url)?;
        let key = match SecretKey::load(&key_file(state, &http.base)) {
            Ok(key) => key,
            Err(KeyError::Io {
                kind: std::io::ErrorKind::NotFound,
                ..
            }) => {
                return Err(ClientError::NotLoggedIn);
            }
            Err(e) => {
                return Err(ClientError::Local(format!(
                    "{e}. Run `preci login` to make a new key."
                )));
            }
        };
        let file = device_file(state, &http.base);
        let device = match read_json::<DeviceFile>(&file) {
            Saved::Found(device) => device,
            Saved::Missing => return Err(ClientError::NotLoggedIn),
            Saved::Damaged => {
                return Err(ClientError::Local(format!(
                    "the login saved in {} can't be read. Run `preci login` to make a new one.",
                    file.display()
                )));
            }
        };
        // Two addresses can share a file name; the key belongs to one of them.
        if device.server != http.base {
            return Err(ClientError::NotLoggedIn);
        }
        Ok(Client {
            http,
            key,
            device_id: device.device_id,
            token: Mutex::default(),
        })
    }

    /// The address of the server, as preci keeps it.
    pub fn server(&self) -> &str {
        &self.http.base
    }

    pub fn nonce(&self, repo: &RepoName, commit: &str) -> Result<Nonce, ClientError> {
        let body = json!({"repo": repo.to_string(), "commit": commit});
        self.call(Method::POST, "/api/v1/nonces", Some(&body))?
            .json()
    }

    /// Sign what a run of `commit` in `repo` found, as this device. `server` is the one that the
    /// result is for: this device's key says nothing to any other.
    pub fn sign_run(
        &self,
        server: &str,
        repo: &RepoName,
        commit: &str,
        found: &RunPredicate,
    ) -> Result<Envelope, ClientError> {
        if server_url(server)? != self.http.base {
            return Err(ClientError::NotLoggedIn);
        }
        let predicate = RunPredicate {
            device_id: self.device_id.clone(),
            ..found.clone()
        };
        Ok(sign_run(&repo.to_string(), commit, &predicate, &self.key))
    }

    pub fn submit(&self, env: &Envelope, digest: &str) -> Result<Submitted, ClientError> {
        let body = json!({"envelope": env, "digest": digest});
        self.call(Method::POST, "/api/v1/attestations", Some(&body))?
            .json()
    }

    /// The newest bundle, not checked yet, and the version the server says it has. `None` when
    /// the server has no bundle.
    pub(crate) fn latest_bundle(&self) -> Result<Option<(Envelope, Option<u64>)>, ClientError> {
        match self.call(Method::GET, "/api/v1/bundles/latest", None) {
            Ok(answer) => {
                let version = answer
                    .etag
                    .as_deref()
                    .and_then(|tag| tag.trim_start_matches("W/").trim_matches('"').parse().ok());
                Ok(Some((answer.json()?, version)))
            }
            Err(ClientError::Refused(m)) if m.error == NO_BUNDLE => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Prove the login works.
    pub(crate) fn check(&self) -> Result<(), ClientError> {
        self.token(true).map(|_| ())
    }

    pub(crate) fn skew(&self) -> Option<i64> {
        self.http.skew()
    }

    /// One call as this device. A token the server no longer takes is replaced once.
    pub(crate) fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Answer, ClientError> {
        let token = self.token(false)?;
        match self.http.send(method.clone(), path, body, Some(&token)) {
            Err((401, _)) => {
                let token = self.token(true)?;
                self.http
                    .send(method, path, body, Some(&token))
                    .map_err(|(_, e)| e)
            }
            // The error code is the server's own; the status says the same everywhere.
            Err((404, ClientError::Refused(m))) if path == "/api/v1/bundles/latest" => {
                Err(ClientError::Refused(ApiMessage {
                    error: NO_BUNDLE.into(),
                    ..m
                }))
            }
            other => other.map_err(|(_, e)| e),
        }
    }

    fn token(&self, renew: bool) -> Result<String, ClientError> {
        let mut kept = self.token.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(t) = &*kept
            && !renew
            && now() < t.expires_at
        {
            return Ok(t.token.clone());
        }
        *kept = None;

        #[derive(Deserialize)]
        struct Challenge {
            challenge: String,
        }
        let asked = json!({"device_id": self.device_id});
        let Challenge { challenge } = self
            .http
            .post("/api/v1/session/challenge", &asked)?
            .json()?;
        let proof = json!({"device_id": self.device_id, "challenge": challenge});
        let envelope = dsse::sign(SESSION_TYPE, proof.to_string().as_bytes(), &self.key);
        let new: Token = self
            .http
            .post("/api/v1/session", &json!({"envelope": envelope}))?
            .json()?;
        let token = new.token.clone();
        *kept = Some(new);
        Ok(token)
    }
}

const NO_BUNDLE: &str = "no_bundle";
