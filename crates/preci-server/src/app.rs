//! The server's shared state and its router.

use std::sync::Arc;

use anyhow::Result;
use axum::Router;
use axum::routing::get;

use crate::clock::Clock;
use crate::jobs::Jobs;
use crate::settings::Urls;
use crate::store::Store;
use crate::{
    bundles, dispatch, fingerprints, github, http, identity, intake, overrides, savings, setup, ui,
};
use crate::{forge, hosts, llm_proxy, scim};

#[derive(Clone)]
pub struct App {
    pub store: Arc<dyn Store>,
    pub clock: Arc<dyn Clock>,
    pub urls: Urls,
    pub jobs: Jobs,
    pub(crate) sign_in: Arc<identity::SignIn>,
    pub(crate) forge_cache: Arc<github::Cache>,
}

/// A pull request, as much of it as decisions need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub author: String,
    pub head_sha: String,
    pub head_ref: String,
    pub base_ref: String,
    pub from_fork: bool,
    /// The fork was deleted, or this server may not read it.
    pub fork_hidden: bool,
}

impl App {
    /// The state on an opened database. Jobs that an earlier server left running are queued again.
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, urls: Urls) -> Result<Self> {
        // ureq and openidconnect need one chosen for the process. An error means it already is.
        let _ = crate::crypto_provider().install_default();
        let app = Self::beside(store, clock, urls);
        app.jobs.recover(app.store.as_ref())?;
        Ok(app)
    }

    /// The same next to a running server, for the admin commands: its running jobs are left alone.
    pub fn beside(store: Arc<dyn Store>, clock: Arc<dyn Clock>, urls: Urls) -> Self {
        let _ = crate::crypto_provider().install_default();
        Self {
            store,
            jobs: Jobs::new(clock.clone()),
            clock,
            urls,
            sign_in: Arc::default(),
            forge_cache: Arc::default(),
        }
    }
}

/// Every route. Each one is also in `schemas/api.openapi.yaml`.
pub fn routes() -> Router<App> {
    limited_routes().merge(llm_proxy::forward_routes())
}

/// Every route that the shared body limit applies to.
fn limited_routes() -> Router<App> {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(identity::routes())
        .merge(github::routes())
        .merge(bundles::routes())
        .merge(intake::routes())
        .merge(dispatch::routes())
        .merge(overrides::routes())
        .merge(fingerprints::routes())
        .merge(savings::routes())
        .merge(setup::routes())
        .merge(ui::routes())
        .merge(forge::routes())
        .merge(hosts::routes())
        .merge(llm_proxy::routes())
        .merge(scim::routes())
}

pub fn router(app: App) -> Router {
    let forward = llm_proxy::forward_routes().with_state(app.clone());
    http::finish(limited_routes(), app).merge(forward)
}
