//! The three ways to enroll a device: the browser with PKCE (RFC 8252 and 7636), a device code
//! (RFC 8628), and a one-time token for build hosts.

use anyhow::{Result, anyhow};
use axum::Form;
use axum::body::Bytes;
use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::{Host, Url};

use super::{
    Enrolled, NewDevice, WARNING, bad_request, describe, enroll, hidden, oidc, page, private_json,
    read_form, read_json, signed_in_as,
};
use crate::App;
use crate::auth::{WebCaller, cookie, hash_secret, new_secret, session_cookie};
use crate::hosts;
use crate::http::{ApiError, blocking};
use crate::store::Row;
use crate::vals;

const CODE_SECONDS: i64 = 60;
const DEVICE_CODE_SECONDS: i64 = 900;
const POLL_SECONDS: i64 = 5;
const MAX_WRONG_CODES: i64 = 5;
/// Anyone can start a device-code login, and each one is a row for half an hour.
const MAX_DEVICE_CODES: i64 = 10_000;
/// In bytes. While someone signs in first, the whole login address waits in a cookie, and browsers
/// drop one over 4096 bytes. Our CLI sends 43 and about 35.
const MAX_STATE: usize = 128;
const MAX_REDIRECT: usize = 200;

// --- Browser login -------------------------------------------------------------------------------

/// What the CLI puts in the address it opens. The consent form sends the same fields back.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CliFields {
    redirect_uri: String,
    code_challenge: String,
    code_challenge_method: String,
    state: String,
    device_name: String,
    public_key: String,
}

struct CliLogin {
    redirect: Url,
    device: NewDevice,
}

impl CliFields {
    /// Checked for the page and again for its form, because anyone can send either.
    fn check(&self, app: &App) -> Result<CliLogin, ApiError> {
        let redirect = loopback(&self.redirect_uri).ok_or_else(|| {
            bad_request(
                app,
                "invalid_redirect",
                "The login must return to this computer: http://127.0.0.1 or http://[::1], with any port.",
            )
        })?;
        let sha256 = URL_SAFE_NO_PAD.decode(&self.code_challenge);
        if self.code_challenge_method != "S256" || !sha256.is_ok_and(|hash| hash.len() == 32) {
            return Err(bad_request(
                app,
                "invalid_request",
                "The login needs a PKCE challenge with the method S256.",
            ));
        }
        if self.state.is_empty() || self.state.len() > MAX_STATE {
            return Err(bad_request(
                app,
                "invalid_request",
                format!("The login needs a `state` of 1 to {MAX_STATE} characters."),
            ));
        }
        Ok(CliLogin {
            redirect,
            device: NewDevice::check(app, &self.device_name, &self.public_key)?,
        })
    }

