//! Sign-in, device enrollment and CLI sessions.
//!
//! - `oidc`: people sign in to the web pages through the org's provider.
//! - `cli_login`: a signed-in person, or an enrollment token, enrolls a device's public key.
//! - `devices`: an enrolled device proves its key to get a 1-hour token; admins manage devices.
//!
//! Every secret is 32 random bytes and is looked up by its SHA-256, so the time a lookup takes says
//! nothing about the secret. A one-use row is taken with a single `UPDATE … WHERE used_at IS NULL`,
//! so only one of several requests at once gets it.

mod cli_login;
pub mod devices;
pub mod oidc;

pub(crate) use oidc::{SignIn, end_access, issuer};

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use axum::extract::State;
use axum::extract::rejection::FormRejection;
use axum::http::{HeaderName, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use preci_attest::keys::PublicKey;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

pub(crate) use self::oidc::may_go_on;
use crate::App;
use crate::auth::{WebCaller, new_secret};
use crate::http::{ApiError, blocking};
use crate::store::Store;
use crate::{scim, vals};

/// How long a device stays enrolled. After that its owner must log in through SSO again.
const DEVICE_SECONDS: i64 = 30 * 24 * 3600;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/setup/oidc", post(oidc::set_up))
        .route(
            "/api/v1/setup/admin",
            get(oidc::possible_admins).post(oidc::confirm_admin),
        )
        .route("/", get(home))
        .route("/auth/login", get(oidc::login))
        .route("/auth/callback", get(oidc::callback))
        .route("/auth/logout", post(oidc::logout))
        .route(
            "/login/cli",
            get(cli_login::cli_page).post(cli_login::cli_agree),
        )
        .route(
            "/login/device",
            get(cli_login::device_page).post(cli_login::device_decide),
        )
        .route("/api/v1/login/token", post(cli_login::swap_code))
        .route("/api/v1/login/device", post(cli_login::start_device_code))
        .route(
            "/api/v1/login/device/token",
            post(cli_login::poll_device_code),
        )
        .route("/api/v1/login/enroll", post(cli_login::enroll_with_token))
        .route("/api/v1/session/challenge", post(devices::challenge))
        .route("/api/v1/session", post(devices::session))
}

/// `GET /`, where a sign-in ends up: who is signed in, and where the work is done.
async fn home(
    State(app): State<App>,
    caller: Result<WebCaller, ApiError>,
) -> Result<Response, ApiError> {
    blocking(&app, move |app| {
        let who = match caller.ok() {
            Some(caller) => format!(
                "{}<form method=\"post\" action=\"auth/logout\"><button>Sign out</button></form>",
                signed_in_as(app, caller.user_id)?
            ),
            None => "<p><a href=\"auth/login\">Sign in</a></p>".into(),
        };
        let body = format!(
            "<p>To connect your computer, run <code>{}</code></p>\
             <p>Admins run <code>preci-server admin</code> on the server.</p>{who}",
            escape(&login_command(app))
        );
        Ok(page("preci server", &body))
    })
    .await
}

/// The command that logs a device in.
fn login_command(app: &App) -> String {
    format!("preci login {}", app.urls.public)
}

fn bad_request(app: &App, code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, code, message, login_command(app))
}

/// Reads a JSON body. The error doesn't repeat the body, which may hold a secret.
fn read_json<T: DeserializeOwned>(app: &App, body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|_| {
        bad_request(
            app,
            "invalid_request",
            "The request isn't JSON with the fields this address needs. The preci CLI and the server may be different versions.",
        )
    })
}

fn read_form<T>(app: &App, form: Result<Form<T>, FormRejection>) -> Result<T, ApiError> {
    form.map(|Form(fields)| fields).map_err(|_| {
        bad_request(
            app,
            "invalid_request",
            "The form was incomplete or couldn't be read.",
        )
    })
}

/// A JSON answer that carries a secret, so nothing on the way may keep it.
fn private_json(body: impl Serialize) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

// --- Enrolling -----------------------------------------------------------------------------------

/// A device that asks to be enrolled.
#[derive(Debug, Clone)]
struct NewDevice {
    name: String,
    key: PublicKey,
}

