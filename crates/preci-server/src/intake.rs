//! Nonces and signed results.
//!
//! Intake checks what it can without asking GitHub: who signed a result, and whether it is the run
//! that the nonce was given out for. What the result says is judged in [`crate::decide`], so a
//! failed or `modified` run is kept and shown.

use anyhow::{Context, Result, bail};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use preci_attest::dsse::{Envelope, VerifyError};
use preci_attest::keys::PublicKey;
use preci_attest::statement::{CONFIG_FORMAT, RunStatement, open_run};
use preci_core::repo_name::RepoName;
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::auth::{DeviceCaller, new_secret};
use crate::bundles::{newest_row, no_policy, read_body, version_row};
use crate::forge::{self, ForgeError};
use crate::http::{ApiError, blocking};
use crate::identity::counting;
use crate::jobs::Job;
use crate::store::Store;
use crate::vals;

const NONCE_SECONDS: i64 = 60 * 60;
/// How long a nonce is kept after it expired, so that a late or repeated result is told why.
const KEEP_NONCES: i64 = 24 * 60 * 60;
/// How many runs a device may start in the time that a nonce lasts.
const MAX_NONCES: i64 = 200;
const DIGEST_CHARS: usize = 1600;

/// Why a submission was not taken in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    BadSignature,
    DeviceInactive,
    UnknownNonce,
    UsedNonce,
    ExpiredNonce,
    WrongRepo,
    WrongCommit,
    WrongDevice,
    /// The policy version is older than the nonce's, or was never published here, or its key was revoked.
    Stale,
    /// Another preci version made this, so its config hash can't be compared.
    OtherFormat,
    ExpiredBundle,
    /// A guard message is filled in. It can quote source code, which stays on the device.
    GuardText,
}

impl Refusal {
    /// What happened, and the next command.
    pub fn message(&self) -> (String, String) {
        let (what, next) = match self {
            Self::BadSignature => (
                "The signature doesn't match this device's key, so the server can't tell who made this result.",
                "preci doctor",
            ),
            Self::DeviceInactive => (
                "This device or another one of yours is suspended, or its login has ended, so its results don't count. Logging in again doesn't end a suspension: ask an admin to run `preci-server admin devices restore` with its id on the server.",
                "preci doctor",
            ),
            Self::UnknownNonce => (
                "This server didn't start this run, so it can't accept the result.",
                "preci verify",
            ),
            Self::UsedNonce => (
                "A result was already sent for this run, and each run counts once.",
                "preci verify",
            ),
            Self::ExpiredNonce => (
                "The result arrived more than 60 minutes after the run was started.",
                "preci verify",
            ),
            Self::WrongRepo => (
                "The result is for another repo than the one this run was started for.",
                "preci verify",
            ),
            Self::WrongCommit => (
                "The result is for another commit than the one this run was started for.",
                "preci verify",
            ),
            Self::WrongDevice => (
                "This run was started by another device, and a device can only send its own runs.",
                "preci verify",
            ),
            Self::Stale => (
                "The run used an older org policy than the server asked for, or one the server doesn't have.",
                "preci verify",
            ),
            Self::OtherFormat => (
                "This result comes from another version of preci than the server's, so the two can't be compared. Update preci. If it is already the newest, ask an admin to update the server.",
                "preci verify",
            ),
            Self::ExpiredBundle => (
                "The org policy that this run used has expired. If there is no newer one, ask an admin to run the release workflow of the policy repo.",
                "preci verify",
            ),
            Self::GuardText => (
                "The result holds guard messages, which can quote source code and must stay on this computer. Nothing was kept. Update preci.",
                "preci verify",
            ),
        };
        (what.into(), next.into())
    }
}

/// A result that passed intake. It may still be a failed or `modified` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    pub id: i64,
    pub device_id: String,
    pub received_at: i64,
    /// Its `bundle_version` was published here, and is no older than the one the nonce named.
    pub statement: RunStatement,
}

