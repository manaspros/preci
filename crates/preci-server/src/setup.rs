//! What the setup wizard reads, and how setup ends.

use std::collections::BTreeSet;

use anyhow::Result;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::app::App;
use crate::auth::SetupCaller;
use crate::bundles;
use crate::github::{self, Credentials};
use crate::http::{ApiError, blocking};
use crate::settings;
use crate::store::Store;
use crate::vals;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/setup/status", get(setup_status))
        .route("/api/v1/setup/finish", post(setup_finish))
}

/// What first-run setup has done so far. It is read from the stored data each time, so the wizard
/// goes on where it was after a restart.
struct Setup {
    oidc: bool,
    admin_signed_in: bool,
    github_app: bool,
    bundle_key: bool,
    first_bundle: bool,
}

impl Setup {
    fn read(store: &dyn Store) -> Result<Self> {
        let any = |sql: &str| Ok::<_, anyhow::Error>(!store.query(sql, &[])?.is_empty());
        Ok(Self {
            oidc: settings::get(store, "oidc")?.is_some(),
            // Always through the saved provider: replacing it ends every admin's rights.
            admin_signed_in: any("SELECT id FROM users WHERE admin = 1 LIMIT 1")?,
            github_app: github::app_id(store)?.is_some(),
            bundle_key: any("SELECT public_key FROM bundle_keys WHERE revoked_at IS NULL LIMIT 1")?,
            first_bundle: bundles::newest_row(store)?.is_some(),
        })
    }

    /// What is left to do, in the wizard's order.
    fn missing(&self) -> Vec<&'static str> {
        [
            (self.oidc, "save the sign-in provider"),
            (self.admin_signed_in, "sign in once as the admin"),
            (self.github_app, "register the GitHub App"),
            (self.bundle_key, "add the public key of the policy repo"),
            (self.first_bundle, "publish the first policy"),
        ]
        .into_iter()
        .filter_map(|(done, step)| (!done).then_some(step))
        .collect()
    }
}

/// People who signed in through the saved provider and aren't an admin, with the reason. Without it,
/// the person setting up the server would only see that nothing happened. Those with the admin's
/// address come first: `POST /api/v1/setup/admin` can make them the admin.
fn not_admin(store: &dyn Store) -> Result<Vec<Value>> {
    let Some(provider) = settings::get(store, "oidc")? else {
        return Ok(Vec::new());
    };
    let provider: Value = serde_json::from_str(&provider)?;
    let field = |name: &str| provider[name].as_str().unwrap_or_default();
    let expected = field("admin_email");
    let users = store.query(
        "SELECT issuer, subject, email, name FROM users \
         WHERE admin = 0 AND issuer = $1 AND last_login_at IS NOT NULL \
         ORDER BY last_login_at DESC, id DESC",
        &vals![field("issuer")],
    )?;
    let (mut right, mut other) = (Vec::new(), Vec::new());
    for user in &users {
        let email = user.text("email")?;
        let matches = email.eq_ignore_ascii_case(expected);
        let person = json!({
            "issuer": user.text("issuer")?,
            "subject": user.text("subject")?,
            "email": email,
            "name": user.opt_text("name")?,
            "expected": expected,
            "why": if matches { "not_verified" } else { "other_address" },
        });
        if matches {
            right.push(person);
        } else if other.len() < 3 {
            other.push(person);
        }
    }
    right.append(&mut other);
    Ok(right)
}

/// `GET /api/v1/setup/status`
async fn setup_status(State(app): State<App>, _: SetupCaller) -> Result<Json<Value>, ApiError> {
    blocking(&app, |app| {
        let store = app.store.as_ref();
        let setup = Setup::read(store)?;
        Ok(Json(json!({
            "oidc": setup.oidc,
            "admin_signed_in": setup.admin_signed_in,
            "not_admin": if setup.admin_signed_in { Vec::new() } else { not_admin(store)? },
            "github_app": setup.github_app,
            "bundle_key": setup.bundle_key,
            "first_bundle": setup.first_bundle,
            "repos": seen_repos(store)?.len(),
            "server": app.urls.public,
            "install_url": install_url(app),
        })))
    })
    .await
}

/// `POST /api/v1/setup/finish`: closes setup for good. From then on the setup link and everything
/// it opened are refused.
async fn setup_finish(State(app): State<App>, _: SetupCaller) -> Result<StatusCode, ApiError> {
    blocking(&app, |app| {
        app.store.tx(&mut |tx| {
            // Taking the token's row makes the second of two calls at once wait, and then fail.
            let open = tx.exec("DELETE FROM settings WHERE key = 'setup_token_hash'", &[])?;
            if open == 0 || settings::setup_finished(tx)? {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "setup_finished",
                    "Setup is already finished.",
                    format!("Open {}", app.urls.public),
                )
                .into());
            }
            let missing = Setup::read(tx)?.missing();
            if let Some(first) = missing.first() {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "setup_incomplete",
                    format!(
                        "Setup can't be finished yet. Still to do: {}.",
                        missing.join(", ")
                    ),
                    format!("Next: {first}."),
                )
                .into());
            }
            settings::finish_setup(tx)
        })?;
        tracing::info!("setup is finished; the setup link no longer works");
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Repos that sent a result or had a pull request looked at.
fn seen_repos(store: &dyn Store) -> Result<BTreeSet<String>> {
    let rows = store.query(
        "SELECT repo FROM attestations UNION SELECT repo FROM heads",
        &[],
    )?;
    rows.iter()
        .map(|row| Ok(row.text("repo")?.to_string()))
        .collect()
}

/// GitHub's page for choosing the repos the App works on.
fn install_url(app: &App) -> Option<String> {
    let credentials = Credentials::load(app.store.as_ref()).ok()??;
    Some(format!(
        "{}/apps/{}/installations/new",
        app.urls.github, credentials.slug
    ))
}