    fn pairs(&self) -> [(&'static str, &str); 6] {
        [
            ("redirect_uri", &self.redirect_uri),
            ("code_challenge", &self.code_challenge),
            ("code_challenge_method", &self.code_challenge_method),
            ("state", &self.state),
            ("device_name", &self.device_name),
            ("public_key", &self.public_key),
        ]
    }
}

/// An `http` address on this computer, given as an IP. `localhost` could resolve elsewhere
/// (RFC 8252, section 8.3).
fn loopback(address: &str) -> Option<Url> {
    let url = Url::parse(address).ok()?;
    let local = match url.host()? {
        Host::Ipv4(ip) => ip == std::net::Ipv4Addr::LOCALHOST,
        Host::Ipv6(ip) => ip == std::net::Ipv6Addr::LOCALHOST,
        Host::Domain(_) => false,
    };
    let plain = url.scheme() == "http"
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none();
    (local && plain && address.len() <= MAX_REDIRECT).then_some(url)
}

/// `GET /login/cli`: asks whether to connect the computer.
pub async fn cli_page(
    State(app): State<App>,
    caller: Result<WebCaller, ApiError>,
    query: Result<Query<CliFields>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(fields) = query.map_err(|_| {
        bad_request(
            &app,
            "invalid_request",
            "The login address is incomplete or has a field twice.",
        )
    })?;
    let login = fields.check(&app)?;
    let caller = match caller {
        Ok(caller) => caller,
        Err(error) => {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(fields.pairs())
                .finish();
            return sign_in_first(&app, error, format!("/login/cli?{query}")).await;
        }
    };
    let person = blocking(&app, move |app| signed_in_as(app, caller.user_id)).await?;
    let inputs: String = fields
        .pairs()
        .iter()
        .map(|(name, value)| hidden(name, value))
        .collect();
    Ok(page(
        "Connect this computer?",
        &format!(
            "{person}{}{WARNING}<form method=\"post\" action=\"{}/login/cli\">{inputs}\
             <button>Connect</button></form><p>To refuse, close this page.</p>",
            describe(&login.device),
            super::escape(&app.urls.public),
        ),
    ))
}

/// Sends someone who isn't signed in through the provider and back. Other errors stay errors.
async fn sign_in_first(
    app: &App,
    error: ApiError,
    return_to: String,
) -> Result<Response, ApiError> {
    if error.status != StatusCode::UNAUTHORIZED {
        return Err(error);
    }
    oidc::with_provider(app, move |app| oidc::begin(app, &return_to)).await
}

/// `POST /login/cli`: the person agreed. Sends the browser to the CLI with a one-time code.
pub async fn cli_agree(
    State(app): State<App>,
    caller: WebCaller,
    form: Result<Form<CliFields>, FormRejection>,
) -> Result<Response, ApiError> {
    let fields = read_form(&app, form)?;
    let CliLogin {
        mut redirect,
        device,
    } = fields.check(&app)?;
    blocking(&app, move |app| {
        let now = app.clock.now();
        let code = new_secret()?;
        app.store.exec(
            "DELETE FROM login_codes WHERE expires_at <= $1",
            &vals![now],
        )?;
        app.store.exec(
            "INSERT INTO login_codes (code_hash, user_id, device_name, public_key, code_challenge, \
             redirect_uri, created_at, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            &vals![
                hash_secret(&code),
                caller.user_id,
                device.name,
                device.key.to_string(),
                &fields.code_challenge,
                redirect.as_str(),
                now,
                now + CODE_SECONDS
            ],
        )?;
        redirect
            .query_pairs_mut()
            .append_pair("code", &code)
            .append_pair("state", &fields.state);
        Ok(Redirect::to(redirect.as_str()).into_response())
    })
    .await
}

#[derive(Deserialize)]
struct SwapRequest {
    code: String,
    code_verifier: String,
}

/// `POST /api/v1/login/token`: swaps the one-time code for an enrolled device.
pub async fn swap_code(State(app): State<App>, body: Bytes) -> Result<Response, ApiError> {
    let request: SwapRequest = read_json(&app, &body)?;
    blocking(&app, move |app| {
        let refused = || {
            bad_request(
                app,
                "invalid_grant",
                "The login code is wrong, was used already, or is older than 60 seconds.",
            )
        };
        // Taken before the verifier is checked, so a stolen code allows one guess.
        let rows = app.store.query(
            "UPDATE login_codes SET used_at = $1 \
             WHERE code_hash = $2 AND used_at IS NULL AND expires_at > $1 \
             RETURNING user_id, device_name, public_key, code_challenge",
            &vals![app.clock.now(), hash_secret(&request.code)],
        )?;
        let row = rows.first().ok_or_else(refused)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&request.code_verifier));
        let expected = row.text("code_challenge")?;
        if !bool::from(challenge.as_bytes().ct_eq(expected.as_bytes())) {
            return Err(refused().into());
        }
        let (user, device) = (row.int("user_id")?, stored_device(app, row)?);
        enroll_alone(app, user, &device)
    })
    .await
}

fn stored_device(app: &App, row: &Row) -> Result<NewDevice> {
    Ok(NewDevice::check(
        app,
        row.text("device_name")?,
        row.text("public_key")?,
    )?)
}

fn enroll_alone(app: &App, user: i64, device: &NewDevice) -> Result<Response> {
    let mut enrolled = None;
    app.store.tx(&mut |tx| {
        enrolled = Some(enroll(app, tx, user, device)?);
        Ok(())
    })?;
    answer(enrolled)
}

