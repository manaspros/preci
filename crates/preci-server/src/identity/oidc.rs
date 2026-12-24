//! Web sign-in through the org's OpenID Connect provider: the authorization-code flow with PKCE.
//!
//! One random secret in a short-lived cookie ties a sign-in to the browser that started it. The
//! `state`, the `nonce` and the PKCE verifier are hashes of that secret, so nothing is stored on the
//! server, and an address meant for one browser doesn't work in another.

use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{AppendHeaders, IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openidconnect::core::{
    CoreAuthenticationFlow, CoreClient, CoreClientAuthMethod, CoreProviderMetadata,
};
use openidconnect::{
    AuthType, AuthorizationCode, ClaimsVerificationError, ClientId, ClientSecret, CsrfToken,
    EndpointMaybeSet, EndpointNotSet, EndpointSet, IssuerUrl, Nonce, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, RequestTokenError, Scope,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use ureq::tls::{RootCerts, TlsConfig};
use url::{Host, Url};

use super::read_json;
use crate::App;
use crate::auth::{
    SetupCaller, SetupStep, WebCaller, cookie, hash_secret, new_secret, session_cookie,
};
use crate::http::{ApiError, blocking};
use crate::store::Store;
use crate::{scim, settings, vals};

/// The key of [`Provider`] in the settings table.
const SETTING: &str = "oidc";
const SESSION_SECONDS: i64 = 12 * 3600;
/// How long someone may take at the provider.
const SIGN_IN_SECONDS: i64 = 600;
/// How long the provider's addresses and keys are used before they are read again.
const PROVIDER_SECONDS: i64 = 600;
/// Sign-ins that may use the provider at once. Each holds a thread of the pool that every other
/// request needs too, for as long as the provider takes to answer.
const AT_ONCE: usize = 8;
/// How long a sign-in waits for its turn. Waiting takes no thread.
const TURN: Duration = Duration::from_secs(3);

#[derive(Clone, Serialize, Deserialize)]
pub struct Provider {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// Whoever signs in with this verified address is an admin.
    pub admin_email: String,
    /// So is this person, whom the holder of the setup link confirmed, for a provider that doesn't
    /// say whether an address is verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_subject: Option<String>,
}

impl Provider {
    fn is_admins_address(&self, email: &str) -> bool {
        email.eq_ignore_ascii_case(&self.admin_email)
    }
}

/// `POST /api/v1/setup/oidc`: saves the provider, after its discovery document was read. The setup
/// link may do this until an admin has signed in. Later, `preci-server admin sign-in`.
pub async fn set_up(
    State(app): State<App>,
    _: SetupCaller,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let provider: Provider = read_json(&app, &body)?;
    with_provider(&app, move |app| {
        save(app, provider, By::SetupLink)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Who changes the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    SetupLink,
    /// Someone on the server's own machine.
    Operator,
}

/// Checks the provider and saves it. Changing it ends every sign-in that the old one gave.
pub fn save(app: &App, mut provider: Provider, by: By) -> Result<()> {
    // Only `confirm_admin` sets this, for someone who has signed in.
    provider.admin_subject = None;
    for field in [
        &mut provider.issuer,
        &mut provider.client_id,
        &mut provider.client_secret,
        &mut provider.admin_email,
    ] {
        *field = field.trim().to_string();
    }
    let refused = |code, message: &str| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            code,
            message,
            "Correct the sign-in provider's details and save them again.",
        )
    };
    if !Url::parse(&provider.issuer).is_ok_and(|url| safe_address(&url, true)) {
        return Err(refused(
            "issuer_not_https",
            "The issuer must be an https:// address. Plain http:// works only on this computer.",
        )
        .into());
    }
    if provider.client_id.is_empty()
        || provider.client_secret.is_empty()
        || !provider.admin_email.contains('@')
    {
        return Err(refused(
            "invalid_request",
            "The client ID, the client secret and the admin's email address are needed.",
        )
        .into());
    }
    may_change(app.store.as_ref(), by)?;
    metadata(app, &provider.issuer, true).map_err(|error| {
        tracing::warn!("the sign-in provider can't be used: {error:#}");
        refused(
            "provider_failed",
            "The sign-in provider's discovery document couldn't be read at this issuer. The server's log says why.",
        )
    })?;
    app.store.tx(&mut |tx| {
        hold(tx)?;
        may_change(tx, by)?;
        if let Some(old) = settings::get(tx, SETTING)? {
            let same = serde_json::from_str::<Provider>(&old).ok().filter(|old| {
                old.issuer == provider.issuer && old.is_admins_address(&provider.admin_email)
            });
            match same {
                Some(old) => provider.admin_subject = old.admin_subject,
                None => end_access(tx)?,
            }
        }
        settings::set(tx, SETTING, &serde_json::to_string(&provider)?)
    })
}

/// Makes other changes of the provider, and sign-ins that are being saved, wait for this
/// transaction. Without it, on Postgres, someone could still get in through the old provider.
fn hold(tx: &dyn Store) -> Result<()> {
    tx.exec(
        "UPDATE settings SET value = value WHERE key = $1",
        &vals![SETTING],
    )?;
    Ok(())
}

fn may_change(store: &dyn Store, by: By) -> Result<()> {
    match by {
        By::Operator => Ok(()),
        By::SetupLink => link_is_enough(store, "On the server, run: preci-server admin sign-in"),
    }
}

/// Once an admin has signed in, the provider works, and the setup link in the log must not be enough
/// to replace it, nor the GitHub App or the signing keys.
fn link_is_enough(store: &dyn Store, next: &str) -> Result<()> {
    if admin_signed_in(store)? {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "admin_needed",
            "An admin has signed in, so the setup link alone can't change this any more.",
            next,
        )
        .into());
    }
    Ok(())
}

