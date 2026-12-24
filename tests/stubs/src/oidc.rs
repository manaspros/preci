//! An OpenID Connect provider with the authorization-code flow, one client and one user.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Reply, Request, Server, decode, encode, lookup, random_hex, test_key};

const CLIENT_ID: &str = "preci-stub-client";

/// What is wrong with the next ID token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenFault {
    WrongNonce,
    WrongAudience,
    Expired,
    BadSignature,
    WrongIssuer,
    /// Signed with a key that the key list doesn't have yet. From then on it has it.
    NewKey,
}

struct Grant {
    redirect_uri: String,
    nonce: Option<String>,
    challenge: Option<String>,
    email: String,
    email_verified: Option<bool>,
}

struct State {
    email: String,
    name: Option<String>,
    email_verified: Option<bool>,
    key_id: String,
    discoveries: usize,
    last_id_token: Option<String>,
    fault: Option<TokenFault>,
    during_token: Option<Box<dyn FnOnce() + Send>>,
    codes: HashMap<String, Grant>,
    client_secret: String,
}

pub struct StubOidc {
    server: Server,
    state: Arc<Mutex<State>>,
    client_secret: String,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|p| p.into_inner())
}

impl StubOidc {
    pub fn start() -> Self {
        let client_secret = random_hex(16);
        let state = Arc::new(Mutex::new(State {
            email: "dev@example.test".into(),
            name: None,
            email_verified: Some(true),
            key_id: "stub".into(),
            discoveries: 0,
            last_id_token: None,
            fault: None,
            during_token: None,
            codes: HashMap::new(),
            client_secret: client_secret.clone(),
        }));
        test_key();
        let shared = state.clone();
        let server = Server::start(move |req| {
            let issuer = format!("http://{}", req.header("host").unwrap_or_default());
            route(&mut lock(&shared), &issuer, &req)
        });
        StubOidc {
            server,
            state,
            client_secret,
        }
    }

    pub fn issuer(&self) -> String {
        self.server.url()
    }

    pub fn client_id(&self) -> &str {
        CLIENT_ID
    }

    pub fn client_secret(&self) -> &str {
        &self.client_secret
    }

    /// Who the next authorization request signs in.
    pub fn sign_in_as(&self, email: &str) {
        lock(&self.state).email = email.into();
    }

    /// The `email_verified` claim from the next authorization request on (default true).
    pub fn email_verified(&self, verified: bool) {
        lock(&self.state).email_verified = Some(verified);
    }

    /// Leaves the `email_verified` claim out, as some providers do.
    pub fn no_email_verified(&self) {
        lock(&self.state).email_verified = None;
    }

    /// The `name` claim (none by default).
    pub fn name(&self, name: &str) {
        lock(&self.state).name = Some(name.into());
    }

    /// The ID token handed out last.
    pub fn last_id_token(&self) -> Option<String> {
        lock(&self.state).last_id_token.clone()
    }

    /// How often the discovery document was read.
    pub fn discoveries(&self) -> usize {
        lock(&self.state).discoveries
    }

    pub fn next_token(&self, fault: TokenFault) {
        lock(&self.state).fault = Some(fault);
    }

    /// Runs `f` while the client waits for the answer to its next token request. `f` must not use
    /// this stub.
    pub fn during_next_token(&self, f: impl FnOnce() + Send + 'static) {
        lock(&self.state).during_token = Some(Box::new(f));
    }
}

fn error(status: u16, code: &str) -> Reply {
    Reply::json(status, json!({ "error": code }))
}

fn route(state: &mut State, issuer: &str, req: &Request) -> Reply {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/.well-known/openid-configuration") => {
            state.discoveries += 1;
            Reply::json(
                200,
                json!({
                    "issuer": issuer,
                    "authorization_endpoint": format!("{issuer}/authorize"),
                    "token_endpoint": format!("{issuer}/token"),
                    "jwks_uri": format!("{issuer}/jwks"),
                    "response_types_supported": ["code"],
                    "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["RS256"],
                    "scopes_supported": ["openid", "email", "profile"],
                    "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
                    "code_challenge_methods_supported": ["S256"],
                    "claims_supported": ["sub", "email", "email_verified"],
                }),
            )
        }
        ("GET", "/jwks") => {
            let key = test_key();
            Reply::json(
                200,
                json!({"keys": [{
                    "kty": "RSA", "use": "sig", "alg": "RS256", "kid": state.key_id,
                    "n": URL_SAFE_NO_PAD.encode(&key.n),
                    "e": URL_SAFE_NO_PAD.encode(&key.e),
                }]}),
            )
        }
        ("GET", "/authorize") => authorize(state, req),
        ("POST", "/token") => token(state, issuer, req),
        _ => error(501, "stub_oidc_unknown_path"),
    }
}