/// The last result accepted for a commit. `repo` is any form that [`RepoName::parse`] reads.
pub fn newest_for(app: &App, repo: &str, sha: &str) -> Result<Option<Accepted>> {
    let Some(repo) = RepoName::parse(repo) else {
        bail!("`{repo}` isn't a repo name");
    };
    let rows = app.store.query(
        "SELECT attestations.id, attestations.device_id, attestations.received_at, \
         attestations.envelope, devices.public_key \
         FROM attestations JOIN devices ON devices.id = attestations.device_id \
         WHERE attestations.repo = $1 AND attestations.sha = $2 \
         ORDER BY attestations.id DESC LIMIT 1",
        &vals![repo.to_string(), sha],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let env: Envelope = serde_json::from_str(row.text("envelope")?)?;
    let key = PublicKey::parse(row.text("public_key")?)?;
    Ok(Some(Accepted {
        id: row.int("id")?,
        device_id: row.text("device_id")?.to_string(),
        received_at: row.int("received_at")?,
        statement: open_run(&env, &key).context("a stored result is damaged")?,
    }))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/nonces", post(give_nonce))
        .route("/api/v1/attestations", post(submit))
}

/// The caller's key, or `None` when its results don't count at the moment.
fn active_key(app: &App, device_id: &str) -> Result<Option<PublicKey>> {
    let rows = app.store.query(
        &format!(
            "SELECT public_key FROM devices WHERE id = $1 AND expires_at > $2 AND {}",
            counting("devices")
        ),
        &vals![device_id, app.clock.now()],
    )?;
    rows.first()
        .map(|row| Ok(PublicKey::parse(row.text("public_key")?)?))
        .transpose()
}

#[derive(Deserialize)]
struct NonceRequest {
    repo: String,
    commit: String,
}

#[derive(Serialize)]
struct Nonce {
    nonce: String,
    bundle_version: i64,
    expires_at: i64,
}

async fn give_nonce(
    State(app): State<App>,
    caller: DeviceCaller,
    body: Bytes,
) -> Result<Json<Nonce>, ApiError> {
    let request: NonceRequest = read_body(&body)?;
    let bad = |what: &str| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            format!("{what}."),
            "preci verify",
        )
    };
    let repo = RepoName::parse(&request.repo)
        .ok_or_else(|| bad("The repo isn't a name such as github.com/acme/app"))?;
    let commit = request.commit.to_ascii_lowercase();
    if !is_hex(&commit, &[40, 64]) {
        return Err(bad("The commit isn't a full commit hash"));
    }
    blocking(&app, move |app| {
        if let Err(no) = forge::find(app, &repo) {
            if no.error == ForgeError::Unavailable {
                bail!(no.what);
            }
            let refused =
                ApiError::new(StatusCode::BAD_REQUEST, "wrong_host", no.what, &no.next);
            return Err(refused.into());
        }
        // Told now, so that nobody waits for a run that can't count.
        if active_key(app, &caller.device_id)?.is_none() {
            let (what, next) = Refusal::DeviceInactive.message();
            return Err(ApiError::new(StatusCode::FORBIDDEN, "device_inactive", what, next).into());
        }
        let now = app.clock.now();
        let bundle = newest_row(app.store.as_ref())?.ok_or_else(no_policy)?;
        if bundle.int("expires_at")? <= now {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "bundle_expired",
                "The org policy on this server has expired, so a run wouldn't count.",
                "Ask an admin to run the release workflow of the policy repo.",
            )
            .into());
        }
        let bundle_version = bundle.int("version")?;
        app.store.exec(
            "DELETE FROM nonces WHERE expires_at < $1",
            &vals![now - KEEP_NONCES],
        )?;
        let started = app.store.query(
            "SELECT COUNT(*) AS n FROM nonces WHERE device_id = $1 AND expires_at > $2",
            &vals![&caller.device_id, now],
        )?;
        if started.first().context("a count has one row")?.int("n")? >= MAX_NONCES {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_runs",
                format!("This device started {MAX_NONCES} runs in the last hour, which is the limit."),
                "Wait a few minutes, then run `preci verify` again.",
            )
            .into());
        }
        let nonce = Nonce {
            nonce: new_secret()?,
            bundle_version,
            expires_at: now + NONCE_SECONDS,
        };
        app.store.exec(
            "INSERT INTO nonces (nonce, device_id, repo, sha, bundle_version, created_at, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &vals![
                &nonce.nonce,
                &caller.device_id,
                repo.to_string(),
                &commit,
                bundle_version,
                now,
                nonce.expires_at
            ],
        )?;
        Ok(Json(nonce))
    })
    .await
}

#[derive(Deserialize)]
struct Submission {
    envelope: Envelope,
    digest: String,
}

#[derive(Serialize)]
struct Submitted {
    accepted: bool,
    reason: Option<String>,
    url: Option<String>,
}

async fn submit(
    State(app): State<App>,
    caller: DeviceCaller,
    body: Bytes,
) -> Result<Json<Submitted>, ApiError> {
    let submission: Submission = read_body(&body)?;
    blocking(&app, move |app| {
        let answer = match take_in(app, &caller.device_id, &submission)? {
            Ok(url) => Submitted {
                accepted: true,
                reason: None,
                url,
            },
            Err(refusal) => {
                tracing::info!(device = caller.device_id, ?refusal, "result refused");
                let (what, next) = refusal.message();
                Submitted {
                    accepted: false,
                    reason: Some(format!("{what} Run `{next}`.")),
                    url: None,
                }
            }
        };
        Ok(Json(answer))
    })
    .await
}

