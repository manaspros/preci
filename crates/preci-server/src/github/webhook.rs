//! Incoming webhooks. The signature is checked on the raw bytes, before anything reads them.
//!
//! An event says only which commit to look at again; the facts are then read from the API. The one
//! exception is who applied a label, which the API doesn't tell later.
//! The delivery id and the event name aren't covered by the signature, so nothing may rest on them.

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use preci_core::repo_name::RepoName;
use serde_json::Value;
use sha2::Sha256;

use super::app_auth::webhook_secret;
use crate::http::{ApiError, blocking};
use crate::jobs::Job;
use crate::{App, vals};

/// How long the id of a handled delivery is remembered.
const KEEP_SECONDS: i64 = 30 * 24 * 3600;

/// Whether `header` (`sha256=<hex>`) is the signature of `body`. Compares in constant time.
pub fn verify_signature(secret: &str, body: &[u8], header: &str) -> bool {
    let Some(expected) = header
        .strip_prefix("sha256=")
        .and_then(|digest| hex::decode(digest).ok())
    else {
        return false;
    };
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes keys of any length");
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

/// `POST /webhooks/github`: check, store, answer. GitHub waits 10 seconds at most, so the work is a job.
pub(super) async fn receive(
    State(app): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let header = |name: &str| {
        let value = headers.get(name)?.to_str().ok()?;
        (!value.is_empty()).then(|| value.to_string())
    };
    let signature = header("x-hub-signature-256").unwrap_or_default();
    let (delivery, event) = (header("x-github-delivery"), header("x-github-event"));
    blocking(&app, move |app| {
        let secret = webhook_secret(app.store.as_ref())?.filter(|secret| !secret.is_empty());
        if !secret.is_some_and(|secret| verify_signature(&secret, &body, &signature)) {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "bad_signature",
                "This webhook isn't signed with the GitHub App's webhook secret.",
                "Check that the webhook secret in the GitHub App's settings is the one from setup.",
            )
            .into());
        }
        let unreadable = |what: &str| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "bad_webhook",
                format!("This webhook has no {what}."),
                "Set the GitHub App's webhook content type to application/json.",
            )
        };
        let delivery = delivery.ok_or_else(|| unreadable("X-GitHub-Delivery header"))?;
        let event = event.ok_or_else(|| unreadable("X-GitHub-Event header"))?;
        let payload = std::str::from_utf8(&body).map_err(|_| unreadable("readable text"))?;
        store(app, &delivery, &event, payload)?;
        Ok(StatusCode::ACCEPTED)
    })
    .await
}

fn store(app: &App, delivery: &str, event: &str, payload: &str) -> Result<()> {
    let now = app.clock.now();
    app.store.tx(&mut |tx| {
        tx.exec(
            "INSERT INTO deliveries (id, event, payload, received_at) VALUES ($1, $2, $3, $4) \
             ON CONFLICT DO NOTHING",
            &vals![delivery, event, payload, now],
        )?;
        // GitHub sends a redelivery under the same id. It runs again only if the first one never
        // finished.
        let unfinished = tx.query(
            "SELECT id FROM deliveries WHERE id = $1 AND handled_at IS NULL",
            &vals![delivery],
        )?;
        if unfinished.is_empty() {
            return Ok(());
        }
        let job = Job::Webhook {
            delivery: delivery.into(),
        };
        app.jobs.push(tx, job, now)
    })
}

/// Handles one stored delivery: queues the commit it is about, and records who applied a label.
pub fn handle_delivery(app: &App, delivery: &str) -> Result<()> {
    let rows = app.store.query(
        "SELECT event, payload, handled_at FROM deliveries WHERE id = $1",
        &vals![delivery],
    )?;
    let row = rows.first().context("the webhook delivery is gone")?;
    if row.opt_int("handled_at")?.is_some() {
        return Ok(());
    }
    let payload: Value =
        serde_json::from_str(row.text("payload")?).context("the webhook isn't JSON")?;
    let sha = commit(row.text("event")?, &payload)?;
    let repo = match &sha {
        // The same spelling as in submissions, `github.com/owner/name`.
        Some(_) => RepoName::parse(field(&payload, "/repository/html_url")?)
            .context("the webhook's repo has no usable name")?
            .to_string(),
        None => String::new(),
    };
    let label = label(row.text("event")?, &payload)?;
    let now = app.clock.now();
    app.store.tx(&mut |tx| {
        if let (Some(sha), Some(label)) = (&sha, &label) {
            tx.exec(
                "INSERT INTO overrides (repo, pr, head_sha, login, label, created_at) \
                 VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
                &vals![&repo, label.pr, sha, label.login, label.name, now],
            )?;
        }
        if let Some(sha) = &sha {
            let job = Job::Evaluate {
                repo: repo.clone(),
                sha: sha.clone(),
            };
            app.jobs.push(tx, job, now)?;
        }
        // The payload has PR texts in it, and nothing reads it again.
        tx.exec(
            "UPDATE deliveries SET handled_at = $1, payload = '' WHERE id = $2",
            &vals![now, delivery],
        )?;
        tx.exec(
            "DELETE FROM deliveries WHERE handled_at < $1",
            &vals![now - KEEP_SECONDS],
        )?;
        Ok(())
    })
}

fn field<'a>(payload: &'a Value, at: &str) -> Result<&'a str> {
    payload
        .pointer(at)
        .and_then(Value::as_str)
        .with_context(|| format!("the webhook has no `{at}`"))
}

/// The commit to evaluate because of this event, if any.
fn commit(event: &str, payload: &Value) -> Result<Option<String>> {
    let action = payload["action"].as_str().unwrap_or_default();
    let at = match (event, action) {
        (
            "pull_request",
            "opened" | "reopened" | "synchronize" | "edited" | "ready_for_review" | "labeled"
            | "unlabeled" | "closed",
        )
        | ("pull_request_review", _) => "/pull_request/head/sha",
        ("workflow_run", "completed") => "/workflow_run/head_sha",
        ("push", _) => {
            let branch = field(payload, "/ref")?.starts_with("refs/heads/");
            if !branch || payload["deleted"] == true {
                return Ok(None);
            }
            "/after"
        }
        _ => return Ok(None),
    };
    field(payload, at).map(|sha| Some(sha.to_string()))
}

struct Label<'a> {
    pr: i64,
    login: &'a str,
    name: &'a str,
}

fn label<'a>(event: &str, payload: &'a Value) -> Result<Option<Label<'a>>> {
    if event != "pull_request" || payload["action"] != "labeled" {
        return Ok(None);
    }
    Ok(Some(Label {
        pr: payload["number"]
            .as_i64()
            .context("the webhook has no PR number")?,
        login: field(payload, "/sender/login")?,
        name: field(payload, "/label/name")?,
    }))
}