/// Whether this step of setup may be done: with the setup link alone only until an admin has signed
/// in, and then by them.
pub(crate) fn may_go_on(store: &dyn Store, step: SetupStep) -> Result<()> {
    if step.admin.is_some() {
        return Ok(());
    }
    link_is_enough(
        store,
        "Sign in as an admin in this browser and try again. If nobody can sign in, run on the server: preci-server --reset-setup",
    )
}

/// Whether someone is an admin. That takes a sign-in through the saved provider, because replacing
/// the provider ends it.
pub(crate) fn admin_signed_in(store: &dyn Store) -> Result<bool> {
    let admins = store.query("SELECT id FROM users WHERE admin = 1 LIMIT 1", &[])?;
    Ok(!admins.is_empty())
}

/// Ends everything a sign-in gave, except devices that are already enrolled: an admin sees those in
/// the list and can revoke them.
pub(crate) fn end_access(tx: &dyn Store) -> Result<()> {
    for statement in [
        "DELETE FROM web_sessions",
        "DELETE FROM enroll_tokens WHERE used_at IS NULL",
        "DELETE FROM login_codes WHERE used_at IS NULL",
        "DELETE FROM device_codes WHERE status = 'approved' AND used_at IS NULL",
        "UPDATE users SET admin = 0 WHERE admin <> 0",
    ] {
        tx.exec(statement, &[])?;
    }
    Ok(())
}

// --- The first admin, when the provider doesn't vouch for the address ----------------------------

/// `GET /api/v1/setup/admin`: who signed in with the admin's address and isn't an admin, newest
/// first.
pub async fn possible_admins(
    State(app): State<App>,
    _: SetupCaller,
) -> Result<Json<Value>, ApiError> {
    blocking(&app, |app| {
        let Some((_, provider)) = saved_provider(app.store.as_ref())? else {
            return Ok(Json(json!({"people": []})));
        };
        let rows = app.store.query(
            "SELECT issuer, subject, email, name, last_login_at FROM users \
             WHERE admin = 0 AND issuer = $1 AND last_login_at IS NOT NULL \
             ORDER BY last_login_at DESC, id DESC",
            &vals![&provider.issuer],
        )?;
        let mut people = Vec::new();
        for row in &rows {
            if provider.is_admins_address(row.text("email")?) {
                people.push(json!({
                    "issuer": row.text("issuer")?,
                    "subject": row.text("subject")?,
                    "email": row.text("email")?,
                    "name": row.opt_text("name")?,
                    "last_login_at": row.int("last_login_at")?,
                }));
            }
        }
        Ok(Json(json!({"people": people})))
    })
    .await
}