/// Checks a submission and keeps it, or says why not. Returns the commit's page on its forge.
fn take_in(
    app: &App,
    device_id: &str,
    submission: &Submission,
) -> Result<std::result::Result<Option<String>, Refusal>> {
    let Some(key) = active_key(app, device_id)? else {
        return Ok(Err(Refusal::DeviceInactive));
    };
    let statement = match open_run(&submission.envelope, &key) {
        Ok(statement) => statement,
        Err(VerifyError::BadSignature | VerifyError::WrongType { .. }) => {
            return Ok(Err(Refusal::BadSignature));
        }
        Err(VerifyError::Format(why)) => {
            tracing::info!(device = device_id, "a result can't be read: {why}");
            return Ok(Err(Refusal::OtherFormat));
        }
    };

    let mut outcome = Err(Refusal::UnknownNonce);
    app.store.tx(&mut |tx| {
        // A refusal is not an error here: that would undo the use of the nonce.
        outcome = match spend_nonce(tx, app.clock.now(), device_id, &statement)? {
            Ok(repo) => {
                keep(app, tx, device_id, &repo, &statement, submission)?;
                Ok(repo)
            }
            Err(refusal) => Err(refusal),
        };
        Ok(())
    })?;
    // Not above: it reads the settings, and the database is taken there.
    Ok(outcome.map(|repo| forge::commit_url(app, &repo, &statement.commit)))
}

/// Uses up the nonce, then checks that it was given out for exactly this run. Whatever the answer,
/// the nonce is gone. Returns the repo it was given out for.
fn spend_nonce(
    tx: &dyn Store,
    now: i64,
    device_id: &str,
    statement: &RunStatement,
) -> Result<std::result::Result<RepoName, Refusal>> {
    let run = &statement.predicate;
    if !is_hex(&run.nonce, &[64]) {
        return Ok(Err(Refusal::UnknownNonce));
    }
    let spent = tx.query(
        "UPDATE nonces SET used_at = $1 WHERE nonce = $2 AND used_at IS NULL \
         RETURNING device_id, repo, sha, bundle_version, expires_at",
        &vals![now, &run.nonce],
    )?;
    let Some(nonce) = spent.first() else {
        let known = tx.query(
            "SELECT nonce FROM nonces WHERE nonce = $1",
            &vals![&run.nonce],
        )?;
        return Ok(Err(if known.is_empty() {
            Refusal::UnknownNonce
        } else {
            Refusal::UsedNonce
        }));
    };

    if nonce.text("device_id")? != device_id || run.device_id != device_id {
        return Ok(Err(Refusal::WrongDevice));
    }
    let repo = RepoName::parse(&statement.repo).filter(|repo| {
        nonce
            .text("repo")
            .is_ok_and(|expected| expected == repo.to_string())
    });
    let Some(repo) = repo else {
        return Ok(Err(Refusal::WrongRepo));
    };
    if nonce.text("sha")? != statement.commit {
        return Ok(Err(Refusal::WrongCommit));
    }
    if nonce.int("expires_at")? <= now {
        return Ok(Err(Refusal::ExpiredNonce));
    }
    // Before the policy checks: a version difference must not look like a wrong policy.
    if run.config_format != CONFIG_FORMAT {
        return Ok(Err(Refusal::OtherFormat));
    }
    // `sign_run` leaves these out, so another program made this.
    if run.guard.iter().any(|flag| !flag.message.is_empty()) {
        return Ok(Err(Refusal::GuardText));
    }
    let used = i64::try_from(run.bundle_version).unwrap_or(i64::MAX);
    if used < nonce.int("bundle_version")? {
        return Ok(Err(Refusal::Stale));
    }
    match version_row(tx, used)? {
        None => Ok(Err(Refusal::Stale)),
        Some(bundle) if bundle.int("expires_at")? <= now => Ok(Err(Refusal::ExpiredBundle)),
        Some(_) => Ok(Ok(repo)),
    }
}

fn keep(
    app: &App,
    tx: &dyn Store,
    device_id: &str,
    repo: &RepoName,
    statement: &RunStatement,
    submission: &Submission,
) -> Result<()> {
    let run = &statement.predicate;
    let now = app.clock.now();
    // Postgres can't store a NUL.
    let clean = |text: &str| text.replace('\0', "");
    let digest: String = clean(&submission.digest)
        .chars()
        .take(DIGEST_CHARS)
        .collect();
    tx.exec(
        "INSERT INTO attestations (repo, sha, device_id, nonce, bundle_version, compliance, result, \
         agent, envelope, digest, received_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        &vals![
            repo.to_string(),
            &statement.commit,
            device_id,
            &run.nonce,
            i64::try_from(run.bundle_version)?,
            word(&run.compliance)?,
            word(&run.result)?,
            run.agent.as_deref().map(clean),
            serde_json::to_string(&submission.envelope)?,
            digest,
            now
        ],
    )?;
    let evaluate = Job::Evaluate {
        repo: repo.to_string(),
        sha: statement.commit.clone(),
    };
    app.jobs.push(tx, evaluate, now)
}

/// The text that a unit variant has in JSON, such as `modified`.
fn word(value: &impl Serialize) -> Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(word) => Ok(word),
        other => bail!("{other} isn't a single word"),
    }
}

fn is_hex(text: &str, lengths: &[usize]) -> bool {
    lengths.contains(&text.len()) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
