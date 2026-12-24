//! Evals through the org's model proxy: the server has the provider's key and keeps the budget.

use anyhow::{Result, anyhow};
use preci_client::Client;
use preci_client::llm::LlmRunRequest;
use preci_core::config::Budget;
use preci_core::repo_name::RepoName;
use preci_llm::Upstream;

use crate::evals::UpstreamFor;

/// Asks the server for a run before every trial. Its token is good for that trial only.
pub(super) struct OrgProxy {
    pub client: Client,
    pub repo: RepoName,
    pub check: String,
}

impl UpstreamFor for OrgProxy {
    fn upstream(
        &self,
        commit: &str,
        trial: u8,
        left: &Budget,
    ) -> Result<(Upstream, Option<String>)> {
        let ask = LlmRunRequest {
            repo: self.repo.clone(),
            commit: commit.to_string(),
            check: self.check.clone(),
            trial,
            budget: *left,
        };
        let run = tokio::task::block_in_place(|| self.client.llm_run(&ask))
            .map_err(|e| anyhow!("the org's model proxy gave no access: {e}"))?;
        let server = self.client.server().trim_end_matches('/');
        let up = Upstream {
            anthropic: format!("{server}/llm/anthropic"),
            openai: format!("{server}/llm/openai"),
            bearer: Some(run.token),
        };
        Ok((up, Some(run.id)))
    }
}
