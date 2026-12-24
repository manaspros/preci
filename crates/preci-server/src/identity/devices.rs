//! CLI sessions, enrollment tokens, and what admins do with devices.

use anyhow::Result;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use preci_attest::SESSION_TYPE;
use preci_attest::dsse::{self, Envelope};
use preci_attest::keys::PublicKey;
use serde::Deserialize;
use serde_json::json;

use super::{accounts_of, login_command, private_json, read_json, suspensions};
use crate::App;
use crate::auth::{hash_secret, new_secret};
use crate::evaluate::queue_heads_of;
use crate::http::{ApiError, blocking};
use crate::{scim, vals};

const CHALLENGE_SECONDS: i64 = 60;
const SESSION_SECONDS: i64 = 3600;
const ENROLL_TOKEN_SECONDS: i64 = 3600;

/// The answer to every failed proof. It doesn't say which check failed; the log does.
fn refused(app: &App, why: &str) -> anyhow::Error {
    tracing::info!("refused a CLI session: {why}");
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "not_logged_in",
        "The server doesn't accept this device: its login expired, it was revoked, or its proof was wrong.",
        login_command(app),
    )
    .into()
}

#[derive(Deserialize)]
struct ChallengeRequest {
    device_id: String,
}

/// `POST /api/v1/session/challenge`
pub async fn challenge(State(app): State<App>, body: Bytes) -> Result<Response, ApiError> {
    let request: ChallengeRequest = read_json(&app, &body)?;
    blocking(&app, move |app| {
        let now = app.clock.now();
        let challenge = new_secret()?;
        app.store
            .exec("DELETE FROM tokens WHERE expires_at <= $1", &vals![now])?;
        let added = app.store.exec(
            "INSERT INTO tokens (token_hash, kind, device_id, created_at, expires_at) \
             SELECT $1, 'challenge', id, $2, $3 FROM devices \
             WHERE id = $4 AND revoked_at IS NULL AND expires_at > $2",
            &vals![
                hash_secret(&challenge),
                now,
                now + CHALLENGE_SECONDS,
                request.device_id
            ],
        )?;
        if added == 0 {
            return Err(refused(app, "unknown, revoked or expired device"));
        }
        Ok(private_json(json!({"challenge": challenge})))
    })
    .await
}

#[derive(Deserialize)]
struct SessionRequest {
    envelope: Envelope,
}

/// What a device signs.
#[derive(Deserialize)]
struct Proof {
    device_id: String,
    challenge: String,
}

/// `POST /api/v1/session`
pub async fn session(State(app): State<App>, body: Bytes) -> Result<Response, ApiError> {
    let SessionRequest { envelope } = read_json(&app, &body)?;
    blocking(&app, move |app| {
        let now = app.clock.now();
        let claimed =
            claimed_device(&envelope).ok_or_else(|| refused(app, "unreadable envelope"))?;
        let rows = app.store.query(
            "SELECT public_key, expires_at FROM devices \
             WHERE id = $1 AND revoked_at IS NULL AND expires_at > $2",
            &vals![&claimed, now],
        )?;
        let device = rows
            .first()
            .ok_or_else(|| refused(app, "unknown, revoked or expired device"))?;
        let key = PublicKey::parse(device.text("public_key")?)?;
        let signed = dsse::verify(&envelope, SESSION_TYPE, &[key])
            .map_err(|_| refused(app, "the signature doesn't match"))?;
        // From here on, only the signed bytes count.
        let proof: Proof =
            serde_json::from_slice(&signed).map_err(|_| refused(app, "unreadable proof"))?;
        if proof.device_id != claimed {
            return Err(refused(app, "the proof names another device"));
        }
        let taken = app.store.exec(
            "UPDATE tokens SET used_at = $1 WHERE token_hash = $2 AND kind = 'challenge' \
             AND device_id = $3 AND used_at IS NULL AND expires_at > $1",
            &vals![now, hash_secret(&proof.challenge), &proof.device_id],
        )?;
        if taken != 1 {
            return Err(refused(app, "unknown, used or expired challenge"));
        }

        let token = new_secret()?;
        let expires_at = (now + SESSION_SECONDS).min(device.int("expires_at")?);
        app.store.exec(
            "INSERT INTO tokens (token_hash, kind, device_id, created_at, expires_at) \
             VALUES ($1, 'session', $2, $3, $4)",
            &vals![hash_secret(&token), &proof.device_id, now, expires_at],
        )?;
        app.store.exec(
            "UPDATE devices SET last_seen_at = $1 WHERE id = $2",
            &vals![now, &proof.device_id],
        )?;
        Ok(private_json(
            json!({"token": token, "expires_at": expires_at}),
        ))
    })
    .await
}

/// The device an unverified envelope claims to be from. Good only for choosing the key to check it
/// with: a false claim picks a key that didn't sign it.
fn claimed_device(envelope: &Envelope) -> Option<String> {
    // DSSE allows both base64 alphabets.
    let payload = envelope.payload.replace('-', "+").replace('_', "/");
    let bytes = STANDARD_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let proof: Proof = serde_json::from_slice(&bytes).ok()?;
    Some(proof.device_id)
}

