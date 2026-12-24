//! Build hosts and their queue.
//!
//! A job names a repo, a commit and checks, never commands: a host takes those from the signed
//! policy itself.
//!
//! A host holds a job by a lease that its beats extend. When the lease runs out the job goes back to
//! the queue, and after [`MAX_ATTEMPTS`] tries it fails. Only [`HostJobState::Done`] comes with a
//! signed result, and only that can count, so a host that went away never looks like a pass.
//!
//! Nothing runs in the background: whoever asks about jobs first calls [`settle`].

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use preci_attest::dsse::Envelope;
use preci_attest::keys::PublicKey;
use preci_attest::statement::{RunStatement, open_run};
use preci_core::config::Os;
use preci_core::repo_name::RepoName;
use preci_core::report::Failure;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app::App;
use crate::auth::{DeviceCaller, HostCaller, new_secret};
use crate::bundles::read_body;
use crate::evaluate::queue_heads_of;
use crate::http::{ApiError, blocking};
use crate::identity::counting;
use crate::intake::{Accepted, Refusal};
use crate::store::{Row, Store};
use crate::vals;

/// How long a host keeps a job without a beat.
const LEASE_SECONDS: i64 = 60;
/// The first try and two more.
const MAX_ATTEMPTS: i64 = 3;
const MAX_QUEUE_SECONDS: i64 = 24 * 3600;
/// A host asks for work every few seconds, or beats while it works.
const ONLINE_SECONDS: i64 = 60;
/// How long the report of a finished job is kept. It quotes messages of failed tests.
const KEEP_REPORTS: i64 = 30 * 24 * 3600;

const DIGEST_CHARS: usize = 1600;
const MAX_FAILURES: usize = 20;
/// For each text in a failure.
const FAILURE_CHARS: usize = 1000;
const LOG_HINT_CHARS: usize = 300;

const MAX_CHECKS: usize = 100;
const MAX_LABELS: usize = 20;
const MAX_REPOS: usize = 1000;
const NAME_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostJobState {
    Queued,
    Running,
    /// The host reported a signed result, which may be that a check failed.
    Done,
    /// There is no result: no host was free in time, or every host that tried went away.
    Failed,
    Cancelled,
}

/// What a host says about its run besides the signed statement. Nothing here is proof.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostReport {
    pub digest: String,
    pub failures: Vec<Failure>,
    /// Where on the host the full log is. The log itself stays there.
    pub log_hint: String,
}

impl HostReport {
    fn cut(mut self) -> Self {
        cut(&mut self.digest, DIGEST_CHARS);
        cut(&mut self.log_hint, LOG_HINT_CHARS);
        self.failures.truncate(MAX_FAILURES);
        for failure in &mut self.failures {
            cut(&mut failure.check, FAILURE_CHARS);
            cut(&mut failure.message, FAILURE_CHARS);
            cut(&mut failure.fingerprint, FAILURE_CHARS);
            for text in [&mut failure.test_id, &mut failure.file, &mut failure.detail]
                .into_iter()
                .flatten()
            {
                cut(text, FAILURE_CHARS);
            }
        }
        self
    }
}

fn cut(text: &mut String, chars: usize) {
    if let Some((end, _)) = text.char_indices().nth(chars) {
        text.truncate(end);
    }
}

/// A host's result that a submission may use.
///
/// It is proven which host made it, for which repo, commit and checks. What it says isn't judged:
/// it may be a failed run, or one with another config or policy version than the approved one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRun {
    pub device_id: String,
    pub name: String,
    /// Those an admin gave it, as they are now.
    pub labels: Vec<String>,
    pub statement: RunStatement,
}

/// Why a host result in a submission doesn't count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRefusal {
    /// Not signed in the name of a build host, or that host was revoked or suspended.
    NotAHost,
    /// An admin took the repo from the host, or never gave it.
    NotAssigned,
    BadSignature,
    /// No finished job has this result.
    UnknownJob,
    WrongCommit,
    WrongRepo,
    /// Another device asked for it.
    WrongAsker,
    /// An earlier submission used it, or this one has it twice.
    Reused,
}

