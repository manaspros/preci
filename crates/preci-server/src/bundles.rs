//! Publishing and serving signed policy bundles.
//!
//! The server can't author policy: it only passes on envelopes that a registered key signed, and
//! clients check them again with the keys in their own repo.

use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use preci_attest::bundle::{BundleError, BundlePayload, open_bundle};
use preci_attest::dsse::Envelope;
use preci_attest::keys::PublicKey;
use preci_core::policy::PolicySet;
use preci_when::When;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::app::App;
use crate::auth::{EnrolledCaller, SetupStep};
use crate::http::{ApiError, blocking};
use crate::identity::may_go_on;
use crate::jobs::Job;
use crate::store::{Row, Store};
use crate::vals;

/// How far above every earlier version a new bundle may be.
///
/// Versions are the release workflow's run number. A workflow that ran every minute without
/// publishing would need almost two years to get this far. Without a limit, one bundle with the
/// highest version there is would block every later release for good.
pub const MAX_VERSION_JUMP: i64 = 1_000_000;

/// The longest a bundle may count. preci signs for 30 days; a leaked key can't sign for ever.
const MAX_LIFETIME: i64 = 90 * 24 * 60 * 60;
/// How far the signer's clock may be ahead.
const CLOCK_SKEW: i64 = 5 * 60;
/// One key signs a bundle, and two while the key is being replaced.
const MAX_SIGNATURES: usize = 3;
/// How many bundles without a registered signature the server checks in a minute.
const STRANGERS_PER_MINUTE: u32 = 60;

/// A policy bundle, and who vouches for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub payload: BundlePayload,
    /// The keys that signed it and are registered here and not revoked, as `org.bundle_keys` writes
    /// them. Never empty. Whether a repo trusts one of them is for the caller to check.
    pub signers: Vec<String>,
}

/// The newest bundle that a key in use signed, even when it has expired: compare `expires_at` with
/// the clock.
pub fn latest(app: &App) -> Result<Option<Published>> {
    let store = app.store.as_ref();
    newest_row(store)?.map(|row| open(store, &row)).transpose()
}

/// Bundle `v`, even when it has expired or is no longer the newest. `None` when it was never
/// published here, or when every key that signed it was revoked since.
pub fn version(app: &App, v: u64) -> Result<Option<Published>> {
    let Ok(v) = i64::try_from(v) else {
        return Ok(None);
    };
    let store = app.store.as_ref();
    version_row(store, v)?
        .map(|row| open(store, &row))
        .transpose()
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/bundle-keys", post(add_key_in_setup))
        .route(
            "/api/v1/bundles",
            put(publish).layer(Extension(Arc::new(Strangers::default()))),
        )
        .route("/api/v1/bundles/latest", get(serve_latest))
}

/// The answer when a policy is needed and none was published yet.
pub(crate) fn no_policy() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "no_policy",
        "This server has no policy yet.",
        "Ask an admin to run the release workflow of the policy repo.",
    )
}

/// Reads a JSON body. axum's own extractor would answer a bad one in plain text.
pub(crate) fn read_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|error| {
        // The position only: the rest of the message can quote the body, secrets included.
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            format!(
                "The request isn't the JSON this address expects (line {}, column {}).",
                error.line(),
                error.column()
            ),
            "If the preci CLI sent this, update preci and preci-server to the same version.",
        )
    })
}

/// A bundle counts while the key in its row does. [`revoke_key`] keeps the rows right for bundles
/// that several keys signed.
const COUNTED: &str = "SELECT bundles.version, bundles.envelope, bundles.expires_at FROM bundles \
     JOIN bundle_keys ON bundle_keys.public_key = bundles.public_key \
     WHERE bundle_keys.revoked_at IS NULL";

/// Version, envelope and expiry of the newest bundle that counts.
pub(crate) fn newest_row(store: &dyn Store) -> Result<Option<Row>> {
    let sql = format!("{COUNTED} ORDER BY bundles.version DESC LIMIT 1");
    Ok(store.query(&sql, &[])?.into_iter().next())
}