#[derive(Deserialize)]
struct Person {
    issuer: String,
    subject: String,
}

/// `POST /api/v1/setup/admin`: makes one of them the first admin, now and at each later sign-in.
pub async fn confirm_admin(
    State(app): State<App>,
    _: SetupCaller,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let person: Person = read_json(&app, &body)?;
    blocking(&app, move |app| {
        let refused = |status, code, message: &str, next: &str| {
            Err(ApiError::new(status, code, message, next).into())
        };
        app.store.tx(&mut |tx| {
            hold(tx)?;
            if admin_signed_in(tx)? {
                return refused(
                    StatusCode::CONFLICT,
                    "admin_exists",
                    "This server already has an admin.",
                    "Go on with the next step of setup.",
                );
            }
            let rows = tx.query(
                "SELECT id, email FROM users \
                 WHERE issuer = $1 AND subject = $2 AND last_login_at IS NOT NULL",
                &vals![&person.issuer, &person.subject],
            )?;
            let provider = saved_provider(tx)?.filter(|(_, known)| known.issuer == person.issuer);
            let (Some(user), Some((_, mut provider))) = (rows.first(), provider) else {
                return refused(
                    StatusCode::NOT_FOUND,
                    "no_such_sign_in",
                    "This person hasn't signed in through the saved provider.",
                    "Let them sign in first, then confirm them.",
                );
            };
            if !provider.is_admins_address(user.text("email")?) {
                return refused(
                    StatusCode::CONFLICT,
                    "other_address",
                    "This person signed in with another address than the admin's.",
                    "Correct the admin's address, save the provider again and let them sign in.",
                );
            }
            tx.exec(
                "UPDATE users SET admin = 1 WHERE id = $1",
                &vals![user.int("id")?],
            )?;
            provider.admin_subject = Some(person.subject.clone());
            settings::set(tx, SETTING, &serde_json::to_string(&provider)?)
        })?;
        tracing::info!("the first admin was confirmed with the setup link");
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// --- The provider --------------------------------------------------------------------------------

/// What sign-ins share: the provider's document, and how many may use the provider at once.
pub(crate) struct SignIn {
    known: Mutex<Option<Known>>,
    turns: Arc<Semaphore>,
}

struct Known {
    issuer: String,
    read_at: i64,
    metadata: CoreProviderMetadata,
}

impl Default for SignIn {
    fn default() -> Self {
        Self {
            known: Mutex::default(),
            turns: Arc::new(Semaphore::new(AT_ONCE)),
        }
    }
}

/// [`blocking`], for work that may ask the provider.
pub(super) async fn with_provider<T: Send + 'static>(
    app: &App,
    f: impl FnOnce(&App) -> Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    let turn = tokio::time::timeout(TURN, app.sign_in.turns.clone().acquire_owned()).await;
    let Ok(Ok(turn)) = turn else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "sign_in_busy",
            "Too many people are signing in at once, or the sign-in provider is slow.",
            "Try again in a minute.",
        ));
    };
    blocking(app, move |app| {
        // Held by the work and not by the request, which the browser can drop.
        let _turn = turn;
        f(app)
    })
    .await
}

/// `https`, or `http` on this computer. Only a provider on this computer (`local`) may name
/// addresses on it: another one could make us send requests to services that trust this machine.
fn safe_address(url: &Url, local_allowed: bool) -> bool {
    let local = is_local(url);
    match url.scheme() {
        "https" => url.host().is_some() && (local_allowed || !local),
        "http" => local && local_allowed,
        _ => false,
    }
}

fn is_local(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(Host::Ipv6(ip)) => match ip.to_ipv4_mapped() {
            Some(ip) => ip.is_loopback() || ip.is_unspecified(),
            None => ip.is_loopback() || ip.is_unspecified(),
        },
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.');
            name == "localhost" || name.ends_with(".localhost")
        }
        None => false,
    }
}

type Client = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