/// Whether this device is a build host. That is settled when it is enrolled, for good.
pub fn is_host(store: &dyn Store, device_id: &str) -> Result<bool> {
    let rows = store.query(
        "SELECT device_id FROM enroll_tokens WHERE device_id = $1 LIMIT 1",
        &vals![device_id],
    )?;
    Ok(!rows.is_empty())
}

/// The host results in a submission, or the reason why one of them doesn't count.
///
/// Each is then used up by this submission: asking again for the same one gives the same answer, and
/// any other gets [`HostRefusal::Reused`]. The outer error is a problem of the server, so it says
/// nothing about the results: try again later.
pub fn open_host_runs(
    app: &App,
    sub: &Accepted,
) -> Result<std::result::Result<Vec<HostRun>, HostRefusal>> {
    let mut outcome = Ok(Vec::new());
    let done = app.store.tx(&mut |tx| {
        let mut runs = Vec::new();
        let mut jobs = BTreeSet::new();
        for env in &sub.statement.predicate.host_runs {
            let opened = open_host_run(tx, sub, env)?.and_then(|(job, run)| {
                if jobs.insert(job) {
                    Ok(run)
                } else {
                    Err(HostRefusal::Reused)
                }
            });
            match opened {
                Ok(run) => runs.push(run),
                Err(refusal) => {
                    outcome = Err(refusal);
                    // As an error, so that the results before it aren't used up.
                    return Err(Refused.into());
                }
            }
        }
        outcome = Ok(runs);
        Ok(())
    });
    match done {
        Err(error) if !error.is::<Refused>() => Err(error),
        _ => Ok(outcome),
    }
}

/// Undoes a transaction whose answer is a refusal.
#[derive(Debug, thiserror::Error)]
#[error("a host result was refused")]
struct Refused;

fn open_host_run(
    tx: &dyn Store,
    sub: &Accepted,
    env: &Envelope,
) -> Result<std::result::Result<(i64, HostRun), HostRefusal>> {
    let Some(device_id) = claimed_device(env) else {
        return Ok(Err(HostRefusal::BadSignature));
    };
    let Some(host) = trusted_host(tx, &device_id)? else {
        return Ok(Err(HostRefusal::NotAHost));
    };
    let Ok(statement) = open_run(env, &host.key) else {
        return Ok(Err(HostRefusal::BadSignature));
    };
    if statement.predicate.device_id != device_id {
        return Ok(Err(HostRefusal::BadSignature));
    }
    let rows = tx.query(
        "SELECT id, repo, sha, asked_by, envelope FROM host_jobs \
         WHERE nonce = $1 AND host_id = $2 AND state = 'done'",
        &vals![clean(&statement.predicate.nonce), &device_id],
    )?;
    let Some(job) = rows.first() else {
        return Ok(Err(HostRefusal::UnknownJob));
    };
    // What the server checked and stored, not another statement about the same job.
    let stored: Envelope = serde_json::from_str(job.text("envelope")?)?;
    if open_run(&stored, &host.key).ok().as_ref() != Some(&statement) {
        return Ok(Err(HostRefusal::UnknownJob));
    }
    let repo = job.text("repo")?;
    if !is_repo(&sub.statement.repo, repo) {
        return Ok(Err(HostRefusal::WrongRepo));
    }
    if !host.repos.iter().any(|assigned| assigned == repo) {
        return Ok(Err(HostRefusal::NotAssigned));
    }
    if job.text("sha")? != sub.statement.commit {
        return Ok(Err(HostRefusal::WrongCommit));
    }
    if job.text("asked_by")? != sub.device_id {
        return Ok(Err(HostRefusal::WrongAsker));
    }
    let id = job.int("id")?;
    let used = tx.exec(
        "UPDATE host_jobs SET used_by = $1 WHERE id = $2 AND (used_by IS NULL OR used_by = $1)",
        &vals![sub.id, id],
    )?;
    if used == 0 {
        return Ok(Err(HostRefusal::Reused));
    }
    Ok(Ok((
        id,
        HostRun {
            device_id,
            name: host.name,
            labels: host.labels,
            statement,
        },
    )))
}

