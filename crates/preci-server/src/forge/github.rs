//! GitHub as a [`Forge`]: the client of [`crate::github`], and the labels that webhooks told about.

use std::collections::BTreeSet;
use std::sync::Arc;

use preci_core::repo_name::RepoName;
use serde_json::Value;

use super::{ChangedCi, Forge, ForgeError, Kind};
use crate::app::{App, PullRequest};
use crate::decide::{WHOLE_REPO, workflow_path};
use crate::github::{
    Branch, CheckRun, Comparison, Folder, Github, Result, Review, WorkflowJob, WorkflowRun,
};
use crate::store::Store;
use crate::vals;

const CI: &str = ".github";
/// How many folders of changed actions are looked into.
const MAX_FOLDERS: usize = 20;

pub(super) struct GithubForge {
    github: Github,
    store: Arc<dyn Store>,
    /// The full name, as in the `repo` columns.
    repo: String,
}

/// A database that doesn't answer is worth another try, like a forge that doesn't.
fn database(error: anyhow::Error) -> ForgeError {
    tracing::warn!("the database didn't answer: {error:#}");
    ForgeError::Unavailable
}

impl GithubForge {
    /// Only for a repo that [`super::find`] puts on GitHub: the client itself ignores the host.
    pub(super) fn for_repo(app: &App, repo: &RepoName) -> Result<Self> {
        let repo = repo.to_string();
        Ok(Self {
            github: Github::for_repo(app, &repo)?,
            store: app.store.clone(),
            repo,
        })
    }
}

impl Forge for GithubForge {
    fn kind(&self) -> Kind {
        Kind::Github
    }

    fn bot(&self) -> Option<String> {
        Some(self.github.bot())
    }

    fn default_branch(&self) -> Result<Branch> {
        self.github.default_branch()
    }

    fn commit_tree(&self, sha: &str) -> Result<Option<String>> {
        let tree = self.github.commit_tree(sha)?;
        if tree.is_empty() {
            return Err(ForgeError::Other(format!(
                "GitHub's answer has no tree for the commit {sha}"
            )));
        }
        Ok(Some(tree))
    }

    fn merge_base(&self, base: &str, head: &str) -> Result<String> {
        self.github.merge_base(base, head)
    }

    fn compare(&self, base: &str, head: &str) -> Result<Comparison> {
        self.github.compare(base, head)
    }

    fn file(&self, path: &str, rev: &str) -> Result<Option<String>> {
        self.github.file(path, rev)
    }

    fn blob_sha(&self, path: &str, rev: &str) -> Result<Option<String>> {
        self.github.blob_sha(path, rev)
    }

    fn open_prs_for(&self, sha: &str) -> Result<Vec<PullRequest>> {
        self.github.open_prs_for(sha)
    }

    fn open_prs(&self) -> Result<Vec<PullRequest>> {
        self.github.open_prs()
    }

    fn reviews(&self, pr: u64) -> Result<Vec<Review>> {
        self.github.reviews(pr)
    }

    /// GitHub's API doesn't say who added a label, or on which commit. The webhooks did. They don't
    /// say whether the label is still there, so GitHub is asked that.
    fn label_appliers(&self, pr: u64, label: &str, head: &str) -> Result<Vec<String>> {
        let number = i64::try_from(pr).map_err(|error| ForgeError::Other(error.to_string()))?;
        let rows = self
            .store
            .query(
                "SELECT login, label FROM overrides WHERE repo = $1 AND pr = $2 AND head_sha = $3 \
                 ORDER BY created_at, login",
                &vals![&self.repo, number, head],
            )
            .map_err(database)?;
        let mut logins = Vec::new();
        for row in &rows {
            if row
                .text("label")
                .map_err(database)?
                .eq_ignore_ascii_case(label)
            {
                logins.push(row.text("login").map_err(database)?.to_string());
            }
        }
        if logins.is_empty() || !self.github.has_label(pr, label)? {
            return Ok(Vec::new());
        }
        Ok(logins)
    }

    fn in_team(&self, org: &str, team: &str, login: &str) -> Result<bool> {
        self.github.in_team(org, team, login)
    }