/// The provider's addresses and keys: the ones we know, or newly read if those are old or `fresh` is
/// asked for.
fn metadata(app: &App, issuer: &str, fresh: bool) -> Result<CoreProviderMetadata> {
    let now = app.clock.now();
    let known = || {
        app.sign_in
            .known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    };
    if !fresh
        && let Some(known) = known().as_ref()
        && known.issuer == issuer
        && (known.read_at..known.read_at + PROVIDER_SECONDS).contains(&now)
    {
        return Ok(known.metadata.clone());
    }
    let local = is_local(&Url::parse(issuer)?);
    let metadata =
        CoreProviderMetadata::discover(&IssuerUrl::new(issuer.to_string())?, &fetcher(local))?;
    if !safe_address(metadata.authorization_endpoint().url(), local) {
        return Err(anyhow!("its sign-in page isn't an https:// address"));
    }
    *known() = Some(Known {
        issuer: issuer.to_string(),
        read_at: now,
        metadata: metadata.clone(),
    });
    Ok(metadata)
}

fn client(app: &App, provider: &Provider, fresh: bool) -> Result<Client> {
    let metadata = metadata(app, &provider.issuer, fresh)?;
    // `Basic` is the default when the provider doesn't say.
    let basic = metadata
        .token_endpoint_auth_methods_supported()
        .is_none_or(|methods| methods.contains(&CoreClientAuthMethod::ClientSecretBasic));
    let client = CoreClient::from_provider_metadata(
        metadata,
        ClientId::new(provider.client_id.clone()),
        Some(ClientSecret::new(provider.client_secret.clone())),
    )
    .set_auth_type(if basic {
        AuthType::BasicAuth
    } else {
        AuthType::RequestBody
    })
    .set_redirect_uri(RedirectUrl::new(format!(
        "{}/auth/callback",
        app.urls.public
    ))?);
    Ok(client)
}

#[derive(Debug, thiserror::Error)]
enum FetchError {
    #[error("{0} isn't an https:// address on another computer")]
    NotHttps(String),
    #[error(transparent)]
    Http(#[from] ureq::Error),
    #[error(transparent)]
    Response(#[from] openidconnect::http::Error),
}

/// The provider's HTTP client. It doesn't follow redirects: those could lead to addresses inside our
/// network, or carry the client secret somewhere else. `local`: the provider is on this computer.
fn fetcher(
    local: bool,
) -> impl Fn(openidconnect::HttpRequest) -> Result<openidconnect::HttpResponse, FetchError> {
    move |request| fetch(request, local)
}

fn fetch(
    request: openidconnect::HttpRequest,
    local: bool,
) -> Result<openidconnect::HttpResponse, FetchError> {
    let address = request.uri().to_string();
    if !Url::parse(&address).is_ok_and(|url| safe_address(&url, local)) {
        return Err(FetchError::NotHttps(address));
    }
    // `App::new` installed the cryptography that TLS uses.
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(Duration::from_secs(10)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into();
    let response = agent.run(request)?;
    let (parts, mut body) = response.into_parts();
    let body = body.with_config().limit(1024 * 1024).read_to_vec()?;
    let mut response = openidconnect::http::Response::builder().status(parts.status);
    if let Some(kind) = parts.headers.get(header::CONTENT_TYPE) {
        response = response.header(header::CONTENT_TYPE, kind);
    }
    Ok(response.body(body)?)
}

/// The saved provider, as it is stored and parsed.
fn saved_provider(store: &dyn Store) -> Result<Option<(String, Provider)>> {
    let Some(saved) = settings::get(store, SETTING)? else {
        return Ok(None);
    };
    let provider = serde_json::from_str(&saved)
        .map_err(|_| anyhow!("the saved sign-in provider can't be read"))?;
    Ok(Some((saved, provider)))
}

/// The issuer of the provider that people sign in with now.
pub(crate) fn issuer(store: &dyn Store) -> Result<Option<String>> {
    Ok(saved_provider(store)?.map(|(_, provider)| provider.issuer))
}

fn provider(store: &dyn Store) -> Result<(String, Provider)> {
    let Some(saved) = saved_provider(store)? else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "sign_in_not_set_up",
            "Nobody has set up sign-in on this server yet.",
            "Open the setup link in the server's log.",
        )
        .into());
    };
    // The error could quote the setting, which has the client secret in it.
    Ok(saved)
}