/// The device an unverified statement claims to be from. Good only for choosing the key to check it
/// with.
fn claimed_device(env: &Envelope) -> Option<String> {
    // DSSE allows both base64 alphabets.
    let payload = env.payload.replace('-', "+").replace('_', "/");
    let bytes = STANDARD_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let statement: Value = serde_json::from_slice(&bytes).ok()?;
    let id = statement.get("predicate")?.get("device_id")?.as_str()?;
    Some(clean(id))
}

/// Postgres refuses a text with a NUL.
fn clean(text: &str) -> String {
    text.replace('\0', "")
}

fn is_repo(name: &str, expected: &str) -> bool {
    RepoName::parse(name).is_some_and(|name| name.to_string() == expected)
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/host-jobs", post(ask))
        .route("/api/v1/host-jobs/{id}", get(read))
        .route("/api/v1/host-jobs/{id}/cancel", post(cancel))
        .route("/api/v1/host-jobs/{id}/beat", post(beat))
        .route("/api/v1/host-jobs/{id}/result", post(result))
        .route("/api/v1/host/claim", post(claim))
}

// ---- hosts ------------------------------------------------------------------

/// A host that an admin gave repos to, and that isn't revoked. It is suspended with whoever enrolled
/// it, see [`counting`].
struct Host {
    name: String,
    key: PublicKey,
    repos: Vec<String>,
    labels: Vec<String>,
}

fn trusted_host(store: &dyn Store, device_id: &str) -> Result<Option<Host>> {
    let rows = store.query(
        &format!(
            "SELECT devices.name, devices.public_key, hosts.repos, hosts.labels FROM hosts \
             JOIN devices ON devices.id = hosts.device_id WHERE devices.id = $1 AND {}",
            counting("devices")
        ),
        &vals![device_id],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    Ok(Some(Host {
        name: row.text("name")?.into(),
        key: PublicKey::parse(row.text("public_key")?)?,
        repos: strings(row, "repos")?,
        labels: strings(row, "labels")?,
    }))
}

fn need_host(app: &App, device_id: &str) -> Result<Host> {
    trusted_host(app.store.as_ref(), device_id)?.ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "host_inactive",
            "This build host has no repos yet, or an admin suspended it.",
            "Ask an admin to run `preci-server admin hosts list` on the server.",
        )
        .into()
    })
}

/// A column that holds a JSON list.
fn strings(row: &Row, column: &str) -> Result<Vec<String>> {
    serde_json::from_str(row.text(column)?).with_context(|| format!("`{column}` is damaged"))
}

fn bad(what: impl std::fmt::Display) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "bad_request",
        format!("{what}."),
        "Correct the request. If the preci CLI sent it, update preci and preci-server to the same version.",
    )
}

/// Refuses an empty, too long or repeated name, and too many of them.
fn check_names(what: &str, names: &[String], most: usize) -> Result<(), ApiError> {
    let good = |name: &String| {
        !name.trim().is_empty()
            && name.chars().count() <= NAME_CHARS
            && !name.chars().any(char::is_control)
    };
    if names.len() > most {
        return Err(bad(format!("There can be at most {most} {what}")));
    }
    if !names.iter().all(good) {
        return Err(bad(format!(
            "The {what} must have 1 to {NAME_CHARS} visible characters each"
        )));
    }
    if names.iter().collect::<BTreeSet<_>>().len() != names.len() {
        return Err(bad(format!("The {what} name one of them twice")));
    }
    Ok(())
}

