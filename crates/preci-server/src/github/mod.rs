//! The GitHub App: API client, webhooks and registration.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::routing::{get, post};

use crate::app::App;
use crate::store::Store;

mod api;
mod app_auth;
mod cache;
mod manifest;
mod webhook;

pub use app_auth::{Credentials, app_id};
pub(crate) use cache::{Cache, is_commit};
pub use webhook::{handle_delivery, verify_signature};

/// The check that a ruleset requires.
pub const CHECK_NAME: &str = "preci/verified";

pub type Result<T, E = GithubError> = std::result::Result<T, E>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GithubError {
    #[error("no GitHub App is registered on this server yet")]
    NotRegistered,
    #[error("the GitHub App is not installed for this repo")]
    NotInstalled,
    #[error("GitHub has no such object")]
    NotFound,
    #[error("GitHub refused the request ({status}): {message}")]
    Refused { status: u16, message: String },
    /// `until` is in Unix seconds. A job that returns this runs again then.
    #[error("GitHub's rate limit is used up until {until}")]
    RateLimited { until: i64 },
    #[error("GitHub could not be reached")]
    Unavailable,
    /// A workflow wasn't started, and trying again at `until` may work.
    #[error("the workflow isn't started yet: {why}")]
    NotStartedYet { until: i64, why: String },
    /// A workflow was started, but none of its runs is surely the one. `actors` started runs that
    /// fit in everything else.
    #[error("{why}")]
    Unrecognised { why: String, actors: Vec<String> },
    /// An answer that GitHub's documentation doesn't allow, or a problem on this server.
    #[error("{0}")]
    Other(String),
}

impl GithubError {
    fn other(why: impl std::fmt::Display) -> Self {
        Self::Other(why.to_string())
    }
}

/// The App on one repo. Every call blocks, so handlers use it inside [`crate::http::blocking`].
pub struct Github {
    http: api::Http,
    installation: app_auth::Installation,
    store: Arc<dyn Store>,
    /// The repo as the caller named it, which is how `hosted_runs` has it.
    repo: String,
    cache: Arc<Cache>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    pub merge_base: String,
    /// `None` when there may be more than the forge lists.
    pub files: Option<Vec<ChangedFile>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    /// The name before, when the file was renamed.
    pub old_path: Option<String>,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// By name: the git id, and whether it is a folder.
    pub entries: BTreeMap<String, (String, bool)>,
    /// False when there may be more than GitHub lists.
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub login: String,
    pub state: String,
    pub commit_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowRun {
    pub id: u64,
    pub head_sha: String,
    pub status: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowJob {
    pub name: String,
    /// `None` while the job runs.
    pub conclusion: Option<String>,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    pub sha: String,
    pub state: CheckState,
    pub title: String,
    pub summary: String,
    pub details_url: String,
}

/// GitHub counts `neutral` and `skipped` as passing, so they cannot be expressed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckState {
    InProgress,
    Success,
    Failure,
    ActionRequired,
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/webhooks/github", post(webhook::receive))
        .route("/api/v1/setup/github-app", get(manifest::start))
        .route("/setup/github-app/callback", get(manifest::callback))
}
