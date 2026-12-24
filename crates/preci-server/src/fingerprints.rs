//! Test fingerprints shared between devices.
//!
//! Only the fingerprint (a hash), the commit and pass or fail are kept. A fingerprint is flaky in a
//! repo when it both passed and failed at one commit within 30 days, on two devices. What one device
//! says alone counts for itself only. Revoked devices and those of a suspended person don't
//! count.

use std::collections::HashMap;

use anyhow::Result;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use preci_core::repo_name::RepoName;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::App;
use crate::auth::DeviceCaller;
use crate::bundles::read_body;
use crate::http::{ApiError, blocking};
use crate::identity::counting;
use crate::vals;

/// The most results one report may hold.
const MAX_SEEN: usize = 1000;

/// How long a result counts. Tests get fixed.
const FLAKY_SECONDS: i64 = 30 * 24 * 3600;

pub fn routes() -> Router<App> {
    Router::new().route("/api/v1/fingerprints", get(flaky).post(report))
}

#[derive(Deserialize)]
struct Report {
    repo: String,
    seen: Vec<Seen>,
}

#[derive(Deserialize)]
struct Seen {
    fingerprint: String,
    commit: String,
    passed: bool,
}

async fn report(
    State(app): State<App>,
    caller: DeviceCaller,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let report: Report = read_body(&body)?;
    let repo = repo_name(&report.repo)?;
    if report.seen.len() > MAX_SEEN {
        return Err(bad("There are too many results in one report"));
    }
    // Only hashes are taken, so that no test name or message can end up here.
    let is_hex = |text: &str, lengths: &[usize]| {
        lengths.contains(&text.len())
            && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    if !report
        .seen
        .iter()
        .all(|seen| is_hex(&seen.fingerprint, &[16]) && is_hex(&seen.commit, &[40, 64]))
    {
        return Err(bad("A result isn't a fingerprint and a full commit hash"));
    }
    blocking(&app, move |app| {
        let now = app.clock.now();
        app.store.tx(&mut |tx| {
            for seen in &report.seen {
                tx.exec(
                    "INSERT INTO fingerprints (repo, fingerprint, sha, device_id, passed, seen_at) \
                     VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
                    &vals![
                        &repo,
                        &seen.fingerprint,
                        &seen.commit,
                        &caller.device_id,
                        seen.passed,
                        now
                    ],
                )?;
            }
            Ok(())
        })?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn flaky(
    State(app): State<App>,
    caller: DeviceCaller,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let repo = repo_name(query.get("repo").map_or("", String::as_str))?;
    blocking(&app, move |app| {
        let query = format!(
            "SELECT DISTINCT f.fingerprint AS fingerprint FROM fingerprints AS f \
             JOIN devices AS fd ON fd.id = f.device_id AND {} \
             JOIN fingerprints AS p ON p.repo = f.repo AND p.fingerprint = f.fingerprint \
             AND p.sha = f.sha AND p.passed = 1 \
             JOIN devices AS pd ON pd.id = p.device_id AND {} \
             WHERE f.repo = $1 AND f.passed = 0 AND f.seen_at > $2 AND p.seen_at > $2 \
             AND (f.device_id <> p.device_id OR f.device_id = $3) ORDER BY fingerprint",
            counting("fd"),
            counting("pd")
        );
        let rows = app.store.query(
            &query,
            &vals![&repo, app.clock.now() - FLAKY_SECONDS, &caller.device_id],
        )?;
        let found = rows
            .iter()
            .map(|row| row.text("fingerprint"))
            .collect::<Result<Vec<_>>>()?;
        Ok(Json(json!({ "fingerprints": found })))
    })
    .await
}

fn repo_name(text: &str) -> Result<String, ApiError> {
    RepoName::parse(text)
        .map(|repo| repo.to_string())
        .ok_or_else(|| bad("The repo isn't a name such as github.com/acme/app"))
}

fn bad(what: &str) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "bad_request",
        format!("{what}."),
        "preci doctor",
    )
}