/// Says which repos a build host works on and which labels it has. An empty list of repos stops
/// the host. `by` is the admin who adds it.
pub fn assign(
    app: &App,
    by: i64,
    device_id: &str,
    repos: &[String],
    labels: &[String],
) -> Result<()> {
    if repos.len() > MAX_REPOS {
        return Err(bad(format!("There can be at most {MAX_REPOS} repos")).into());
    }
    let repos: BTreeSet<String> = repos
        .iter()
        .map(|repo| {
            RepoName::parse(repo)
                .map(|repo| repo.to_string())
                .ok_or_else(|| bad("Each repo needs a name such as github.com/acme/app"))
        })
        .collect::<Result<_, _>>()?;
    check_names("labels", labels, MAX_LABELS)?;
    let store = app.store.as_ref();
    let device_id = clean(device_id);
    let known = store.query(
        "SELECT id FROM devices WHERE id = $1 AND revoked_at IS NULL",
        &vals![&device_id],
    )?;
    if known.is_empty() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "no_such_device",
            "There is no device with this id, or it was revoked.",
            "preci-server admin hosts list",
        )
        .into());
    }
    if !is_host(store, &device_id)? {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "not_a_host",
            "This is a person's device, and it can't be turned into a build host.",
            format!(
                "Run `preci-server admin hosts token`, then `preci login {} --enroll-token <token>` on the build host.",
                app.urls.public
            ),
        )
        .into());
    }
    store.tx(&mut |tx| {
        tx.exec(
            "INSERT INTO hosts (device_id, repos, labels, added_by, created_at) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (device_id) DO UPDATE SET repos = excluded.repos, labels = excluded.labels",
            &vals![
                &device_id,
                serde_json::to_string(&repos)?,
                serde_json::to_string(labels)?,
                by,
                app.clock.now()
            ],
        )?;
        // Results of this host may count now, or no longer.
        queue_heads_of(app, tx, &device_id, app.clock.now())
    })?;
    Ok(())
}

/// One build host, or a machine that was enrolled as one and has no repos yet.
pub struct Listed {
    pub device_id: String,
    pub name: String,
    pub repos: Vec<String>,
    pub labels: Vec<String>,
    pub active: bool,
    pub online: bool,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub running: i64,
    /// Jobs that wait and that this host could take.
    pub queued: usize,
    /// The id and the state of the newest job it took.
    pub last_job: Option<(i64, String)>,
}

pub fn all(app: &App) -> Result<Vec<Listed>> {
    let store = app.store.as_ref();
    let now = app.clock.now();
    settle(store, now)?;
    let waiting = waiting(store)?;
    let query = format!(
        "SELECT devices.id AS device_id, devices.name, \
         CASE WHEN {} THEN 1 ELSE 0 END AS active, hosts.repos, hosts.labels, hosts.os, hosts.arch, \
         hosts.last_seen_at, \
         (SELECT COUNT(*) FROM host_jobs WHERE host_jobs.host_id = devices.id \
          AND host_jobs.state = 'running') AS running \
         FROM devices LEFT JOIN hosts ON hosts.device_id = devices.id \
         WHERE devices.revoked_at IS NULL \
         AND EXISTS (SELECT 1 FROM enroll_tokens WHERE enroll_tokens.device_id = devices.id) \
         ORDER BY devices.name, devices.id",
        counting("devices")
    );
    let rows = store.query(&query, &[])?;
    rows.iter()
        .map(|row| {
            let list = |column: &str| -> Result<Vec<String>> {
                match row.opt_text(column)? {
                    Some(_) => strings(row, column),
                    None => Ok(Vec::new()),
                }
            };
            let (repos, labels) = (list("repos")?, list("labels")?);
            let os = row.opt_text("os")?;
            let seen = row.opt_int("last_seen_at")?;
            let active = row.int("active")? == 1;
            let queued = waiting
                .iter()
                .filter(|job| active && job.fits(&repos, &labels, os))
                .count();
            let last = store.query(
                "SELECT id, state FROM host_jobs WHERE host_id = $1 ORDER BY id DESC LIMIT 1",
                &vals![row.text("device_id")?],
            )?;
            let last_job = last
                .first()
                .map(|job| Ok::<_, anyhow::Error>((job.int("id")?, job.text("state")?.into())))
                .transpose()?;
            Ok(Listed {
                last_job,
                device_id: row.text("device_id")?.into(),
                name: row.text("name")?.into(),
                active,
                online: active && seen.is_some_and(|seen| now - seen <= ONLINE_SECONDS),
                os: os.map(String::from),
                arch: row.opt_text("arch")?.map(String::from),
                running: row.int("running")?,
                queued,
                repos,
                labels,
            })
        })
        .collect()
}