fn authorize(state: &mut State, req: &Request) -> Reply {
    let openid = req
        .query("scope")
        .is_some_and(|s| s.split(' ').any(|s| s == "openid"));
    let Some(redirect_uri) = req.query("redirect_uri") else {
        return error(400, "invalid_request");
    };
    if req.query("client_id") != Some(CLIENT_ID)
        || req.query("response_type") != Some("code")
        || !openid
    {
        return error(400, "invalid_request");
    }
    // Required, as OAuth 2.1 does, so that a client which stops sending it is noticed.
    if req.query("code_challenge").is_none() || req.query("code_challenge_method") != Some("S256") {
        return error(400, "invalid_request");
    }
    let code = random_hex(16);
    state.codes.insert(
        code.clone(),
        Grant {
            redirect_uri: redirect_uri.into(),
            nonce: req.query("nonce").map(Into::into),
            challenge: req.query("code_challenge").map(Into::into),
            email: state.email.clone(),
            email_verified: state.email_verified,
        },
    );
    let sep = if redirect_uri.contains('?') { '&' } else { '?' };
    let mut location = format!("{redirect_uri}{sep}code={code}");
    if let Some(s) = req.query("state") {
        location.push_str(&format!("&state={}", encode(s)));
    }
    Reply::redirect(location)
}

fn token(state: &mut State, issuer: &str, req: &Request) -> Reply {
    if let Some(f) = state.during_token.take() {
        f();
    }
    let form = req.form();
    let field = |name| lookup(&form, name);
    // client_secret_basic form-encodes both halves (RFC 6749 §2.3.1).
    let basic = req
        .header("authorization")
        .and_then(|h| h.strip_prefix("Basic "))
        .and_then(|b| STANDARD.decode(b).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|b| {
            b.split_once(':')
                .map(|(id, secret)| (decode(id, true), decode(secret, true)))
        });
    let posted = field("client_id").zip(field("client_secret"));
    let authenticated = match (&basic, posted) {
        (Some((id, secret)), _) => id == CLIENT_ID && *secret == state.client_secret,
        (None, Some((id, secret))) => id == CLIENT_ID && secret == state.client_secret,
        (None, None) => false,
    };
    if !authenticated {
        return error(401, "invalid_client");
    }
    if field("grant_type") != Some("authorization_code") {
        return error(400, "unsupported_grant_type");
    }
    let Some(grant) = field("code").and_then(|c| state.codes.remove(c)) else {
        return error(400, "invalid_grant");
    };
    if field("redirect_uri") != Some(grant.redirect_uri.as_str()) {
        return error(400, "invalid_grant");
    }
    if let Some(challenge) = &grant.challenge {
        let verifier = field("code_verifier").unwrap_or_default();
        if URL_SAFE_NO_PAD.encode(Sha256::digest(verifier)) != *challenge {
            return error(400, "invalid_grant");
        }
    }

    let fault = state.fault.take();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let exp = if fault == Some(TokenFault::Expired) {
        now - 3600
    } else {
        now + 3600
    };
    let mut claims = json!({
        "iss": if fault == Some(TokenFault::WrongIssuer) { "https://other.test" } else { issuer },
        "sub": hex::encode(&Sha256::digest(&grant.email)[..16]),
        "aud": if fault == Some(TokenFault::WrongAudience) { "someone-else" } else { CLIENT_ID },
        "exp": exp,
        "iat": exp - 3600,
        "email": grant.email,
    });
    if let Some(verified) = grant.email_verified {
        claims["email_verified"] = verified.into();
    }
    if let Some(name) = &state.name {
        claims["name"] = name.as_str().into();
    }
    if fault == Some(TokenFault::NewKey) {
        state.key_id.push_str("-new");
    }
    if let Some(nonce) = &grant.nonce {
        claims["nonce"] = Value::String(if fault == Some(TokenFault::WrongNonce) {
            format!("{nonce}-wrong")
        } else {
            nonce.clone()
        });
    }
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some(state.key_id.clone());
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(test_key().private_pem.as_bytes())
        .expect("test key");
    let mut id_token = jsonwebtoken::encode(&header, &claims, &key).expect("sign ID token");
    if fault == Some(TokenFault::BadSignature) {
        let start = id_token.rfind('.').expect("JWT") + 1;
        let flipped = if id_token[start..].starts_with('A') {
            "B"
        } else {
            "A"
        };
        id_token.replace_range(start..start + 1, flipped);
    }
    state.last_id_token = Some(id_token.clone());
    Reply::json(
        200,
        json!({
            "access_token": random_hex(16),
            "token_type": "Bearer",
            "expires_in": 3600,
            "id_token": id_token,
        }),
    )
    .header("cache-control", "no-store")
}