fn answer(enrolled: Option<Enrolled>) -> Result<Response> {
    let enrolled = enrolled.ok_or_else(|| anyhow!("the transaction didn't run"))?;
    Ok(private_json(enrolled))
}

// --- Device codes --------------------------------------------------------------------------------

/// No vowels, so no words, and nothing that looks like a digit (RFC 8628, section 6.1).
const LETTERS: &[u8; 20] = b"BCDFGHJKLMNPQRSTVWXZ";

/// Eight random letters.
fn new_user_code() -> Result<String> {
    let mut code = String::new();
    while code.len() < 8 {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|error| anyhow!("the system gave no random bytes: {error}"))?;
        // 240 is the largest multiple of 20 in a byte; using the rest would favor some letters.
        let letters = bytes.iter().filter(|byte| **byte < 240);
        code.extend(letters.map(|byte| LETTERS[usize::from(byte % 20)] as char));
    }
    code.truncate(8);
    Ok(code)
}

/// How a typed code is looked up: any case, with or without the dash.
fn user_code_hash(typed: &str) -> String {
    let code: String = typed
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_uppercase();
    hash_secret(&code)
}

#[derive(Deserialize)]
struct DeviceCodeRequest {
    device_name: String,
    public_key: String,
}

/// `POST /api/v1/login/device`
pub async fn start_device_code(State(app): State<App>, body: Bytes) -> Result<Response, ApiError> {
    let request: DeviceCodeRequest = read_json(&app, &body)?;
    let device = NewDevice::check(&app, &request.device_name, &request.public_key)?;
    blocking(&app, move |app| {
        let now = app.clock.now();
        // Kept for a while after they expire, so the CLI hears "expired" and not "unknown".
        app.store.exec(
            "DELETE FROM device_codes WHERE expires_at <= $1",
            &vals![now - DEVICE_CODE_SECONDS],
        )?;
        let rows = app
            .store
            .query("SELECT COUNT(*) AS n FROM device_codes", &[])?;
        if rows[0].int("n")? >= MAX_DEVICE_CODES {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "too_many_logins",
                "Too many logins with a code are waiting on this server.",
                format!(
                    "Try again in half an hour, or log in with a browser: {}",
                    super::login_command(app)
                ),
            )
            .into());
        }
        let device_code = new_secret()?;
        for _ in 0..5 {
            let user_code = new_user_code()?;
            let added = app.store.exec(
                "INSERT INTO device_codes (device_code_hash, user_code_hash, device_name, \
                 public_key, interval_seconds, created_at, expires_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
                &vals![
                    hash_secret(&device_code),
                    user_code_hash(&user_code),
                    &device.name,
                    device.key.to_string(),
                    POLL_SECONDS,
                    now,
                    now + DEVICE_CODE_SECONDS
                ],
            )?;
            if added == 1 {
                return Ok(private_json(json!({
                    "device_code": device_code,
                    "user_code": format!("{}-{}", &user_code[..4], &user_code[4..]),
                    "verification_uri": format!("{}/login/device", app.urls.public),
                    "interval": POLL_SECONDS,
                    "expires_in": DEVICE_CODE_SECONDS,
                })));
            }
        }
        Err(anyhow!("no free user code after 5 tries"))
    })
    .await
}

fn code_form(app: &App) -> String {
    format!(
        "<p>Type the code that <code>preci login</code> shows on the other computer.</p>{WARNING}\
         <form method=\"post\" action=\"{}/login/device\"><label>Code \
         <input name=\"user_code\" autocomplete=\"off\" autocapitalize=\"characters\" \
         placeholder=\"XXXX-XXXX\" required autofocus></label><button>Next</button></form>",
        super::escape(&app.urls.public)
    )
}

/// `GET /login/device`: asks for the code another computer shows.
pub async fn device_page(
    State(app): State<App>,
    caller: Result<WebCaller, ApiError>,
) -> Result<Response, ApiError> {
    if let Err(error) = caller {
        return sign_in_first(&app, error, "/login/device".into()).await;
    }
    Ok(page("Connect another computer", &code_form(&app)))
}