    fn team_can_own(&self, org: &str, team: &str) -> Result<bool> {
        self.github.team_can_own(org, team)
    }

    fn can_write(&self, login: &str) -> Result<bool> {
        self.github.can_write(login)
    }

    fn shows_check(&self, existing: Option<u64>, run: &CheckRun) -> Result<bool> {
        match existing {
            Some(id) => self.github.shows_check(&run.sha, id, run.state),
            None => Ok(false),
        }
    }

    fn put_check(&self, existing: Option<u64>, run: &CheckRun) -> Result<u64> {
        self.github.put_check_run(existing, run)
    }

    fn dispatch(&self, workflow: &str, branch: &str, legs: &Value) -> Result<u64> {
        self.github.dispatch(workflow, branch, legs)
    }

    fn run(&self, id: u64) -> Result<WorkflowRun> {
        self.github.run(id)
    }

    fn runs_at(&self, sha: &str) -> Result<Vec<WorkflowRun>> {
        self.github.runs_at(sha)
    }

    fn run_jobs(&self, id: u64) -> Result<Vec<WorkflowJob>> {
        self.github.run_jobs(id)
    }

    /// Follows reusable workflows and the repo's own actions. An action elsewhere in the repo isn't
    /// found: only `protected` can name it.
    fn changed_ci(&self, files: &BTreeSet<&str>, tip: &str, head: &str) -> Result<ChangedCi> {
        let mut changed = ChangedCi::default();
        if files.is_empty() {
            return Ok(changed);
        }
        let both = |path: &str| -> Result<(Folder, Folder)> {
            Ok((
                self.github.folder(path, tip)?,
                self.github.folder(path, head)?,
            ))
        };
        let path_of = |file: &str| workflow_path(Kind::Github, file);
        let (before, after) = both(CI)?;
        let known = before.complete && after.complete;
        let same = |name: &str| known && before.entries.get(name) == after.entries.get(name);

        if !same("workflows") {
            let (before, after) = both(&format!("{CI}/workflows"))?;
            let known = before.complete && after.complete;
            let same = |name: &str| known && before.entries.get(name) == after.entries.get(name);
            let mut queue: Vec<String> = files.iter().map(|file| file.to_string()).collect();
            let mut seen: BTreeSet<String> = queue.iter().cloned().collect();
            while let Some(file) = queue.pop() {
                if !same(&file) {
                    changed.files.insert(path_of(&file));
                    if files.contains(file.as_str()) {
                        changed.workflows.insert(file);
                    }
                    continue;
                }
                // Both have this text, so both call the same ones.
                let text = self.github.file(&path_of(&file), tip)?;
                let text = text.unwrap_or_default();
                for name in before.entries.keys().chain(after.entries.keys()) {
                    if text.contains(&format!("./{CI}/workflows/{name}"))
                        && seen.insert(name.clone())
                    {
                        queue.push(name.clone());
                    }
                }
            }
        }
        if !same("actions") {
            let mut folders = vec![format!("{CI}/actions")];
            let mut left = MAX_FOLDERS;
            while let Some(folder) = folders.pop() {
                let (before, after) = both(&folder)?;
                left -= 1;
                if left == 0 || !before.complete || !after.complete {
                    // Too much to look at, so whoever owns the checks decides.
                    changed.files.insert(WHOLE_REPO.into());
                    break;
                }
                let names: BTreeSet<&String> =
                    before.entries.keys().chain(after.entries.keys()).collect();
                if names.is_empty() {
                    // One of them isn't a folder.
                    changed.files.insert(folder.clone());
                }
                for name in names {
                    let (old, new) = (before.entries.get(name), after.entries.get(name));
                    if old == new {
                        continue;
                    }
                    let path = format!("{folder}/{name}");
                    let is_folder = |entry: Option<&(String, bool)>| entry.is_none_or(|e| e.1);
                    if is_folder(old) && is_folder(new) {
                        folders.push(path);
                    } else {
                        changed.files.insert(path);
                    }
                }
            }
        }
        Ok(changed)
    }
}
