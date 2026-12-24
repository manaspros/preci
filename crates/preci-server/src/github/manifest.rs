//! Registering the App from a manifest, during first-run setup.
//!
//! The person's browser posts the manifest to GitHub, GitHub sends it back here with a code, and we
//! trade the code for the App's key and webhook secret.
//! <https://docs.github.com/en/apps/sharing-github-apps/registering-a-github-app-from-a-manifest>

use anyhow::Result;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Redirect;
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use super::api::{Auth, Http, text, whole};
use super::{Credentials, GithubError};
use crate::App;
use crate::auth::{SetupStep, hash_secret, new_secret};
use crate::http::{ApiError, blocking};
use crate::identity::may_go_on;
use crate::settings;
use crate::store::Store;
use crate::vals;

/// `<expiry>:<hash of the state>`. A newer one replaces it.
const STATE: &str = "github_app_state";
/// GitHub gives the whole flow an hour.
const STATE_SECONDS: i64 = 3600;
/// Marks a state that the setup link asked for.
const BY_SETUP: &str = "setup";
/// GitHub's limit for an App's name.
const MAX_NAME: usize = 34;

#[derive(Deserialize)]
pub(super) struct Start {
    /// The GitHub organization that will own the App. Without it, the person does.
    org: Option<String>,
}

/// `GET /api/v1/setup/github-app`: what the setup page posts to `register_url?state=<state>`.
pub(super) async fn start(
    step: SetupStep,
    State(app): State<App>,
    Query(start): Query<Start>,
) -> Result<Json<Value>, ApiError> {
    let owner = match start.org.as_deref().filter(|org| !org.is_empty()) {
        None => String::new(),
        Some(org) if org.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') => {
            format!("/organizations/{org}")
        }
        Some(_) => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "bad_org",
                "That isn't the name of a GitHub organization.",
                "Use the name from the organization's address, such as acme in github.com/acme.",
            ));
        }
    };
    let answer = blocking(&app, move |app| {
        may_go_on(app.store.as_ref(), step)?;
        let state = new_secret()?;
        let expiry = app.clock.now() + STATE_SECONDS;
        let by = match step.admin {
            None => BY_SETUP,
            Some(_) => "admin",
        };
        settings::set(
            app.store.as_ref(),
            STATE,
            &format!("{expiry}:{}:{by}", hash_secret(&state)),
        )?;
        Ok(json!({
            "manifest": manifest(&app.urls.public),
            "state": state,
            "register_url": format!("{}{owner}/settings/apps/new", app.urls.github),
        }))
    })
    .await?;
    Ok(Json(answer))
}

fn manifest(public: &str) -> Value {
    let host = public.split("://").nth(1).unwrap_or(public);
    // Names are unique on GitHub. The person can change it before registering.
    let name: String = format!("preci {host}").chars().take(MAX_NAME).collect();
    json!({
        "name": name.trim_end(),
        "url": public,
        "description": "Posts preci/verified for results that people's own machines have signed.",
        "public": false,
        "redirect_url": format!("{public}/setup/github-app/callback"),
        "hook_attributes": {"url": format!("{public}/webhooks/github"), "active": true},
        "default_permissions": {
            "actions": "write",
            "checks": "write",
            "contents": "read",
            "members": "read",
            "metadata": "read",
            "pull_requests": "read",
            // GitHub lets a ruleset pin only Apps that have this.
            "statuses": "write",
        },
        "default_events": ["pull_request", "pull_request_review", "push", "workflow_run"],
    })
}

#[derive(Deserialize)]
pub(super) struct Returned {
    code: String,
    state: String,
}

/// `GET /setup/github-app/callback`. The state proves that this setup started the registration.
pub(super) async fn callback(
    State(app): State<App>,
    Query(returned): Query<Returned>,
) -> Result<Redirect, ApiError> {
    blocking(&app, move |app| {
        let now = app.clock.now();
        open_state(app.store.as_ref(), now, &returned.state)?;
        let credentials = exchange(app, &returned.code)?;
        app.store.tx(&mut |tx| {
            // An admin may have signed in while GitHub answered.
            let stored = open_state(tx, now, &returned.state)?;
            // Two callbacks at once: the first one wins.
            let used = tx.exec(
                "DELETE FROM settings WHERE key = $1 AND value = $2",
                &vals![STATE, &stored],
            )?;
            if used == 0 {
                return Err(stale().into());
            }
            credentials.save(tx)
        })?;
        Ok(Redirect::to(&format!("{}/setup", app.urls.public)))
    })
    .await
}

fn stale() -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "wrong_state",
        "This link from GitHub doesn't belong to a running setup, or it is older than an hour.",
        "Go back to the setup page and register the GitHub App again.",
    )
}

/// The stored value, if `state` is the one it was made for.
fn open_state(store: &dyn Store, now: i64, state: &str) -> Result<String> {
    if settings::setup_finished(store)? {
        return Err(stale().into());
    }
    let stored = settings::get(store, STATE)?.ok_or_else(stale)?;
    let (expiry, rest) = stored.split_once(':').ok_or_else(stale)?;
    let (hash, by) = rest.split_once(':').ok_or_else(stale)?;
    let expired = expiry.parse::<i64>().map_or(true, |at| at <= now);
    let same = bool::from(hash.as_bytes().ct_eq(hash_secret(state).as_bytes()));
    if expired || !same {
        return Err(stale().into());
    }
    if by == BY_SETUP {
        // An admin may have signed in since.
        may_go_on(store, SetupStep { admin: None })?;
    }
    Ok(stored)
}

/// Trades the one-use code for the App's credentials.
fn exchange(app: &App, code: &str) -> Result<Credentials> {
    let http = Http::new(app)?;
    let read = || -> super::Result<Credentials> {
        let url = http.url(&["app-manifests", code, "conversions"])?;
        let made = http.write(Auth::None, "POST", url, &json!({}))?.json()?;
        Ok(Credentials {
            app_id: whole(&made, "/id")?,
            client_id: text(&made, "/client_id")?,
            slug: text(&made, "/slug")?,
            private_key: text(&made, "/pem")?,
            // Null for an App without a webhook; saving refuses that.
            webhook_secret: text(&made, "/webhook_secret").unwrap_or_default(),
        })
    };
    read().map_err(|error| {
        let message = match error {
            GithubError::NotFound => "GitHub doesn't know this code, or it was used before.".into(),
            error => format!("GitHub didn't hand over the App's key: {error}."),
        };
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "github_refused",
            message,
            "Go back to the setup page and register the GitHub App again.",
        )
        .into()
    })
}
