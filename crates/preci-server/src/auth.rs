//! Who is calling: extractors for devices, people in a browser, and the first-run setup.

use anyhow::{Result, anyhow};
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use sha2::{Digest, Sha256};

use crate::App;
use crate::http::{ApiError, blocking};
use crate::settings::{self, Urls};
use crate::vals;

/// The browser session cookie on plain http; see [`session_cookie`]. Its value is a secret from
/// [`new_secret`]; `web_sessions` has the hash.
pub const SESSION_COOKIE: &str = "preci_session";

/// The name of the session cookie. With `__Host-`, a browser takes it only from this exact host, so
/// a sibling site can't sign someone in to a session of its own. Browsers want https for that.
pub fn session_cookie(urls: &Urls) -> &'static str {
    if urls.is_https() {
        "__Host-preci_session"
    } else {
        SESSION_COOKIE
    }
}

/// A new secret for a token, code or cookie: 32 random bytes in hex.
pub fn new_secret() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow!("the system gave no random bytes: {error}"))?;
    Ok(hex::encode(bytes))
}

/// How a secret is stored and looked up. A plain hash is enough for 32 random bytes.
pub fn hash_secret(secret: &str) -> String {
    hex::encode(Sha256::digest(secret))
}

/// A person's device with a valid CLI token (`Authorization: Bearer …`). Build hosts are refused.
///
/// A host runs other people's code, and that code can read the host's token. So a route is closed to
/// hosts unless it asks for a [`HostCaller`] or an [`EnrolledCaller`].
///
/// A suspended device still gets in, so that it can fetch policy and be told why its results don't
/// count. Intake refuses its submissions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCaller {
    pub device_id: String,
    pub user_id: i64,
}

/// A build host with a valid CLI token: a device that was enrolled with an enrollment token.
///
/// It may be suspended, or have no repos yet. [`crate::hosts`] checks that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCaller {
    pub device_id: String,
}

/// A person's device or a build host. Only for what every machine may read, such as the policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrolledCaller {
    pub device_id: String,
    pub user_id: i64,
    pub host: bool,
}

/// Someone signed in with a browser. Requests that change something must come from our own pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebCaller {
    pub user_id: i64,
    pub admin: bool,
}

/// Whoever has the setup link from the server log, until setup is finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupCaller;

/// The setup link together with the admin who is signed in in the same browser, if one is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupStep {
    pub admin: Option<i64>,
}

impl FromRequestParts<App> for EnrolledCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        let refused = || {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "not_logged_in",
                "This device isn't logged in, or its login has expired.",
                format!("preci login {}", app.urls.public),
            )
        };
        let token = bearer(&parts.headers).ok_or_else(refused)?;
        let caller = blocking(app, move |app| {
            let rows = app.store.query(
                "SELECT devices.id, devices.user_id, \
                 (SELECT COUNT(*) FROM enroll_tokens WHERE enroll_tokens.device_id = devices.id) AS host \
                 FROM tokens \
                 JOIN devices ON devices.id = tokens.device_id \
                 WHERE tokens.token_hash = $1 AND tokens.kind = 'session' AND tokens.expires_at > $2 \
                 AND devices.revoked_at IS NULL AND devices.expires_at > $2",
                &vals![hash_secret(&token), app.clock.now()],
            )?;
            rows.first()
                .map(|row| {
                    Ok(Self {
                        device_id: row.text("id")?.to_string(),
                        user_id: row.int("user_id")?,
                        host: row.int("host")? > 0,
                    })
                })
                .transpose()
        })
        .await?;
        caller.ok_or_else(refused)
    }
}

impl FromRequestParts<App> for DeviceCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        let caller = EnrolledCaller::from_request_parts(parts, app).await?;
        if caller.host {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "host_not_allowed",
                "This is a build host's login. It can only work on the jobs the server gives it.",
                format!(
                    "On your own computer, run `preci login {}`.",
                    app.urls.public
                ),
            ));
        }
        Ok(Self {
            device_id: caller.device_id,
            user_id: caller.user_id,
        })
    }
}

impl FromRequestParts<App> for HostCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        let caller = EnrolledCaller::from_request_parts(parts, app).await?;
        if !caller.host {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "not_a_host",
                "This device isn't a build host.",
                format!(
                    "Ask an admin to run `preci-server admin hosts token` on the server, then run `preci login {} --enroll-token <token>` on the build host.",
                    app.urls.public
                ),
            ));
        }
        Ok(Self {
            device_id: caller.device_id,
        })
    }
}

impl FromRequestParts<App> for WebCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        if !parts.method.is_safe() {
            let origin = parts.headers.get(header::ORIGIN);
            if origin.is_none_or(|origin| origin.as_bytes() != app.urls.origin().as_bytes()) {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "wrong_origin",
                    "This request didn't come from this server's own pages.",
                    format!("Open {}", app.urls.public),
                ));
            }
        }
        let refused = || {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "not_signed_in",
                "You aren't signed in, or your session has expired.",
                format!("Open {}/auth/login", app.urls.public),
            )
        };
        let session = cookie(&parts.headers, session_cookie(&app.urls)).ok_or_else(refused)?;
        let caller = blocking(app, move |app| {
            let rows = app.store.query(
                "SELECT users.id, users.admin FROM web_sessions \
                 JOIN users ON users.id = web_sessions.user_id \
                 WHERE web_sessions.token_hash = $1 AND web_sessions.expires_at > $2",
                &vals![hash_secret(&session), app.clock.now()],
            )?;
            rows.first()
                .map(|row| {
                    Ok(Self {
                        user_id: row.int("id")?,
                        admin: row.int("admin")? != 0,
                    })
                })
                .transpose()
        })
        .await?;
        caller.ok_or_else(refused)
    }
}

impl FromRequestParts<App> for SetupCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        let token = bearer(&parts.headers);
        let valid = match token {
            Some(token) => {
                blocking(app, move |app| {
                    settings::is_setup_token(app.store.as_ref(), &token)
                })
                .await?
            }
            None => false,
        };
        if valid {
            return Ok(Self);
        }
        Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "setup_link_invalid",
            "This setup link doesn't work: a newer one was printed, or setup is already finished.",
            format!(
                "Open the newest setup link in the server's log, or {} if setup is finished.",
                app.urls.public
            ),
        ))
    }
}

impl FromRequestParts<App> for SetupStep {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        SetupCaller::from_request_parts(parts, app).await?;
        let person = WebCaller::from_request_parts(parts, app).await.ok();
        Ok(Self {
            admin: person
                .filter(|person| person.admin)
                .map(|admin| admin.user_id),
        })
    }
}

/// The token of `Authorization: Bearer <token>`.
fn bearer(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim().to_string())
}

/// The value of one cookie.
pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
}