/// An error and what caused it. The oauth2 crate's own text is often only "Request failed".
fn with_causes(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        text.push_str(&format!(": {error}"));
        cause = error.source();
    }
    text
}

/// What the person sees when the provider or its answer is at fault. The log has the reason.
fn sign_in_failed(app: &App, why: impl std::fmt::Display) -> ApiError {
    tracing::warn!("a sign-in failed: {why}");
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "sign_in_failed",
        "Signing in didn't work: the provider refused, or its answer wasn't valid.",
        format!("Open {}/auth/login to try again.", app.urls.public),
    )
}

// --- One sign-in ---------------------------------------------------------------------------------

/// The values that tie the provider's answer to this browser. All come from the cookie's secret.
struct Ties {
    state: String,
    nonce: Nonce,
    verifier: String,
}

impl Ties {
    fn of(secret: &str) -> Self {
        let derive = |purpose: &str| hash_secret(&format!("preci sign-in {purpose}: {secret}"));
        Self {
            state: derive("state"),
            nonce: Nonce::new(derive("nonce")),
            // 64 hex digits, within RFC 7636's 43 to 128 characters.
            verifier: derive("verifier"),
        }
    }
}

/// With `__Host-`, a browser takes the cookie only from this exact host, so a sibling site can't
/// plant one.
fn sign_in_cookie(app: &App) -> &'static str {
    if app.urls.is_https() {
        "__Host-preci_sign_in"
    } else {
        "preci_sign_in"
    }
}

/// A `Set-Cookie` line. `Lax`, because the provider and the CLI send people here from outside.
fn set_cookie(app: &App, name: &str, value: &str, seconds: i64) -> String {
    let secure = if app.urls.is_https() { "; Secure" } else { "" };
    format!("{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={seconds}{secure}")
}

/// Sends the browser to the provider. Afterwards it comes back to `return_to`, a path on this
/// server.
pub fn begin(app: &App, return_to: &str) -> Result<Response> {
    let (_, provider) = provider(app.store.as_ref())?;
    let client =
        client(app, &provider, false).map_err(|error| sign_in_failed(app, format!("{error:#}")))?;
    let secret = new_secret()?;
    let ties = Ties::of(&secret);
    let challenge =
        PkceCodeChallenge::from_code_verifier_sha256(&PkceCodeVerifier::new(ties.verifier));
    let (address, _, _) = client
        .authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            || CsrfToken::new(ties.state),
            || ties.nonce,
        )
        .add_scope(Scope::new("email".into()))
        .add_scope(Scope::new("profile".into()))
        .set_pkce_challenge(challenge)
        .url();
    let value = format!("{secret}.{}", URL_SAFE_NO_PAD.encode(return_to));
    let line = set_cookie(app, sign_in_cookie(app), &value, SIGN_IN_SECONDS);
    Ok((
        AppendHeaders([(header::SET_COOKIE, line)]),
        Redirect::to(address.as_str()),
    )
        .into_response())
}

/// `GET /auth/login`
pub async fn login(State(app): State<App>) -> Result<Response, ApiError> {
    with_provider(&app, |app| begin(app, "/")).await
}

/// `code` is missing when the provider refused; it then sends `error` instead.
#[derive(Deserialize)]
pub struct Callback {
    code: Option<String>,
    state: Option<String>,
}