// ---- the queue --------------------------------------------------------------

/// Puts jobs whose host went away back in the queue, or fails them after the last try, and fails
/// jobs that waited too long. Each statement checks again what it changes, so two servers can do
/// this at once.
fn settle(store: &dyn Store, now: i64) -> Result<()> {
    // The time on a lost host doesn't count as waiting.
    store.exec(
        "UPDATE host_jobs SET state = 'queued', queue_until = queue_until + $1 - claimed_at, \
         host_id = NULL, nonce = NULL, claimed_at = NULL, lease_until = NULL \
         WHERE state = 'running' AND lease_until <= $1 AND attempts < $2",
        &vals![now, MAX_ATTEMPTS],
    )?;
    let lost = failure(
        "host_lost",
        format!(
            "The build host stopped answering. The job was tried {MAX_ATTEMPTS} times and has no result."
        ),
        "Ask an admin to look at the build hosts, then push again.",
    );
    store.exec(
        "UPDATE host_jobs SET state = 'failed', error = $1, finished_at = $2 \
         WHERE state = 'running' AND lease_until <= $2 AND attempts >= $3",
        &vals![lost, now, MAX_ATTEMPTS],
    )?;
    let expired = store.query(
        "SELECT id, labels, os FROM host_jobs WHERE state = 'queued' AND queue_until <= $1",
        &vals![now],
    )?;
    for job in &expired {
        let (labels, os) = (strings(job, "labels")?, strings(job, "os")?);
        let mut wanted = String::from("No build host");
        if !labels.is_empty() {
            wanted += &format!(" with labels [{}]", labels.join(", "));
        }
        if !os.is_empty() {
            wanted += &format!(" on {}", os.join(" or "));
        }
        let error = failure(
            "no_host",
            format!("{wanted} was free in time, so the job has no result."),
            "Ask an admin to start a build host for this repo, then push again.",
        );
        store.exec(
            "UPDATE host_jobs SET state = 'failed', error = $1, finished_at = $2 \
             WHERE id = $3 AND state = 'queued' AND queue_until <= $2",
            &vals![error, now, job.int("id")?],
        )?;
    }
    Ok(())
}

/// Why a job has no result, in the form of an error answer.
fn failure(code: &str, message: String, next: &str) -> String {
    json!({"error": code, "message": message, "next": next}).to_string()
}

struct Waiting {
    id: i64,
    repo: String,
    labels: Vec<String>,
    os: Vec<String>,
}

impl Waiting {
    /// `os` is `None` for a host that never asked for work.
    fn fits(&self, repos: &[String], labels: &[String], os: Option<&str>) -> bool {
        repos.contains(&self.repo)
            && self.labels.iter().all(|label| labels.contains(label))
            && (self.os.is_empty()
                || os.is_some_and(|os| self.os.iter().any(|wanted| wanted == os)))
    }
}

/// The queue, oldest first. Labels are compared here because SQLite and Postgres have no common way
/// to look into a JSON list.
fn waiting(store: &dyn Store) -> Result<Vec<Waiting>> {
    store
        .query(
            "SELECT id, repo, labels, os FROM host_jobs WHERE state = 'queued' ORDER BY id",
            &[],
        )?
        .iter()
        .map(|row| {
            Ok(Waiting {
                id: row.int("id")?,
                repo: row.text("repo")?.to_string(),
                labels: strings(row, "labels")?,
                os: strings(row, "os")?,
            })
        })
        .collect()
}

// ---- for the device that asks -----------------------------------------------

#[derive(Deserialize)]
struct Ask {
    repo: String,
    commit: String,
    checks: Vec<String>,
    labels: Vec<String>,
    /// Empty: any.
    os: Vec<Os>,
    queue_seconds: i64,
}