/// The same for one version.
pub(crate) fn version_row(store: &dyn Store, version: i64) -> Result<Option<Row>> {
    let sql = format!("{COUNTED} AND bundles.version = $1");
    Ok(store.query(&sql, &vals![version])?.into_iter().next())
}

/// The registered keys that weren't revoked.
fn keys_in_use(store: &dyn Store) -> Result<Vec<PublicKey>> {
    store
        .query(
            "SELECT public_key FROM bundle_keys WHERE revoked_at IS NULL ORDER BY public_key",
            &[],
        )?
        .iter()
        .map(|row| Ok(PublicKey::parse(row.text("public_key")?)?))
        .collect()
}

fn signed_by(env: &Envelope, key: &PublicKey) -> bool {
    open_bundle(env, std::slice::from_ref(key), i64::MIN, 0).is_ok()
}

/// Reads a stored bundle, checking its signatures again.
fn open(store: &dyn Store, row: &Row) -> Result<Published> {
    let env: Envelope = serde_json::from_str(row.text("envelope")?)?;
    let keys = keys_in_use(store)?;
    let payload =
        open_bundle(&env, &keys, i64::MIN, 0).context("a stored policy bundle is damaged")?;
    let signers = keys
        .iter()
        .filter(|key| signed_by(&env, key))
        .map(PublicKey::to_string)
        .collect();
    Ok(Published { payload, signers })
}

#[derive(Deserialize)]
struct KeyRequest {
    public_key: String,
}

impl KeyRequest {
    fn read(body: &[u8]) -> Result<PublicKey, ApiError> {
        let request: Self = read_body(body)?;
        PublicKey::parse(request.public_key.trim()).map_err(|error| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "bad_key",
                format!("The key can't be used: {error}."),
                "Paste the `ed25519:…` line that `preci policy key <owner>/<name> --server <url>` printed.",
            )
        })
    }
}

/// Accepts policy that `key` signed. `added_by` is nobody during setup and for the admin commands.
pub fn add_key(app: &App, key: &PublicKey, added_by: Option<i64>) -> Result<()> {
    let key = key.to_string();
    app.store.exec(
        "INSERT INTO bundle_keys (public_key, added_by, created_at) VALUES ($1, $2, $3) \
         ON CONFLICT DO NOTHING",
        &vals![&key, added_by, app.clock.now()],
    )?;
    let revoked = app.store.query(
        "SELECT public_key FROM bundle_keys WHERE public_key = $1 AND revoked_at IS NOT NULL",
        &vals![&key],
    )?;
    if !revoked.is_empty() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "key_revoked",
            "This key was revoked, so it can't be used again.",
            "Make a new key for the policy repo and register that one.",
        )
        .into());
    }
    Ok(())
}

/// `POST /api/v1/bundle-keys`: the setup wizard's step. Later, `preci-server admin signing-keys`.
async fn add_key_in_setup(
    State(app): State<App>,
    step: SetupStep,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let key = KeyRequest::read(&body)?;
    blocking(&app, move |app| {
        may_go_on(app.store.as_ref(), step)?;
        add_key(app, &key, step.admin)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Takes a key out of use for good, and with it every bundle that no other key in use signed.
pub fn revoke_key(app: &App, key: &PublicKey) -> Result<()> {
    let key = key.to_string();
    let now = app.clock.now();
    app.store.tx(&mut |tx| {
        let known = tx.exec(
            "UPDATE bundle_keys SET revoked_at = COALESCE(revoked_at, $1) WHERE public_key = $2",
            &vals![now, &key],
        )?;
        if known == 0 {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "unknown_key",
                "This key isn't registered on this server, so no bundle it signed counts here.",
                "preci-server admin signing-keys list",
            )
            .into());
        }
        let keys = keys_in_use(tx)?;
        let signed = tx.query(
            "SELECT version, envelope FROM bundles WHERE public_key = $1",
            &vals![&key],
        )?;
        for row in &signed {
            let env: Envelope = serde_json::from_str(row.text("envelope")?)?;
            if let Some(other) = keys.iter().find(|key| signed_by(&env, key)) {
                tx.exec(
                    "UPDATE bundles SET public_key = $1 WHERE version = $2",
                    &vals![other.to_string(), row.int("version")?],
                )?;
            }
        }
        // Another bundle may be the newest now.
        app.jobs.push(tx, Job::Sweep, now)
    })
}

/// Counts bundles that no registered key signed. Checking a signature costs time, and nobody has
/// to log in for it.
#[derive(Default)]
struct Strangers {
    /// When the current minute began, and the bundles in it.
    window: Mutex<(i64, u32)>,
}

impl Strangers {
    /// Counts a bundle before it is checked, so that many at once don't slip through.
    fn enter(&self, now: i64) -> Result<(), ApiError> {
        let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        if !(window.0..window.0.saturating_add(60)).contains(&now) {
            *window = (now, 0);
        }
        if window.1 >= STRANGERS_PER_MINUTE {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_requests",
                "Too many policy bundles without a registered signature arrived in the last minute.",
                "Wait a minute, then run the release workflow again.",
            ));
        }
        window.1 += 1;
        Ok(())
    }

    /// Takes back one that a registered key did sign.
    fn known(&self) {
        let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        window.1 = window.1.saturating_sub(1);
    }
}