/// A token that enrolls one build host within an hour, as a device of `owner`, an admin.
pub fn new_enroll_token(app: &App, owner: i64) -> Result<String> {
    let token = new_secret()?;
    let now = app.clock.now();
    app.store.exec(
        "INSERT INTO enroll_tokens (token_hash, created_by, created_at, expires_at) \
         VALUES ($1, $2, $3, $4)",
        &vals![hash_secret(&token), owner, now, now + ENROLL_TOKEN_SECONDS],
    )?;
    Ok(token)
}

/// One enrolled device, as an admin sees it.
pub struct Device {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub fingerprint: String,
    pub expires_at: i64,
    pub last_seen_at: Option<i64>,
    pub revoked_at: Option<i64>,
    /// This device or another one of the same person.
    pub suspended_at: Option<i64>,
    pub suspended_reason: Option<String>,
    /// SCIM is on and doesn't list the owner: they can't sign in, but the device still works.
    pub unlisted: bool,
}

pub fn all(app: &App) -> Result<Vec<Device>> {
    let scim_on = scim::is_on(app.store.as_ref())?;
    let rows = app.store.query(
        "SELECT devices.id, devices.user_id, devices.name, devices.public_key, devices.expires_at, \
         devices.last_seen_at, devices.revoked_at, devices.suspended_at, \
         devices.suspended_reason, users.issuer, users.subject, users.email FROM devices \
         JOIN users ON users.id = devices.user_id \
         ORDER BY users.email, devices.name, devices.id",
        &[],
    )?;
    let suspensions = suspensions(app.store.as_ref())?;
    rows.iter()
        .map(|row| {
            let email = row.text("email")?;
            let unlisted = scim_on
                && !scim::may_sign_in(app, row.text("issuer")?, row.text("subject")?, email)?;
            let mut suspended_at = row.opt_int("suspended_at")?;
            let mut suspended_reason = row.opt_text("suspended_reason")?.map(String::from);
            let other = suspensions.get(&row.int("user_id")?);
            if let (None, Some(other)) = (suspended_at, other) {
                suspended_at = Some(other.at);
                suspended_reason = Some(other.for_others());
            }
            Ok(Device {
                id: row.text("id")?.into(),
                name: row.text("name")?.into(),
                owner: email.into(),
                fingerprint: PublicKey::parse(row.text("public_key")?)?.fingerprint(),
                expires_at: row.int("expires_at")?,
                last_seen_at: row.opt_int("last_seen_at")?,
                revoked_at: row.opt_int("revoked_at")?,
                suspended_at,
                suspended_reason,
                unlisted,
            })
        })
        .collect()
}

/// How an admin lists the devices and their ids.
const LIST: &str = "preci-server admin devices list";

fn unknown_device() -> anyhow::Error {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "no_such_device",
        "There is no device with this id.",
        LIST,
    )
    .into()
}

/// For good: the key can't be enrolled again.
pub fn revoke(app: &App, id: &str) -> Result<()> {
    let now = app.clock.now();
    app.store.tx(&mut |tx| {
        // Revoking twice keeps the first time.
        let found = tx.exec(
            "UPDATE devices SET revoked_at = COALESCE(revoked_at, $1) WHERE id = $2",
            &vals![now, id],
        )?;
        if found == 0 {
            return Err(unknown_device());
        }
        tx.exec("DELETE FROM tokens WHERE device_id = $1", &vals![id])?;
        // What its results turned green must not stay so.
        queue_heads_of(app, tx, id, now)
    })
}

/// Ends the suspension of the device's owner, for all their devices.
pub fn restore(app: &App, id: &str) -> Result<()> {
    let mut restored = 0;
    app.store.tx(&mut |tx| {
        restored = tx.exec(
            &format!(
                "UPDATE devices SET suspended_at = NULL, suspended_reason = NULL \
                 WHERE user_id IN ({})",
                accounts_of(
                    "(SELECT owner.user_id FROM devices AS owner \
                     WHERE owner.id = $1 AND owner.revoked_at IS NULL)"
                )
            ),
            &vals![id],
        )?;
        if restored == 0 {
            return Ok(());
        }
        queue_heads_of(app, tx, id, app.clock.now())
    })?;
    if restored > 0 {
        return Ok(());
    }
    let known = app
        .store
        .query("SELECT id FROM devices WHERE id = $1", &vals![id])?;
    if known.is_empty() {
        return Err(unknown_device());
    }
    Err(ApiError::new(
        StatusCode::CONFLICT,
        "device_revoked",
        "This device was revoked for good. Its owner has to log in with a new key. If its owner is suspended, the new key is too: restore that device.",
        format!(
            "On that device, run `preci logout`, then `{}`",
            login_command(app)
        ),
    )
    .into())
}