/// `POST /api/v1/host-jobs`
async fn ask(
    State(app): State<App>,
    caller: DeviceCaller,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ask: Ask = read_body(&body)?;
    let repo = RepoName::parse(&ask.repo)
        .ok_or_else(|| bad("The repo isn't a name such as github.com/acme/app"))?;
    let commit = ask.commit.to_ascii_lowercase();
    if ![40, 64].contains(&commit.len()) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad("The commit isn't a full commit hash"));
    }
    if ask.checks.is_empty() {
        return Err(bad("At least one check must be named"));
    }
    check_names("checks", &ask.checks, MAX_CHECKS)?;
    check_names("labels", &ask.labels, MAX_LABELS)?;
    if ask.os.len() > MAX_LABELS {
        return Err(bad("There are too many operating systems"));
    }
    if !(1..=MAX_QUEUE_SECONDS).contains(&ask.queue_seconds) {
        return Err(bad(format!(
            "queue_seconds must be between 1 and {MAX_QUEUE_SECONDS}"
        )));
    }
    blocking(&app, move |app| {
        let now = app.clock.now();
        let rows = app.store.query(
            &format!(
                "INSERT INTO host_jobs (repo, sha, checks, labels, os, asked_by, created_at, queue_until) \
                 SELECT $1, $2, $3, $4, $5, id, $6, $7 FROM devices \
                 WHERE id = $8 AND {} RETURNING id",
                counting("devices")
            ),
            &vals![
                repo.to_string(),
                &commit,
                serde_json::to_string(&ask.checks)?,
                serde_json::to_string(&ask.labels)?,
                serde_json::to_string(&ask.os)?,
                now,
                now + ask.queue_seconds,
                &caller.device_id
            ],
        )?;
        let Some(row) = rows.first() else {
            let (what, next) = Refusal::DeviceInactive.message();
            return Err(ApiError::new(StatusCode::FORBIDDEN, "device_inactive", what, next).into());
        };
        Ok(Json(json!({"id": row.int("id")?})))
    })
    .await
}

/// The same answer for a job that doesn't exist and for someone else's.
fn no_such_job() -> anyhow::Error {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "no_such_job",
        "This device didn't ask for a job with this number.",
        "preci run",
    )
    .into()
}

/// Deletes the reports of jobs that finished long ago. The signed results stay: decisions use them.
pub(crate) fn forget_reports(store: &dyn Store, now: i64) -> Result<()> {
    store.exec(
        "UPDATE host_jobs SET report = NULL WHERE report IS NOT NULL AND finished_at <= $1",
        &vals![now - KEEP_REPORTS],
    )?;
    Ok(())
}

/// `GET /api/v1/host-jobs/{id}`. `result` is `{envelope, report}` when the job is done and
/// `{error, message, next}` when it failed.
async fn read(
    State(app): State<App>,
    caller: DeviceCaller,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    blocking(&app, move |app| {
        let store = app.store.as_ref();
        settle(store, app.clock.now())?;
        let rows = store.query(
            "SELECT host_jobs.state, host_jobs.envelope, host_jobs.report, host_jobs.error, \
             devices.name FROM host_jobs LEFT JOIN devices ON devices.id = host_jobs.host_id \
             WHERE host_jobs.id = $1 AND host_jobs.asked_by = $2",
            &vals![id, &caller.device_id],
        )?;
        let row = rows.first().ok_or_else(no_such_job)?;
        let state: HostJobState = serde_json::from_value(row.text("state")?.into())?;
        let parsed =
            |column: &str| -> Result<Value> { Ok(serde_json::from_str(row.text(column)?)?) };
        let result = match state {
            HostJobState::Done => {
                let report = match row.opt_text("report")? {
                    Some(report) => serde_json::from_str(report)?,
                    None => serde_json::to_value(HostReport::default())?,
                };
                json!({"envelope": parsed("envelope")?, "report": report})
            }
            HostJobState::Failed => parsed("error")?,
            HostJobState::Queued | HostJobState::Running | HostJobState::Cancelled => Value::Null,
        };
        Ok(Json(json!({
            "state": state,
            "host": row.opt_text("name")?,
            "result": result,
        })))
    })
    .await
}