/// Anyone may call this: only the signature of a registered key counts.
async fn publish(
    State(app): State<App>,
    Extension(strangers): Extension<Arc<Strangers>>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let env: Envelope = read_body(&body)?;
    if env.signatures.len() > MAX_SIGNATURES {
        let what = format!("it has more than {MAX_SIGNATURES} signatures");
        return Err(refuse(BundleError::Format(what)));
    }
    strangers.enter(app.clock.now())?;
    blocking(&app, move |app| {
        let (bundle, key) = check_bundle(app, &env, &strangers)?;
        let version = i64::try_from(bundle.version).map_err(|_| unreadable("its version"))?;
        let envelope = serde_json::to_string(&env)?;
        app.store.tx(&mut |tx| {
            let newest = match newest_row(tx)? {
                Some(row) => {
                    let org = open(tx, &row)?.payload.org;
                    if org != bundle.org {
                        return Err(wrong_org(&bundle.org, &org, "this server's policy").into());
                    }
                    row.int("version")?
                }
                None => 0,
            };
            let old = || old_version(version, newest);
            if version <= newest {
                return Err(old().into());
            }
            let highest = tx.query("SELECT MAX(version) AS version FROM bundles", &[])?;
            // Bundles of revoked keys count here: laptops may have seen them, so the next release
            // has to be able to go above them.
            let highest = match highest.first() {
                Some(row) => row.opt_int("version")?.unwrap_or(0),
                None => 0,
            };
            if version.saturating_sub(highest) > MAX_VERSION_JUMP {
                return Err(version_jump(version, highest).into());
            }
            tx.exec(
                "DELETE FROM bundles WHERE version = $1 AND public_key IN \
                 (SELECT public_key FROM bundle_keys WHERE revoked_at IS NOT NULL)",
                &vals![version],
            )?;
            let now = app.clock.now();
            let added = tx.exec(
                "INSERT INTO bundles \
                 (version, envelope, public_key, source_commit, issued_at, expires_at, published_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
                &vals![
                    version,
                    &envelope,
                    key.to_string(),
                    &bundle.source_commit,
                    bundle.issued_at,
                    bundle.expires_at,
                    now
                ],
            )?;
            if added == 0 {
                // The same version was published at the same moment.
                return Err(old().into());
            }
            app.jobs.push(tx, Job::Sweep, now)
        })?;
        tracing::info!(version, "new policy bundle published");
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// The content of a bundle that may be published, and the key that signed it.
fn check_bundle(
    app: &App,
    env: &Envelope,
    strangers: &Strangers,
) -> Result<(BundlePayload, PublicKey)> {
    let keys = keys_in_use(app.store.as_ref())?;
    let now = app.clock.now();
    let opened = open_bundle(env, &keys, now, 0);
    if opened != Err(BundleError::BadSignature) {
        strangers.known();
    }
    let bundle = opened.map_err(refuse)?;
    let key = keys
        .into_iter()
        .find(|key| signed_by(env, key))
        .context("one of the keys signed it")?;

    let public = format!("{}{}", app.urls.origin(), public_path(&app.urls.public));
    if let Some(server) = &bundle.server
        && server.trim_end_matches('/') != public
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "wrong_server",
            format!(
                "This policy bundle was signed for the server {server}, and this one is {public}."
            ),
            format!("Set PRECI_SERVER in the release workflow to {public}, then run it again."),
        )
        .into());
    }
    let lifetime = bundle.expires_at.saturating_sub(bundle.issued_at);
    if !(1..=MAX_LIFETIME).contains(&lifetime) || bundle.issued_at > now + CLOCK_SKEW {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_lifetime",
            format!(
                "A policy bundle has to be signed no later than now, and can last {} days at most.",
                MAX_LIFETIME / (24 * 60 * 60)
            ),
            "Check the clock of the computer that signed it, then run the release workflow again.",
        )
        .into());
    }

    let (org, problems) = match PolicySet::from_files(&bundle.files) {
        Ok(policy) => {
            let mut problems = policy.problems_at(now);
            problems.extend(
                policy.bad_conditions(|when| When::parse(when).err().map(|e| e.to_string())),
            );
            (Some(policy.org.name.clone()), problems)
        }
        Err(error) => (None, error.problems),
    };
    if !problems.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "policy_broken",
            format!("The policy has problems:\n{}", problems.join("\n")),
            "preci policy check",
        )
        .into());
    }
    if let Some(org) = org.filter(|org| *org != bundle.org) {
        return Err(wrong_org(&bundle.org, &org, "its org.yml").into());
    }
    // Postgres can't store a NUL, and a commit has none.
    if bundle.source_commit.contains('\0') {
        return Err(unreadable("its source commit").into());
    }
    Ok((bundle, key))
}

