//! What the server needs from the place a repo is hosted: GitHub, GitLab or Bitbucket.
//!
//! The types are those of the GitHub client, which came first.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use axum::Router;
use preci_core::repo_name::RepoName;
use serde::Deserialize;
use serde_norway::Value as Yaml;

use crate::app::{App, PullRequest};
use crate::github::{Branch, CheckRun, Comparison, Result, Review, WorkflowJob, WorkflowRun};

pub mod bitbucket;
pub mod github;
pub mod gitlab;

/// The host of names without one, such as `acme/app`.
const GITHUB: &str = "github.com";

pub type ForgeError = crate::github::GithubError;

/// One repo on its forge. Every call blocks, so handlers use it inside [`crate::http::blocking`].
pub trait Forge: Send + Sync {
    fn kind(&self) -> Kind;
    fn default_branch(&self) -> Result<Branch>;
    /// The git tree of a commit. `None` only when the forge has no way to tell for any commit, as
    /// Bitbucket Cloud has none. A failed or empty answer is an error, never `None`.
    fn commit_tree(&self, sha: &str) -> Result<Option<String>>;
    fn merge_base(&self, base: &str, head: &str) -> Result<String>;
    /// Where `head` left `base`, and the files it changed since. `NotFound` also when the two have no
    /// commit in common. No files when more than 300 changed, or the forge may have left some out:
    /// GitHub lists no more than that.
    fn compare(&self, base: &str, head: &str) -> Result<Comparison>;
    /// The files of [`Forge::compare`], with both names of a renamed one.
    fn changed_files(&self, base: &str, head: &str) -> Result<Option<Vec<String>>> {
        let Some(files) = self.compare(base, head)?.files else {
            return Ok(None);
        };
        let names = files
            .into_iter()
            .flat_map(|file| file.old_path.into_iter().chain([file.path]));
        Ok(Some(names.collect()))
    }
    fn file(&self, path: &str, rev: &str) -> Result<Option<String>>;
    fn blob_sha(&self, path: &str, rev: &str) -> Result<Option<String>>;
    fn open_prs_for(&self, sha: &str) -> Result<Vec<PullRequest>>;
    /// Every open PR, from forks too. An error on any page is an error, never a shorter list.
    fn open_prs(&self) -> Result<Vec<PullRequest>>;
    fn reviews(&self, pr: u64) -> Result<Vec<Review>>;
    /// Who added `label`. Only counts labels added after `head` was pushed.
    fn label_appliers(&self, pr: u64, label: &str, head: &str) -> Result<Vec<String>>;
    fn in_team(&self, org: &str, team: &str, login: &str) -> Result<bool>;
    /// Whether the forge takes this team for a code owner of the repo: the team itself has write
    /// access. That of its members isn't enough.
    fn team_can_own(&self, org: &str, team: &str) -> Result<bool>;
    fn can_write(&self, login: &str) -> Result<bool>;
    /// Whether the forge shows `preci/verified` in the state of `run` now, so that nothing has to be
    /// posted. `existing` is what [`Forge::put_check`] returned.
    fn shows_check(&self, existing: Option<u64>, run: &CheckRun) -> Result<bool>;
    /// Creates or updates `preci/verified` and returns its id, or 0 where the forge has none.
    fn put_check(&self, existing: Option<u64>, run: &CheckRun) -> Result<u64>;
    /// Starts a hosted run of these legs and returns its id.
    fn dispatch(&self, workflow: &str, branch: &str, legs: &serde_json::Value) -> Result<u64>;
    fn run(&self, id: u64) -> Result<WorkflowRun>;
    fn runs_at(&self, sha: &str) -> Result<Vec<WorkflowRun>>;
    fn run_jobs(&self, id: u64) -> Result<Vec<WorkflowJob>>;
    /// The login that starts our runs, where the forge tells who started a run.
    fn bot(&self) -> Option<String> {
        None
    }
    /// What differs between `tip` and `head` in what decides what `workflows` run.
    fn changed_ci(&self, workflows: &BTreeSet<&str>, tip: &str, head: &str) -> Result<ChangedCi>;
}

/// The kinds of forge. A repo's host says which one it is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Github,
    Gitlab,
    Bitbucket,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Github => "GitHub",
            Self::Gitlab => "GitLab",
            Self::Bitbucket => "Bitbucket",
        }
    }
}

/// How the CI of two commits differs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangedCi {
    /// The workflows that differ, as asked for, or of which nobody can tell.
    pub workflows: BTreeSet<String>,
    /// The paths of all files that differ: those workflows, and what they call or include.
    pub files: BTreeSet<String>,
    /// Workflows of which preci can't see all, and why. Each is in `workflows` too.
    pub hidden: BTreeMap<String, String>,
}

/// The files that define a workflow at one commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CiFiles {
    /// Its own file and those of the same repo that it includes.
    pub files: BTreeSet<String>,
    /// Why there may be more that decides what runs, for a sentence: `ci.yml includes â€¦`.
    pub unseen: Option<String>,
}