/// `POST /api/v1/host-jobs/{id}/cancel`. A job that already ended stays as it is.
async fn cancel(
    State(app): State<App>,
    caller: DeviceCaller,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    blocking(&app, move |app| {
        // Keeps `host_id`, so that the host's next beat is told.
        let cancelled = app.store.exec(
            "UPDATE host_jobs SET state = 'cancelled', finished_at = $1 \
             WHERE id = $2 AND asked_by = $3 AND state IN ('queued', 'running')",
            &vals![app.clock.now(), id, &caller.device_id],
        )?;
        if cancelled == 0 {
            let known = app.store.query(
                "SELECT id FROM host_jobs WHERE id = $1 AND asked_by = $2",
                &vals![id, &caller.device_id],
            )?;
            if known.is_empty() {
                return Err(no_such_job());
            }
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// ---- for hosts --------------------------------------------------------------

#[derive(Deserialize)]
struct Machine {
    os: Os,
    arch: String,
}

/// `POST /api/v1/host/claim`
async fn claim(
    State(app): State<App>,
    caller: HostCaller,
    body: Bytes,
) -> Result<Response, ApiError> {
    let machine: Machine = read_body(&body)?;
    check_names("arch", std::slice::from_ref(&machine.arch), 1)?;
    blocking(&app, move |app| {
        let store = app.store.as_ref();
        let now = app.clock.now();
        let host = need_host(app, &caller.device_id)?;
        let os = serde_json::to_value(machine.os)?;
        let os = os.as_str().context("an OS is one word")?;
        store.exec(
            "UPDATE hosts SET os = $1, arch = $2, last_seen_at = $3 WHERE device_id = $4",
            &vals![os, &machine.arch, now, &caller.device_id],
        )?;
        settle(store, now)?;
        for job in waiting(store)? {
            if !job.fits(&host.repos, &host.labels, Some(os)) {
                continue;
            }
            // The state is checked again here, in one statement: of two hosts, or two servers, only
            // one gets the row.
            let rows = store.query(
                "UPDATE host_jobs SET state = 'running', host_id = $1, nonce = $2, claimed_at = $3, \
                 lease_until = $4, attempts = attempts + 1 \
                 WHERE id = $5 AND state = 'queued' AND queue_until > $3 \
                 RETURNING id, repo, sha, checks, nonce, lease_until",
                &vals![
                    &caller.device_id,
                    new_secret()?,
                    now,
                    now + LEASE_SECONDS,
                    job.id
                ],
            )?;
            if let Some(row) = rows.first() {
                return Ok(Json(json!({
                    "id": row.int("id")?,
                    "repo": row.text("repo")?,
                    "commit": row.text("sha")?,
                    "checks": strings(row, "checks")?,
                    "nonce": row.text("nonce")?,
                    "lease_until": row.int("lease_until")?,
                }))
                .into_response());
            }
        }
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}

/// The same answer whether the job was lost, given to another host, or never existed.
fn not_your_job() -> anyhow::Error {
    ApiError::new(
        StatusCode::CONFLICT,
        "not_your_job",
        "This host doesn't have this job, or not any more: its lease ran out, it ended, or its repo was taken away.",
        "Stop working on it and ask for the next job.",
    )
    .into()
}

/// The job, if this host has it now and may still work for its repo.
fn held(store: &dyn Store, host: &Host, device_id: &str, id: i64) -> Result<Option<Row>> {
    let rows = store.query(
        "SELECT repo, sha, checks, os, nonce FROM host_jobs \
         WHERE id = $1 AND host_id = $2 AND state = 'running'",
        &vals![id, device_id],
    )?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let repo = row.text("repo")?;
    Ok(host.repos.iter().any(|mine| mine == repo).then_some(row))
}

/// `POST /api/v1/host-jobs/{id}/beat`
async fn beat(
    State(app): State<App>,
    caller: HostCaller,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    blocking(&app, move |app| {
        let store = app.store.as_ref();
        let now = app.clock.now();
        let host = need_host(app, &caller.device_id)?;
        settle(store, now)?;
        store.exec(
            "UPDATE hosts SET last_seen_at = $1 WHERE device_id = $2",
            &vals![now, &caller.device_id],
        )?;
        if let Some(job) = held(store, &host, &caller.device_id, id)? {
            let kept = store.exec(
                "UPDATE host_jobs SET lease_until = $1 \
                 WHERE id = $2 AND state = 'running' AND nonce = $3",
                &vals![now + LEASE_SECONDS, id, job.text("nonce")?],
            )?;
            if kept == 1 {
                return Ok(Json(json!({"cancelled": false})));
            }
        }
        let cancelled = store.query(
            "SELECT id FROM host_jobs WHERE id = $1 AND host_id = $2 AND state = 'cancelled'",
            &vals![id, &caller.device_id],
        )?;
        if cancelled.is_empty() {
            return Err(not_your_job());
        }
        Ok(Json(json!({"cancelled": true})))
    })
    .await
}

#[derive(Deserialize)]
struct Outcome {
    envelope: Envelope,
    report: HostReport,
}

/// `POST /api/v1/host-jobs/{id}/result`
async fn result(
    State(app): State<App>,
    caller: HostCaller,
    Path(id): Path<i64>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let Outcome { envelope, report } = read_body(&body)?;
    let report = report.cut();
    blocking(&app, move |app| {
        let store = app.store.as_ref();
        let now = app.clock.now();
        let host = need_host(app, &caller.device_id)?;
        settle(store, now)?;
        let envelope_text = serde_json::to_string(&envelope)?;
        let Some(job) = held(store, &host, &caller.device_id, id)? else {
            // The host may not have heard the answer to its first try.
            let same = store.query(
                "SELECT id FROM host_jobs \
                 WHERE id = $1 AND host_id = $2 AND state = 'done' AND envelope = $3",
                &vals![id, &caller.device_id, &envelope_text],
            )?;
            if same.is_empty() {
                return Err(not_your_job());
            }
            return Ok(StatusCode::NO_CONTENT);
        };
        if let Err(what) = check_result(&job, &host.key, &caller.device_id, &envelope)? {
            tracing::info!(
                host = caller.device_id,
                job = id,
                "host result refused: {what}"
            );
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "result_mismatch",
                format!("The result doesn't belong to this job: {what}."),
                format!(
                    "Update preci on the build host, then run `preci host run {}` again.",
                    app.urls.public
                ),
            )
            .into());
        }
        let stored = store.exec(
            "UPDATE host_jobs SET state = 'done', envelope = $1, report = $2, finished_at = $3 \
             WHERE id = $4 AND state = 'running' AND nonce = $5 AND lease_until > $3",
            &vals![
                envelope_text,
                serde_json::to_string(&report)?,
                now,
                id,
                job.text("nonce")?
            ],
        )?;
        if stored == 0 {
            return Err(not_your_job());
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Whether the envelope is this host's answer to exactly this job, or what is wrong with it.
fn check_result(
    job: &Row,
    key: &PublicKey,
    device_id: &str,
    envelope: &Envelope,
) -> Result<std::result::Result<(), &'static str>> {
    let Ok(statement) = open_run(envelope, key) else {
        return Ok(Err("the signature or the format is wrong"));
    };
    let run = &statement.predicate;
    let mut reported: Vec<&str> = run.checks.iter().map(|check| check.name.as_str()).collect();
    reported.sort_unstable();
    let mut asked = strings(job, "checks")?;
    asked.sort_unstable();
    let os: Vec<Os> = serde_json::from_str(job.text("os")?)?;
    Ok(if run.device_id != device_id {
        Err("it names another device")
    } else if run.nonce != job.text("nonce")? {
        Err("it has another nonce")
    } else if !is_repo(&statement.repo, job.text("repo")?) {
        Err("it is about another repo")
    } else if statement.commit != job.text("sha")? {
        Err("it is about another commit")
    } else if reported != asked {
        Err("it has other checks than the job")
    } else if !os.is_empty() && !os.contains(&run.platform.os) {
        Err("it ran on another operating system than the job asks for")
    } else if !run.host_runs.is_empty() {
        Err("it contains results of other hosts")
    } else {
        Ok(())
    })
}