#[derive(Deserialize)]
pub struct DeviceForm {
    user_code: String,
    /// Absent on the first page, which only looks the code up.
    decision: Option<Decision>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Approve,
    Deny,
}

/// `POST /login/device`: shows which computer a code belongs to, then connects or refuses it.
pub async fn device_decide(
    State(app): State<App>,
    caller: WebCaller,
    headers: HeaderMap,
    form: Result<Form<DeviceForm>, FormRejection>,
) -> Result<Response, ApiError> {
    let form = read_form(&app, form)?;
    let session = hash_secret(&cookie(&headers, session_cookie(&app.urls)).unwrap_or_default());
    blocking(&app, move |app| {
        let now = app.clock.now();
        // Counted as wrong before looking and taken back when right, so that guesses sent at the
        // same time can't slip past the limit.
        let allowed = app.store.exec(
            "UPDATE web_sessions SET wrong_codes = wrong_codes + 1 \
             WHERE token_hash = $1 AND wrong_codes < $2",
            &vals![&session, MAX_WRONG_CODES],
        )?;
        if allowed == 0 {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_codes",
                "Too many wrong codes were typed since you signed in.",
                format!(
                    "Sign out, open {}/auth/login and try again.",
                    app.urls.public
                ),
            )
            .into());
        }
        let hash = user_code_hash(&form.user_code);
        let rows = match form.decision {
            None => app.store.query(
                "SELECT device_name, public_key FROM device_codes \
                 WHERE user_code_hash = $1 AND status = 'pending' AND expires_at > $2",
                &vals![hash, now],
            )?,
            Some(decision) => {
                let status = match decision {
                    Decision::Approve => "approved",
                    Decision::Deny => "denied",
                };
                app.store.query(
                    "UPDATE device_codes SET status = $3, user_id = $4 \
                     WHERE user_code_hash = $1 AND status = 'pending' AND expires_at > $2 \
                     RETURNING device_name, public_key",
                    &vals![hash, now, status, caller.user_id],
                )?
            }
        };
        let row = rows.first().ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "unknown_code",
                "This code is wrong, has expired, or was answered already.",
                format!(
                    "Check the code on the other computer, then open {}/login/device again.",
                    app.urls.public
                ),
            )
        })?;
        app.store.exec(
            "UPDATE web_sessions SET wrong_codes = wrong_codes - 1 WHERE token_hash = $1",
            &vals![&session],
        )?;
        let device = describe(&stored_device(app, row)?);
        Ok(match form.decision {
            None => page(
                "Connect this computer?",
                &format!(
                    "{}{device}{WARNING}<form method=\"post\" action=\"{}/login/device\">{}\
                     <button name=\"decision\" value=\"approve\">Connect</button>\
                     <button name=\"decision\" value=\"deny\">Refuse</button></form>",
                    signed_in_as(app, caller.user_id)?,
                    super::escape(&app.urls.public),
                    hidden("user_code", &form.user_code),
                ),
            ),
            Some(Decision::Approve) => page(
                "Computer connected",
                &format!("{device}<p>Go back to its terminal. You can close this page.</p>"),
            ),
            Some(Decision::Deny) => page(
                "Computer refused",
                &format!("{device}<p>It wasn't connected. You can close this page.</p>"),
            ),
        })
    })
    .await
}

#[derive(Deserialize)]
struct PollRequest {
    device_code: String,
}