impl NewDevice {
    fn check(app: &App, name: &str, public_key: &str) -> Result<Self, ApiError> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 100 || name.chars().any(misleading) {
            return Err(bad_request(
                app,
                "invalid_request",
                "The device name must have 1 to 100 visible characters.",
            ));
        }
        let key = PublicKey::parse(public_key).map_err(|error| {
            bad_request(
                app,
                "invalid_request",
                format!("The device key can't be used: {error}."),
            )
        })?;
        Ok(Self {
            name: name.to_string(),
            key,
        })
    }
}

/// Control characters, and those that change the direction of the text around them. With them, a
/// name could make the consent page read differently.
pub(crate) fn misleading(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// How the reason of a device begins that is suspended because of another one.
const SUSPENDED: &str = "Results from your devices don't count, because one of them disagreed with hosted CI. Logging in again, with a new key or on another device doesn't change that. Only an admin can end it, with `preci-server admin devices restore` on the server.";

/// SQL: whether results of the device in table `devices` count. A suspension is about the person, so
/// it holds for all their devices, whenever they were enrolled, also once the suspended one is
/// revoked. It is worked out on each read, so that no order of events leaves a device out.
pub(crate) fn counting(devices: &str) -> String {
    format!(
        "{devices}.revoked_at IS NULL AND {devices}.user_id NOT IN ({})",
        accounts_of(
            "(SELECT held.user_id FROM devices AS held WHERE held.suspended_at IS NOT NULL)"
        )
    )
}

/// SQL: every account of the people that the accounts `users` belong to. A person has several after
/// the org changed its sign-in provider, or when the provider made them anew: then only the address
/// is the same.
pub(crate) fn accounts_of(users: &str) -> String {
    format!(
        "SELECT same.id FROM users AS same JOIN users AS known \
         ON same.id = known.id OR LOWER(same.email) = LOWER(known.email) \
         WHERE known.id IN {users}"
    )
}

/// The first suspension that an admin hasn't ended, of each person who has one.
pub(crate) struct Suspension {
    device: String,
    pub at: i64,
    reason: Option<String>,
}

pub(crate) fn suspensions(store: &dyn Store) -> Result<BTreeMap<i64, Suspension>> {
    let mut found = BTreeMap::new();
    for row in store.query(
        "SELECT same.id AS user_id, devices.name, devices.suspended_at, devices.suspended_reason \
         FROM devices JOIN users AS known ON known.id = devices.user_id \
         JOIN users AS same ON same.id = known.id OR LOWER(same.email) = LOWER(known.email) \
         WHERE devices.suspended_at IS NOT NULL ORDER BY devices.suspended_at, devices.id",
        &[],
    )? {
        found.entry(row.int("user_id")?).or_insert(Suspension {
            device: row.text("name")?.into(),
            at: row.int("suspended_at")?,
            reason: row.opt_text("suspended_reason")?.map(Into::into),
        });
    }
    Ok(found)
}

impl Suspension {
    /// Why another device of the person doesn't count.
    pub fn for_others(&self) -> String {
        let reason = self.reason.as_deref();
        format!(
            "This person's device {} is suspended. {}",
            self.device,
            reason.unwrap_or("The server has no reason on record.")
        )
    }
}

#[derive(Debug, Serialize)]
struct Enrolled {
    device_id: String,
    expires_at: i64,
    /// This key wasn't known before.
    #[serde(skip)]
    new: bool,
    /// Why this device's results don't count until an admin restores it.
    suspended: Option<String>,
}

/// Enrolls a device for a user, or renews it when that user logs in with the same key again.
///
/// Call it in a transaction. A suspension stays: see [`counting`].
fn enroll(app: &App, tx: &dyn Store, user: i64, device: &NewDevice) -> Result<Enrolled> {
    // Their access may have ended since they got the code or token.
    scim::admit_user(tx, user)?;
    let now = app.clock.now();
    let expires_at = now + DEVICE_SECONDS;
    let key = device.key.to_string();
    let new_id = format!("dev_{}", &new_secret()?[..32]);
    let new = tx.exec(
        "INSERT INTO devices (id, user_id, name, public_key, created_at, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (public_key) DO NOTHING",
        &vals![new_id, user, &device.name, &key, now, expires_at],
    )? == 1;
    let rows = tx.query(
        "UPDATE devices SET name = $1, expires_at = $2 \
         WHERE public_key = $3 AND user_id = $4 AND revoked_at IS NULL \
         RETURNING id",
        &vals![&device.name, expires_at, &key, user],
    )?;
    if let Some(row) = rows.first() {
        return Ok(Enrolled {
            device_id: row.text("id")?.to_string(),
            expires_at,
            new,
            suspended: suspensions(tx)?
                .contains_key(&user)
                .then(|| SUSPENDED.to_string()),
        });
    }
    let revoked = tx.query(
        "SELECT id FROM devices WHERE public_key = $1 AND revoked_at IS NOT NULL",
        &vals![&key],
    )?;
    let (status, code, message) = if revoked.is_empty() {
        (
            StatusCode::CONFLICT,
            "device_of_someone_else",
            "This device key is already enrolled by someone else.",
        )
    } else {
        (
            StatusCode::FORBIDDEN,
            "device_revoked",
            "An admin revoked this device, so its key can't be used again.",
        )
    };
    Err(ApiError::new(status, code, message, "preci logout").into())
}

// --- Pages ---------------------------------------------------------------------------------------

const STYLE: &str = "body{font:16px/1.5 system-ui,sans-serif;max-width:34rem;margin:3rem auto;padding:0 1rem}\
dt{font-weight:600}dd{margin:0 0 .75rem;overflow-wrap:anywhere}\
input,button{font:inherit;padding:.4rem .8rem;margin:.25rem .5rem .25rem 0}\
:root{color-scheme:light dark}";

/// Shown wherever a person is asked to connect a device.
const WARNING: &str =
    "<p><strong>Only continue if you started this on your own machine.</strong></p>";

/// A small page without scripts. `body` is HTML: put outside text through [`escape`] first.
fn page(title: &str, body: &str) -> Response {
    let style = STANDARD.encode(Sha256::digest(STYLE));
    // No `form-action`: browsers apply it to the redirect that follows the form too, and that one
    // goes to the CLI's own port. No strict `Referrer-Policy` either, or forms send `Origin: null`.
    let policy = format!(
        "default-src 'none'; style-src 'sha256-{style}'; base-uri 'none'; frame-ancestors 'none'"
    );
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width\">\
         <title>{title} - preci</title><style>{STYLE}</style></head>\
         <body><main><h1>{title}</h1>{body}</main></body></html>"
    );
    let headers: [(HeaderName, String); 3] = [
        (header::CONTENT_SECURITY_POLICY, policy),
        (header::CACHE_CONTROL, "no-store".into()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
    ];
    (headers, Html(html)).into_response()
}

/// Who the person at a consent page is signed in as. Without it, someone in a session that isn't
/// theirs would connect their computer to another person's account.
fn signed_in_as(app: &App, user: i64) -> Result<String> {
    let rows = app
        .store
        .query("SELECT email FROM users WHERE id = $1", &vals![user])?;
    let email = rows.first().context("the signed-in user is gone")?;
    Ok(format!(
        "<p>You are signed in as <strong>{}</strong>. If that isn't you, close this page.</p>",
        escape(email.text("email")?)
    ))
}

/// The device's name and key, for a person to compare.
fn describe(device: &NewDevice) -> String {
    format!(
        "<dl><dt>Device</dt><dd>{}</dd><dt>Key fingerprint</dt><dd><code>{}</code></dd></dl>",
        escape(&device.name),
        escape(&device.key.fingerprint()),
    )
}

fn hidden(name: &str, value: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"{name}\" value=\"{}\">",
        escape(value)
    )
}

/// Makes text safe between tags and inside a quoted attribute.
fn escape(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => safe.push_str("&amp;"),
            '<' => safe.push_str("&lt;"),
            '>' => safe.push_str("&gt;"),
            '"' => safe.push_str("&quot;"),
            '\'' => safe.push_str("&#39;"),
            c => safe.push(c),
        }
    }
    safe
}