/// Why this server can't look up a repo, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoForge {
    pub what: String,
    pub next: String,
    /// What [`for_repo`] answers. `Unavailable` when the database didn't.
    pub error: ForgeError,
}

impl NoForge {
    fn new(error: ForgeError, what: String, next: impl Into<String>) -> Self {
        let next = next.into();
        Self { what, next, error }
    }

    fn database(error: impl std::fmt::Display) -> Self {
        let what = format!("The settings can't be read: {error}");
        Self::new(ForgeError::Unavailable, what, "Try again.")
    }
}

/// The host in GitHub's web address, spelled as in a [`RepoName`].
fn github_host(app: &App) -> String {
    let host = host_of(&app.urls.github);
    if is_stub(&host) {
        return GITHUB.into();
    }
    if host == "www.github.com" {
        return GITHUB.into();
    }
    host
}

fn host_of(url: &str) -> String {
    let url = url::Url::parse(url).ok();
    let host = url.as_ref().and_then(url::Url::host_str);
    host.unwrap_or_default().to_ascii_lowercase()
}

/// The stub that stands in for github.com in tests, also as an Enterprise Server.
fn is_stub(host: &str) -> bool {
    cfg!(debug_assertions)
        && (host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
}

/// Whether this is the API of a GitHub other than github.com.
fn has_own_api(url: &str) -> bool {
    url.trim_end_matches('/').ends_with("/api/v3") || host_of(url).ends_with(".ghe.com")
}

/// Refuses to use an API that isn't of the GitHub whose repos this server serves. With only one of
/// the two addresses set, a repo would be looked up under its name on another GitHub.
fn check_github_api(app: &App) -> Result<()> {
    let (web, api) = (github_host(app), host_of(&app.urls.github_api));
    let own = has_own_api(&app.urls.github_api);
    let fits = if is_stub(&host_of(&app.urls.github)) {
        is_stub(&api)
    } else if web == GITHUB {
        !own
    } else {
        own && (api == web || api == format!("api.{web}"))
    };
    if fits {
        return Ok(());
    }
    Err(ForgeError::Other(format!(
        "this server's two GitHub addresses, {} and {}, belong to different servers, so nothing is \
         looked up there. Set both PRECI_GITHUB_URL and PRECI_GITHUB_API_URL",
        app.urls.github, app.urls.github_api
    )))
}

/// The forge that `repo` is on, if this server is connected to it. Never a guess: a host that
/// nobody connected isn't GitHub.
pub fn find(app: &App, repo: &RepoName) -> Result<Kind, NoForge> {
    let host = repo.host();
    if host == bitbucket::HOST {
        return match bitbucket::workspace(app).map_err(NoForge::database)? {
            None => Err(NoForge::new(
                ForgeError::NotRegistered,
                format!(
                    "No Bitbucket workspace is connected to this server, so it can't check `{repo}`."
                ),
                "Ask an admin to run `preci-server admin bitbucket` on the server.",
            )),
            Some(own) if repo.slug().split('/').next() != Some(own.as_str()) => Err(NoForge::new(
                ForgeError::NotInstalled,
                format!(
                    "`{repo}` isn't in the Bitbucket workspace that this server is connected to, which is `{own}`."
                ),
                format!("Use a repo of `{own}`, or ask an admin to connect the other workspace."),
            )),
            Some(_) => Ok(Kind::Bitbucket),
        };
    }
    let github = github_host(app);
    if github == host {
        return Ok(Kind::Github);
    }
    let gitlab = gitlab::host(app).map_err(NoForge::database)?;
    if gitlab.as_deref() == Some(host) {
        return Ok(Kind::Gitlab);
    }
    let error = match gitlab {
        Some(_) => ForgeError::NotInstalled,
        None => ForgeError::NotRegistered,
    };
    let served = match &gitlab {
        Some(gitlab) => format!("`{github}` and `{gitlab}`"),
        None => format!("`{github}`"),
    };
    if !host.contains('.') {
        return Err(NoForge::new(
            error,
            format!(
                "`{host}` isn't the address of a forge, so this server can't tell where `{repo}` is. It looks like a name from an SSH config. This server serves repos on {served}."
            ),
            format!(
                "Use the repo's real name, such as {github}/{}, in the URL of the git remote.",
                repo.slug()
            ),
        ));
    }
    Err(NoForge::new(
        error,
        format!("`{host}` isn't connected to this server, which serves repos on {served}."),
        "If it is a GitLab server, ask an admin to run `preci-server admin gitlab` on the server.",
    ))
}

/// Whether [`find`] knows the forge of `repo`.
pub fn known_host(app: &App, repo: &RepoName) -> bool {
    find(app, repo).is_ok()
}

/// The client for `repo`, chosen by its host.
///
/// `NotRegistered` or `NotInstalled` if this server isn't connected to that forge or can't see the
/// repo: there is nothing to read and nowhere to post. [`find`] says what to do about it.
pub fn for_repo(app: &App, repo: &RepoName) -> Result<Box<dyn Forge>, ForgeError> {
    Ok(match find(app, repo).map_err(|no| no.error)? {
        Kind::Github => {
            check_github_api(app)?;
            Box::new(github::GithubForge::for_repo(app, repo)?)
        }
        Kind::Gitlab => Box::new(gitlab::Gitlab::for_repo(app, repo)?),
        Kind::Bitbucket => Box::new(bitbucket::Bitbucket::for_repo(app, repo)?),
    })
}

/// A page of `repo`, or `None` if this server isn't connected to its forge. Built only from the
/// configured address and the parsed name.
fn page(app: &App, repo: &RepoName, rest: impl Fn(Kind) -> Vec<String>) -> Option<String> {
    let kind = find(app, repo).ok()?;
    let base = match kind {
        Kind::Github => app.urls.github.clone(),
        Kind::Gitlab => gitlab::address(app).ok()??,
        Kind::Bitbucket => format!("https://{}", bitbucket::HOST),
    };
    let mut url = url::Url::parse(&base).ok()?;
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .extend(repo.slug().split('/'))
        .extend(rest(kind));
    Some(url.into())
}

pub fn commit_url(app: &App, repo: &RepoName, sha: &str) -> Option<String> {
    page(app, repo, |kind| {
        let path: &[&str] = match kind {
            Kind::Github => &["commit"],
            Kind::Gitlab => &["-", "commit"],
            Kind::Bitbucket => &["commits"],
        };
        path.iter().chain([&sha]).map(ToString::to_string).collect()
    })
}

// ---- CI files that include others ----

/// GitLab allows 150 includes. Each one costs a request.
const MAX_CI_FILES: usize = 50;

/// Reads `root` and every file of the repo that it includes, and theirs. `includes` names those of
/// one file, or says what keeps it from being sure.
fn follow(
    forge: &dyn Forge,
    root: &str,
    sha: &str,
    includes: fn(&str) -> Result<Vec<String>, String>,
) -> Result<CiFiles> {
    let mut found = CiFiles::default();
    let mut todo = vec![root.to_string()];
    while let Some(path) = todo.pop() {
        if !found.files.insert(path.clone()) {
            continue;
        }
        if found.files.len() > MAX_CI_FILES {
            found.unseen = Some(format!("{root} includes more than {MAX_CI_FILES} files"));
            break;
        }
        let why = match forge.file(&path, sha) {
            Ok(Some(text)) => match includes(&text) {
                Ok(more) => {
                    todo.extend(more);
                    continue;
                }
                Err(why) => why,
            },
            Ok(None) => "isn't in the repo".into(),
            Err(
                error @ (ForgeError::Unavailable
                | ForgeError::RateLimited { .. }
                | ForgeError::NotFound),
            ) => return Err(error),
            Err(error) => {
                tracing::info!(path, "a CI file can't be read: {error}");
                "can't be read".into()
            }
        };
        found.unseen = Some(format!("{path} {why}"));
    }
    Ok(found)
}

/// [`Forge::changed_ci`] where one file and those it includes define all of a repo's CI. `ci_files`
/// finds them at a commit.
fn changed_between(
    forge: &dyn Forge,
    workflows: &BTreeSet<&str>,
    [tip, head]: [&str; 2],
    ci_files: impl Fn(&str) -> Result<CiFiles>,
) -> Result<ChangedCi> {
    let mut changed = ChangedCi::default();
    if workflows.is_empty() {
        return Ok(changed);
    }
    let (before, after) = (ci_files(tip)?, ci_files(head)?);
    for path in before.files.union(&after.files) {
        if forge.blob_sha(path, tip)? != forge.blob_sha(path, head)? {
            changed.files.insert(path.clone());
        }
    }
    let unseen = after.unseen.or(before.unseen);
    for workflow in workflows {
        if unseen.is_some() || !changed.files.is_empty() {
            changed.workflows.insert(workflow.to_string());
        }
        if let Some(why) = &unseen {
            changed.hidden.insert(workflow.to_string(), why.clone());
        }
    }
    Ok(changed)
}

/// The documents of a YAML file, with `<<` filled in.
fn yaml(text: &str) -> Result<Vec<Yaml>, String> {
    let read = |document| {
        let mut value = Yaml::deserialize(document)?;
        value.apply_merge()?;
        Ok(value)
    };
    serde_norway::Deserializer::from_str(text)
        .map(read)
        .collect::<Result<_, serde_norway::Error>>()
        .map_err(|_| "isn't YAML that preci can read".into())
}

/// A path that a CI file names, from the root of the repo. `None` if it isn't one file for sure.
fn path_in_repo(path: &str) -> Option<String> {
    let path = path.strip_prefix('/').unwrap_or(path);
    let plain = !path.contains(['$', '*', '?', ':', '@', '\\'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."));
    plain.then(|| path.to_string())
}

pub fn routes() -> Router<App> {
    Router::new()
        .merge(gitlab::routes())
        .merge(bitbucket::routes())
}