/// `GET /auth/callback`: checks the provider's answer and starts a session.
pub async fn callback(
    State(app): State<App>,
    headers: HeaderMap,
    query: Result<Query<Callback>, QueryRejection>,
) -> Result<Response, ApiError> {
    let wrong_state = || {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "wrong_state",
            "This sign-in wasn't started in this browser, or it took longer than 10 minutes.",
            format!("Open {}/auth/login to start again.", app.urls.public),
        )
    };
    let Query(answer) = query.map_err(|_| wrong_state())?;
    let kept = cookie(&headers, sign_in_cookie(&app)).ok_or_else(wrong_state)?;
    let (secret, return_to) = kept.split_once('.').ok_or_else(wrong_state)?;
    let ties = Ties::of(secret);
    let state = answer.state.unwrap_or_default();
    if !bool::from(state.as_bytes().ct_eq(ties.state.as_bytes())) {
        return Err(wrong_state());
    }
    let return_to = URL_SAFE_NO_PAD
        .decode(return_to)
        .ok()
        .and_then(|path| String::from_utf8(path).ok())
        .filter(|path| path.starts_with('/'))
        .ok_or_else(wrong_state)?;
    let old_session = cookie(&headers, session_cookie(&app.urls));

    with_provider(&app, move |app| {
        let code = answer
            .code
            .ok_or_else(|| sign_in_failed(app, "the provider sent no code"))?;
        let person = identify(app, code, ties)?;
        let session = new_secret()?;
        let old_session = hash_secret(&old_session.unwrap_or_default());
        app.store.tx(&mut |tx| {
            let now = app.clock.now();
            // Someone may have replaced the provider while it answered. This also holds the row, so
            // nobody can until the session is saved.
            let current = tx.exec(
                "UPDATE settings SET value = value WHERE key = $1 AND value = $2",
                &vals![SETTING, &person.provider],
            )?;
            if current == 0 {
                return Err(sign_in_failed(app, "the provider was changed meanwhile").into());
            }
            let listed = scim::admit(tx, &person.login())?;
            let user = person.save(tx, now)?;
            if let Some(entry) = listed {
                scim::link(tx, &entry, user)?;
            }
            tx.exec(
                "DELETE FROM web_sessions WHERE expires_at <= $1 OR token_hash = $2",
                &vals![now, &old_session],
            )?;
            tx.exec(
                "INSERT INTO web_sessions (token_hash, user_id, created_at, expires_at) \
                 VALUES ($1, $2, $3, $4)",
                &vals![hash_secret(&session), user, now, now + SESSION_SECONDS],
            )?;
            Ok(())
        })?;
        Ok((
            AppendHeaders([
                (
                    header::SET_COOKIE,
                    set_cookie(app, session_cookie(&app.urls), &session, SESSION_SECONDS),
                ),
                (
                    header::SET_COOKIE,
                    set_cookie(app, sign_in_cookie(app), "", 0),
                ),
            ]),
            // The path follows our own address, so it can't lead to another site.
            Redirect::to(&format!("{}{return_to}", app.urls.public)),
        )
            .into_response())
    })
    .await
}

/// Who an ID token names.
struct SignedIn {
    /// The setting that the token was checked against.
    provider: String,
    issuer: String,
    subject: String,
    email: String,
    /// False only when the provider says so. Some never say.
    email_checked: bool,
    name: Option<String>,
    admin: bool,
}

