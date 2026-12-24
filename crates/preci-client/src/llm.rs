//! Runs of the org's model proxy.

use std::fmt;

use preci_core::config::Budget;
use preci_core::repo_name::RepoName;
use serde::Deserialize;
use serde_json::json;
use ureq::http::Method;

use crate::http::{Client, ClientError};

/// One trial of one eval that wants to call models through the org server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmRunRequest {
    pub repo: RepoName,
    pub commit: String,
    pub check: String,
    /// Counts from 1. Trials with different numbers never get the same cached answer.
    pub trial: u8,
    /// What the eval still has. The org may give less.
    pub budget: Budget,
}

/// A run that the server started.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct LlmRun {
    pub id: String,
    /// Opens `<server>/llm/anthropic` and `<server>/llm/openai` for this run, and nothing else.
    pub token: String,
    /// The caps that the server holds the run to.
    pub budget: Budget,
    /// Unix seconds.
    pub expires_at: i64,
}

impl fmt::Debug for LlmRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmRun")
            .field("id", &self.id)
            .field("token", &"[hidden]")
            .field("budget", &self.budget)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl Client {
    /// Start a run of the org's model proxy.
    pub fn llm_run(&self, r: &LlmRunRequest) -> Result<LlmRun, ClientError> {
        let body = json!({
            "repo": r.repo.to_string(),
            "commit": r.commit,
            "check": r.check,
            "trial": r.trial,
            "budget": r.budget,
        });
        self.call(Method::POST, "/api/v1/llm/runs", Some(&body))?
            .json()
    }
}