/// `POST /api/v1/login/device/token`. The error codes are those of RFC 8628, section 3.5.
pub async fn poll_device_code(State(app): State<App>, body: Bytes) -> Result<Response, ApiError> {
    let request: PollRequest = read_json(&app, &body)?;
    blocking(&app, move |app| {
        let now = app.clock.now();
        let hash = hash_secret(&request.device_code);
        let unknown = || {
            bad_request(
                app,
                "invalid_grant",
                "The server doesn't know this device code, or it was used already.",
            )
        };
        let rows = app.store.query(
            "SELECT status, interval_seconds, last_polled_at, expires_at, used_at \
             FROM device_codes WHERE device_code_hash = $1",
            &vals![&hash],
        )?;
        let row = rows.first().ok_or_else(unknown)?;
        if row.opt_int("used_at")?.is_some() {
            return Err(unknown().into());
        }
        if row.int("expires_at")? <= now {
            return Err(bad_request(
                app,
                "expired_token",
                "Nobody confirmed the code within 15 minutes.",
            )
            .into());
        }
        match row.text("status")? {
            "approved" => {}
            "denied" => {
                return Err(bad_request(
                    app,
                    "access_denied",
                    "The login was refused in the browser.",
                )
                .into());
            }
            _ => {
                let interval = row.int("interval_seconds")?;
                let too_fast = row
                    .opt_int("last_polled_at")?
                    .is_some_and(|last| now - last < interval);
                let interval = interval + if too_fast { 5 } else { 0 };
                app.store.exec(
                    "UPDATE device_codes SET last_polled_at = $1, interval_seconds = $2 \
                     WHERE device_code_hash = $3",
                    &vals![now, interval, &hash],
                )?;
                let next = format!("Open {}/login/device and type the code.", app.urls.public);
                let (code, message) = if too_fast {
                    (
                        "slow_down",
                        format!("Asked too often. Wait {interval} seconds between tries."),
                    )
                } else {
                    (
                        "authorization_pending",
                        "Nobody has confirmed the code yet.".to_string(),
                    )
                };
                return Err(ApiError::new(StatusCode::BAD_REQUEST, code, message, next).into());
            }
        }

        let mut enrolled = None;
        app.store.tx(&mut |tx| {
            let rows = tx.query(
                "UPDATE device_codes SET used_at = $1 \
                 WHERE device_code_hash = $2 AND status = 'approved' AND used_at IS NULL \
                 AND expires_at > $1 RETURNING user_id, device_name, public_key",
                &vals![now, &hash],
            )?;
            let row = rows.first().ok_or_else(unknown)?;
            let device = stored_device(app, row)?;
            enrolled = Some(enroll(app, tx, row.int("user_id")?, &device)?);
            Ok(())
        })?;
        answer(enrolled)
    })
    .await
}

// --- Enrollment tokens ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct EnrollRequest {
    token: String,
    device_name: String,
    public_key: String,
}

/// `POST /api/v1/login/enroll`: enrolls a build host for the admin who made the token.
///
/// `enroll_tokens.device_id` is what makes a device a host, for good: a person's key can't become a
/// host's here, and a host that logs in like a person stays a host.
pub async fn enroll_with_token(State(app): State<App>, body: Bytes) -> Result<Response, ApiError> {
    let request: EnrollRequest = read_json(&app, &body)?;
    let device = NewDevice::check(&app, &request.device_name, &request.public_key)?;
    blocking(&app, move |app| {
        let now = app.clock.now();
        let token = hash_secret(&request.token);
        let mut enrolled = None;
        // In one transaction, so a device that can't be enrolled doesn't use the token up.
        app.store.tx(&mut |tx| {
            let rows = tx.query(
                "UPDATE enroll_tokens SET used_at = $1 \
                 WHERE token_hash = $2 AND used_at IS NULL AND expires_at > $1 \
                 RETURNING created_by",
                &vals![now, &token],
            )?;
            let row = rows.first().ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_token",
                    "The enrollment token is wrong, was used already, or is older than 1 hour.",
                    format!(
                        "Ask an admin for a new token from `preci-server admin hosts token`, then run `preci login {}` with it.",
                        app.urls.public
                    ),
                )
            })?;
            let done = enroll(app, tx, row.int("created_by")?, &device)?;
            if !done.new && !hosts::is_host(tx, &done.device_id)? {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "device_of_a_person",
                    "This device is already logged in for a person, and a build host needs a login of its own.",
                    "Run `preci logout`, then log in again with the enrollment token.",
                )
                .into());
            }
            tx.exec(
                "UPDATE enroll_tokens SET device_id = $1 WHERE token_hash = $2",
                &vals![&done.device_id, &token],
            )?;
            enrolled = Some(done);
            Ok(())
        })?;
        answer(enrolled)
    })
    .await
}