/// Swaps the code for an ID token and checks it.
fn identify(app: &App, code: String, ties: Ties) -> Result<SignedIn> {
    let (saved, provider) = provider(app.store.as_ref())?;
    let failed = |why: String| sign_in_failed(app, why);
    let client_for =
        |fresh| client(app, &provider, fresh).map_err(|error| failed(format!("{error:#}")));
    let client = client_for(false)?;
    let local = is_local(&Url::parse(&provider.issuer)?);
    let answer = client
        .exchange_code(AuthorizationCode::new(code))
        .map_err(|error| failed(error.to_string()))?
        .set_pkce_verifier(PkceCodeVerifier::new(ties.verifier))
        .request(&fetcher(local))
        .map_err(|error| match &error {
            // Its cause can quote the answer, which has tokens in it. So can the debug form.
            RequestTokenError::Parse(cause, _) => failed(format!(
                "the provider's answer isn't a token response, at `{}`",
                cause.path()
            )),
            error => failed(with_causes(error)),
        })?;
    let token = answer
        .extra_fields()
        .id_token()
        .ok_or_else(|| failed("the provider sent no ID token".into()))?;
    // Checks the signature, issuer, audience, expiry and nonce. Expiry uses the real time and not
    // `app.clock`, because the provider's clock is real too.
    let claims = match token.claims(&client.id_token_verifier(), &ties.nonce) {
        // The provider may have changed its keys since we read them.
        Err(ClaimsVerificationError::SignatureVerification(_)) => {
            token.claims(&client_for(true)?.id_token_verifier(), &ties.nonce)
        }
        checked => checked,
    }
    .map_err(|error| failed(with_causes(&error)))?;

    let email = claims
        .email()
        .ok_or_else(|| failed("the ID token has no email address".into()))?
        .as_str();
    let subject = claims.subject().as_str();
    let verified = claims.email_verified();
    let admin = provider.admin_subject.as_deref() == Some(subject)
        || (verified == Some(true) && provider.is_admins_address(email));
    if !admin && provider.is_admins_address(email) {
        let why = match verified {
            None => "sent no `email_verified` for it",
            _ => "says the address isn't verified",
        };
        tracing::warn!(
            "someone signed in with the admin's address, but the provider {why}, so they are not an admin. Whoever has the setup link can confirm them on the setup page; for a new link run: preci-server --reset-setup"
        );
    }
    let name = claims
        .name()
        .and_then(|names| names.get(None))
        // Postgres can't store a NUL, and no name needs the others.
        .map(|name| name.chars().filter(|c| !c.is_control()).collect());
    Ok(SignedIn {
        provider: saved,
        issuer: claims.issuer().to_string(),
        subject: subject.to_string(),
        email: email.to_string(),
        email_checked: verified != Some(false),
        name,
        admin,
    })
}

impl SignedIn {
    fn login(&self) -> scim::Login<'_> {
        scim::Login {
            issuer: &self.issuer,
            subject: &self.subject,
            email: &self.email,
            email_checked: self.email_checked,
        }
    }

    /// Adds or updates the user, and returns their id.
    fn save(&self, tx: &dyn Store, now: i64) -> Result<i64> {
        let rows = tx.query(
            "INSERT INTO users (issuer, subject, email, name, admin, created_at, last_login_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $6) ON CONFLICT (issuer, subject) DO UPDATE SET \
         email = excluded.email, name = excluded.name, admin = excluded.admin, \
         last_login_at = excluded.last_login_at RETURNING id",
            &vals![
                &self.issuer,
                &self.subject,
                &self.email,
                self.name.as_deref(),
                self.admin,
                now
            ],
        )?;
        rows.first().context("the user wasn't saved")?.int("id")
    }
}

/// `POST /auth/logout`
pub async fn logout(
    State(app): State<App>,
    _: WebCaller,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let session = cookie(&headers, session_cookie(&app.urls)).unwrap_or_default();
    blocking(&app, move |app| {
        app.store.exec(
            "DELETE FROM web_sessions WHERE token_hash = $1",
            &vals![hash_secret(&session)],
        )?;
        Ok((
            AppendHeaders([(
                header::SET_COOKIE,
                set_cookie(app, session_cookie(&app.urls), "", 0),
            )]),
            Redirect::to(&format!("{}/", app.urls.public)),
        )
            .into_response())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_local_provider_may_name_local_addresses() {
        let safe = |url: &str, local| safe_address(&Url::parse(url).unwrap(), local);
        for local in [
            "http://127.0.0.1:1/token",
            "https://127.0.0.1:1/token",
            "http://127.9.9.9/",
            "http://[::1]:1/",
            "http://localhost:1/",
            "https://localhost./",
            "https://[::ffff:127.0.0.1]/",
            "https://0.0.0.0/",
        ] {
            assert!(!safe(local, false), "{local}");
        }
        assert!(safe("http://127.0.0.1:1/token", true));
        assert!(safe("https://id.acme.test/token", false));
        assert!(!safe("http://id.acme.test/token", false));
        assert!(!safe("http://id.acme.test/token", true));
    }

    #[test]
    fn a_remote_provider_cannot_make_us_call_this_computer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = format!("http://{}/token", listener.local_addr().unwrap());
        let request = openidconnect::http::Request::post(&address)
            .body(Vec::new())
            .unwrap();
        let answer = fetcher(false)(request);
        assert!(matches!(answer, Err(FetchError::NotHttps(_))));
        assert!(listener.accept().is_err(), "nothing was sent");
    }
}