/// The path of a web address, for a server that isn't at the top of its host.
fn public_path(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.find('/').map_or("", |at| &rest[at..])
}

fn wrong_org(bundle: &str, other: &str, whose: &str) -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "wrong_org",
        format!("This policy bundle is for the org `{bundle}`, but {whose} is for `{other}`."),
        "Check `name` in org.yml, and that the release workflow names the right server.",
    )
}

fn refuse(error: BundleError) -> ApiError {
    let message = error.to_string();
    match error {
        BundleError::BadSignature => ApiError::new(
            StatusCode::FORBIDDEN,
            "unknown_key",
            "No key registered on this server signed this policy bundle, or it was changed after signing.",
            "Register the policy repo's public key on this server, then run the release workflow again.",
        ),
        BundleError::Expired => ApiError::new(
            StatusCode::BAD_REQUEST,
            "bundle_expired",
            "This policy bundle has already expired.",
            "Run the release workflow of the policy repo again.",
        ),
        BundleError::Older | BundleError::Format(_) => ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_bundle",
            format!("The server can't use this: {message}."),
            "Use the same version of preci in the release workflow and on the server.",
        ),
    }
}

fn unreadable(what: &str) -> ApiError {
    refuse(BundleError::Format(format!("{what} isn't valid")))
}

fn old_version(version: i64, newest: i64) -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "old_version",
        format!("Version {version} isn't newer than version {newest}, which is already published."),
        "Start a new run of the release workflow. To go back to an old policy, revert its pull request.",
    )
}

fn version_jump(version: i64, highest: i64) -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "version_jump",
        format!(
            "Version {version} is more than {MAX_VERSION_JUMP} above {highest}, the highest published so far. \
             A release counter doesn't get that far, and the versions up to it would be lost."
        ),
        format!(
            "Set PRECI_VERSION_BASE in the release workflow so that the next version is just above {highest}, then run it again."
        ),
    )
}

/// The newest bundle as it was signed. A suspended device gets it too, and so does a build host.
async fn serve_latest(State(app): State<App>, _: EnrolledCaller) -> Result<Response, ApiError> {
    let row = blocking(&app, |app| newest_row(app.store.as_ref())).await?;
    let row = row.ok_or_else(no_policy)?;
    let env: Envelope = serde_json::from_str(row.text("envelope")?).map_err(anyhow::Error::new)?;
    let etag = format!("\"{}\"", row.int("version")?);
    Ok(([(header::ETAG, etag)], Json(env)).into_response())
}
