//! GitLab: the API client, incoming webhooks, and connecting a server.
//!
//! Response shapes: <https://docs.gitlab.com/api/rest/>. A repo's name carries the host of the
//! connected server, never one that a request or a webhook claims, so `group/app` here can't pass
//! for `group/app` on GitHub.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use preci_core::repo_name::RepoName;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use ureq::http;
use ureq::tls::TlsConfig;
use url::Url;

use serde_norway::Value as Yaml;

use super::{
    ChangedCi, CiFiles, Forge, ForgeError, Kind, changed_between, follow, path_in_repo, yaml,
};
use crate::app::{App, PullRequest};
use crate::clock::Clock;
use crate::github::{
    Branch, CHECK_NAME, Cache, ChangedFile, CheckRun, CheckState, Comparison, Result, Review,
    WorkflowJob, WorkflowRun, is_commit,
};
use crate::http::{ApiError, blocking};
use crate::jobs::Job;
use crate::{settings, vals};

/// The key in the `settings` table.
const SETTING: &str = "gitlab";
/// The file that defines a project's jobs, as it stands in a hosted id: `.gitlab-ci.yml/test`.
const WORKFLOW: &str = ".gitlab-ci.yml";
/// The first version that signs webhooks.
/// <https://docs.gitlab.com/user/project/integrations/webhooks/#signing-tokens>
const MIN_VERSION: u64 = 19;
const MAX_REPLY: u64 = 64 * 1024 * 1024;
/// With 100 items a page, far more than any list we read. Stops a list that never ends.
const MAX_PAGES: usize = 100;
/// As on GitHub, so that one rule holds everywhere.
const MAX_CHANGED: usize = 300;
/// The longest `description` and `target_url` of a commit status.
const MAX_STATUS_TEXT: usize = 255;
const STATUS_TRIES: u32 = 5;
/// <https://docs.gitlab.com/api/access_requests/#valid-access-levels>
const DEVELOPER: u64 = 30;
/// How far a webhook's time may be from ours.
const MAX_SKEW_SECONDS: u64 = 5 * 60;
/// How long the id of a webhook is remembered.
const KEEP_SECONDS: i64 = 30 * 24 * 3600;

pub fn routes() -> Router<App> {
    Router::new().route("/webhooks/gitlab", post(receive))
}

fn other(why: impl std::fmt::Display) -> ForgeError {
    ForgeError::Other(why.to_string())
}

// ---- the connected server ----

/// What an admin entered. Has no `Debug`, so that the secrets can't get into a log.
#[derive(Clone, Serialize, Deserialize)]
struct Connection {
    /// Without a trailing slash.
    url: String,
    token: String,
    signing_token: String,
    /// The user that the token belongs to.
    #[serde(default)]
    user: String,
}

impl Connection {
    fn load(app: &App) -> anyhow::Result<Option<Self>> {
        settings::get(app.store.as_ref(), SETTING)?
            .map(|saved| {
                // Not the parser's own error, which can quote the value.
                serde_json::from_str(&saved)
                    .map_err(|_| anyhow::anyhow!("the saved GitLab settings can't be read"))
            })
            .transpose()
    }

    /// The full name of a project on this server.
    fn repo(&self, path: &str) -> Option<RepoName> {
        RepoName::parse(&format!("{}/{path}", self.url))
    }

    fn host(&self) -> Option<String> {
        self.repo("group/app").map(|repo| repo.host().to_string())
    }
}

/// The host of the connected server.
pub(super) fn host(app: &App) -> anyhow::Result<Option<String>> {
    Ok(Connection::load(app)?.and_then(|connection| connection.host()))
}

/// The address of the connected server, without a trailing slash.
pub(crate) fn address(app: &App) -> anyhow::Result<Option<String>> {
    Ok(Connection::load(app)?.map(|connection| connection.url))
}

// ---- HTTP ----

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let tls = TlsConfig::builder()
            .unversioned_rustls_crypto_provider(Arc::new(crate::crypto_provider()))
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build();
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(60)))
            .user_agent(concat!("preci-server/", env!("CARGO_PKG_VERSION")))
            // The token goes to the address that the admin entered and nowhere else.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .tls_config(tls)
            .build()
            .into()
    })
}

struct Reply {
    next: Option<String>,
    /// GitLab says there is another page.
    more: bool,
    body: Value,
}

struct Http {
    base: Url,
    token: String,
    clock: Arc<dyn Clock>,
}

impl Http {
    fn new(app: &App, connection: &Connection) -> Result<Self> {
        Ok(Self {
            base: Url::parse(&connection.url).map_err(other)?,
            token: connection.token.clone(),
            clock: app.clock.clone(),
        })
    }

    /// The address of an endpoint. Each segment is escaped, `/` too, so none can name another
    /// endpoint.
    fn url(&self, segments: &[&str]) -> Result<Url> {
        if segments.iter().any(|s| matches!(*s, "" | "." | "..")) {
            return Err(other(format!(
                "`{}` isn't a name on GitLab",
                segments.join("/")
            )));
        }
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| other("GitLab's address has no path"))?
            .pop_if_empty()
            .extend(["api", "v4"])
            .extend(segments);
        Ok(url)
    }

    fn get(&self, url: &Url) -> Result<Reply> {
        let request = self.request("GET", url).body(()).map_err(other)?;
        self.finish(url, agent().run(request))
    }

    fn post(&self, url: &Url, body: &Value) -> Result<Value> {
        let request = self
            .request("POST", url)
            .header("content-type", "application/json")
            .body(body.to_string())
            .map_err(other)?;
        Ok(self.finish(url, agent().run(request))?.body)
    }

    /// <https://docs.gitlab.com/api/rest/authentication/>
    fn request(&self, method: &str, url: &Url) -> http::request::Builder {
        http::Request::builder()
            .method(method)
            .uri(url.as_str())
            .header("accept", "application/json")
            .header("private-token", &self.token)
    }

    fn finish(
        &self,
        url: &Url,
        response: Result<http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<Reply> {
        let unreachable = |error: ureq::Error| {
            tracing::warn!("no answer from {}: {error}", url.path());
            ForgeError::Unavailable
        };
        let mut response = response.map_err(unreachable)?;
        let status = response.status().as_u16();
        let header = |name: &str| response.headers().get(name)?.to_str().ok();
        let next = header("link").and_then(next_link).map(Into::into);
        let more = header("x-next-page").is_some_and(|page| !page.trim().is_empty());
        let wait = self.rate_limit_end(status, &header);
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_REPLY)
            .read_to_vec()
            .map_err(unreachable)?;
        if (200..300).contains(&status) {
            let body = serde_json::from_slice(&body)
                .map_err(|error| other(format!("GitLab's answer isn't JSON: {error}")))?;
            return Ok(Reply { next, more, body });
        }
        if let Some(until) = wait {
            return Err(ForgeError::RateLimited { until });
        }
        let message = self.message(&body);
        Err(match status {
            404 | 410 => ForgeError::NotFound,
            300..400 => other(format!(
                "GitLab redirects {} to another address. If the project was renamed or moved, \
                 use its new name; otherwise connect GitLab again with the address it redirects to",
                url.path()
            )),
            500.. => {
                tracing::warn!("GitLab answered {status} to {}: {message}", url.path());
                ForgeError::Unavailable
            }
            _ => ForgeError::Refused { status, message },
        })
    }

    /// GitLab's own words. They are `message`, which can be an object, or `error`.
    fn message(&self, body: &[u8]) -> String {
        let body: Value = serde_json::from_slice(body).unwrap_or_default();
        let found = ["message", "error_description", "error"]
            .into_iter()
            .map(|field| &body[field])
            .find(|value| !value.is_null());
        let text = match found {
            Some(Value::String(text)) => text.clone(),
            Some(value) => value.to_string(),
            None => String::new(),
        };
        // A proxy in front of GitLab may repeat what it was sent.
        text.replace(&self.token, "<token>")
    }

    /// <https://docs.gitlab.com/administration/settings/user_and_ip_rate_limits/#response-headers>
    fn rate_limit_end<'a>(
        &self,
        status: u16,
        header: &impl Fn(&str) -> Option<&'a str>,
    ) -> Option<i64> {
        if status != 429 {
            return None;
        }
        let now = self.clock.now();
        let number = |name| header(name)?.parse::<i64>().ok();
        let until = number("retry-after")
            .map(|wait| now.saturating_add(wait))
            .or_else(|| number("ratelimit-reset"))
            .unwrap_or(now + 60);
        Some(until.max(now + 1))
    }

    /// Every item of a list. <https://docs.gitlab.com/api/rest/#pagination>
    fn all(&self, mut url: Url) -> Result<Vec<Value>> {
        url.query_pairs_mut().append_pair("per_page", "100");
        let mut items = Vec::new();
        for _ in 0..MAX_PAGES {
            let reply = self.get(&url)?;
            let Value::Array(page) = reply.body else {
                return Err(other(format!(
                    "GitLab's answer to {} isn't a list",
                    url.path()
                )));
            };
            items.extend(page);
            let next = match reply.next {
                Some(next) => Url::parse(&next).map_err(other)?,
                None if reply.more => {
                    return Err(other(format!(
                        "GitLab has another page of {} but doesn't say where",
                        url.path()
                    )));
                }
                None => return Ok(items),
            };
            // The token goes along, so the next page must be at the same place.
            if next.origin() != url.origin() {
                return Err(other(format!(
                    "GitLab's next page is on another server, {}. Connect GitLab again with the \
                     address that it uses for itself (`external_url`)",
                    next.origin().ascii_serialization()
                )));
            }
            url = next;
        }
        Err(other(format!("the list at {} doesn't end", url.path())))
    }
}

/// The `rel="next"` address of a `Link` header.
fn next_link(header: &str) -> Option<&str> {
    header.split(',').find_map(|link| {
        let (url, rest) = link.trim().strip_prefix('<')?.split_once('>')?;
        rest.split(';')
            .any(|part| part.trim() == r#"rel="next""#)
            .then_some(url)
    })
}

// ---- reading fields ----

fn missing(at: &str) -> ForgeError {
    other(format!("GitLab's answer has no `{at}`"))
}

fn text(value: &Value, at: &str) -> Result<String> {
    let found = value.pointer(at).and_then(Value::as_str);
    found.map(Into::into).ok_or_else(|| missing(at))
}

fn whole(value: &Value, at: &str) -> Result<u64> {
    let found = value.pointer(at).and_then(Value::as_u64);
    found.ok_or_else(|| missing(at))
}

/// `None` for null. Keeps the fractions: a label can follow a push within the same second.
fn moment(value: &Value, at: &str) -> Result<Option<OffsetDateTime>> {
    let Some(found) = value.pointer(at).and_then(Value::as_str) else {
        return Ok(None);
    };
    OffsetDateTime::parse(found, &Rfc3339)
        .map(Some)
        .map_err(|_| other(format!("GitLab's `{at}` isn't a time: {found}")))
}

fn seconds(value: &Value, at: &str) -> Result<Option<i64>> {
    Ok(moment(value, at)?.map(OffsetDateTime::unix_timestamp))
}

/// A whole git object id, SHA-1 or SHA-256.
fn is_object_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// ---- a commit's tree ----

/// The id git gives a folder with these entries. GitLab's REST API never says it.
///
/// <https://git-scm.com/book/en/v2/Git-Internals-Git-Objects#_tree_objects>
fn tree_hash(entries: &[Value]) -> Result<String> {
    let mut rows = Vec::with_capacity(entries.len());
    for entry in entries {
        let (name, id) = (text(entry, "/name")?, text(entry, "/id")?);
        let mode = match text(entry, "/mode")?.as_str() {
            // Git writes this one without the leading zero.
            "040000" => "40000",
            "100644" => "100644",
            "100755" => "100755",
            "120000" => "120000",
            "160000" => "160000",
            mode => return Err(other(format!("`{name}` has the unknown file mode {mode}"))),
        };
        // GitLab puts U+FFFD where a name isn't UTF-8, and then the real bytes are lost.
        if name.is_empty() || name.contains(['/', '\0', '\u{fffd}']) || !is_object_id(&id) {
            return Err(other(format!(
                "GitLab lists `{name}` in a way git can't have"
            )));
        }
        // Git sorts by bytes, with folders as if their name ended in a slash.
        let mut key = name.clone().into_bytes();
        if mode == "40000" {
            key.push(b'/');
        }
        rows.push((key, mode, name, hex::decode(&id).map_err(other)?));
    }
    rows.sort();
    let Some((_, _, _, first)) = rows.first() else {
        return Err(other("GitLab lists no files for this commit"));
    };
    let id_length = first.len();
    let mut names: Vec<&str> = rows.iter().map(|row| row.2.as_str()).collect();
    names.sort_unstable();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(other("GitLab lists a file twice for this commit"));
    }
    let mut body = Vec::new();
    for (_, mode, name, id) in &rows {
        if id.len() != id_length {
            return Err(other("GitLab mixes two kinds of object ids in this commit"));
        }
        body.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        body.extend_from_slice(id);
    }
    let head = format!("tree {}\0", body.len());
    Ok(if id_length == 20 {
        hex::encode(Sha1::new().chain_update(head).chain_update(body).finalize())
    } else {
        hex::encode(
            Sha256::new()
                .chain_update(head)
                .chain_update(body)
                .finalize(),
        )
    })
}

// ---- the client ----

/// One project on the connected GitLab server.
pub struct Gitlab {
    http: Http,
    /// `group/sub/app`, which GitLab takes in place of the project's number.
    path: String,
    /// The user that the token belongs to.
    user: String,
    cache: Arc<Cache>,
}

/// Where a commit status has to go to count for a merge.
#[derive(PartialEq, Eq)]
struct Target {
    /// Differs from the head for a pipeline on a temporary merge with the target branch.
    sha: String,
    pipeline: Option<u64>,
    branch: Option<String>,
}

impl CheckState {
    /// Never `skipped`: GitLab can count that as a success. Never `canceled`, which says that
    /// someone stopped it.
    fn gitlab(self) -> &'static str {
        match self {
            Self::InProgress => "running",
            Self::Success => "success",
            Self::Failure | Self::ActionRequired => "failed",
        }
    }
}

impl Gitlab {
    pub fn for_repo(app: &App, repo: &RepoName) -> Result<Self> {
        let connection = Connection::load(app).map_err(other)?.ok_or_else(|| {
            other(format!(
                "no GitLab server is connected, so `{repo}` can't be looked up. An admin can \
                 connect one with `preci-server admin gitlab` on the server"
            ))
        })?;
        let host = connection.host().unwrap_or_default();
        if repo.host() != host {
            return Err(other(format!(
                "`{repo}` isn't on the connected GitLab server, which is {host}"
            )));
        }
        Ok(Self {
            http: Http::new(app, &connection)?,
            path: repo.slug().into(),
            user: connection.user,
            cache: app.forge_cache.clone(),
        })
    }

    /// The address of something in this project.
    fn url(&self, rest: &[&str]) -> Result<Url> {
        let mut segments = vec!["projects", &self.path];
        segments.extend(rest);
        self.http.url(&segments)
    }

    fn get(&self, rest: &[&str], query: &[(&str, &str)]) -> Result<Value> {
        Ok(self.http.get(&with_query(self.url(rest)?, query))?.body)
    }

    fn all(&self, rest: &[&str], query: &[(&str, &str)]) -> Result<Vec<Value>> {
        self.http.all(with_query(self.url(rest)?, query))
    }

    /// Asks for something that `fixed` commits name, once.
    fn once(
        &self,
        url: &Url,
        fixed: bool,
        ask: impl FnOnce() -> Result<Option<Value>>,
    ) -> Result<Arc<Option<Value>>> {
        if fixed && let Some(known) = self.cache.get(url.as_str()) {
            return Ok(known);
        }
        let found = Arc::new(ask()?);
        if fixed {
            let size = found.as_ref().as_ref().map_or(0, |v| v.to_string().len());
            self.cache.put(url.as_str(), found.clone(), size);
        }
        Ok(found)
    }

    /// <https://docs.gitlab.com/api/repository_files/>. `None` if the commit has no such file.
    fn contents(&self, path: &str, rev: &str) -> Result<Option<Value>> {
        let url = with_query(self.url(&["repository", "files", path])?, &[("ref", rev)]);
        let found = self.once(&url, is_commit(rev), || match self.http.get(&url) {
            Err(ForgeError::NotFound) => {
                // The same answer as for a commit that doesn't exist.
                self.get(&["repository", "commits", rev], &[])?;
                Ok(None)
            }
            found => found.map(|reply| Some(reply.body)),
        })?;
        Ok(found.as_ref().clone())
    }

    /// A project has one pipeline. Its file can be somewhere else:
    /// <https://docs.gitlab.com/ci/pipelines/settings/#specify-a-custom-cicd-configuration-file>
    fn ci_files(&self, sha: &str) -> Result<CiFiles> {
        let project = self.get(&[], &[])?;
        let elsewhere = |why: String| CiFiles {
            files: [WORKFLOW.to_string()].into(),
            unseen: Some(why),
        };
        let root = match project.get("ci_config_path") {
            Some(Value::Null) => WORKFLOW.into(),
            Some(Value::String(path)) if path.trim().is_empty() => WORKFLOW.into(),
            Some(Value::String(path)) => match path_in_repo(path.trim()) {
                Some(path) => path,
                None => {
                    return Ok(elsewhere(format!(
                        "the project's settings take it from {path}, outside this repo"
                    )));
                }
            },
            _ => {
                return Ok(elsewhere(
                    "GitLab doesn't say where the project has its CI file".into(),
                ));
            }
        };
        follow(self, &root, sha, includes)
    }

    /// Open merge requests, from forks too.
    /// <https://docs.gitlab.com/api/merge_requests/#list-project-merge-requests>
    fn open_mrs(&self) -> Result<Vec<Value>> {
        let query = [("state", "opened"), ("scope", "all")];
        self.all(&["merge_requests"], &query)
    }

    /// The head of a merge request, and when it became that. An older push of the same commit
    /// doesn't count if there was another head in between.
    /// <https://docs.gitlab.com/api/merge_requests/#retrieve-merge-request-diff-versions>
    fn head_since(&self, pr: u64) -> Result<Option<(String, OffsetDateTime)>> {
        let mut versions = self.all(&["merge_requests", &pr.to_string(), "versions"], &[])?;
        versions.sort_by_key(|version| Reverse(version["id"].as_u64()));
        let Some(newest) = versions.first() else {
            return Ok(None);
        };
        let head = text(newest, "/head_commit_sha")?;
        let first = versions
            .iter()
            .take_while(|version| version["head_commit_sha"] == head.as_str())
            .last()
            .unwrap_or(newest);
        let since = moment(first, "/created_at")?.ok_or_else(|| missing("/created_at"))?;
        Ok(Some((head, since)))
    }

    /// The number of an account that isn't blocked. <https://docs.gitlab.com/api/users/>
    fn user_id(&self, login: &str) -> Result<Option<String>> {
        if login.is_empty() {
            return Ok(None);
        }
        let url = with_query(self.http.url(&["users"])?, &[("username", login)]);
        let found = self.http.all(url)?;
        found
            .iter()
            .find(|user| {
                let name = user["username"].as_str().unwrap_or_default();
                name.eq_ignore_ascii_case(login) && user["state"] == "active"
            })
            .map(|user| Ok(whole(user, "/id")?.to_string()))
            .transpose()
    }

    /// Whether the member at this address is at least a Developer.
    fn is_developer(&self, url: &Url) -> Result<bool> {
        match self.http.get(url) {
            Ok(member) => Ok(member.body["state"] == "active"
                && whole(&member.body, "/access_level")? >= DEVELOPER),
            Err(ForgeError::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The pipelines that decide about the merge requests with this head.
    ///
    /// "Pipelines must succeed" looks at one pipeline, and merge request pipelines go first:
    /// <https://docs.gitlab.com/user/project/merge_requests/auto_merge/>. A status that GitLab puts
    /// in another pipeline would block nothing.
    fn targets(&self, sha: &str) -> Result<Vec<Target>> {
        let mut open = self.open_mrs()?;
        open.retain(|mr| mr["sha"] == sha);
        let own: Vec<&Value> = open.iter().filter(|mr| !from_fork(mr)).collect();
        if own.is_empty() && !open.is_empty() {
            return Err(other(format!(
                "GitLab takes no status for {sha}, because its merge request comes from a fork. \
                 Push the branch to `{}` itself and open the merge request from there",
                self.path
            )));
        }
        let mut targets = Vec::new();
        for mr in own {
            let iid = whole(mr, "/iid")?;
            let mr = self.get(&["merge_requests", &iid.to_string()], &[])?;
            let pipeline = &mr["head_pipeline"];
            let ran_on = pipeline["sha"].as_str().unwrap_or_default();
            let target = if self.is_of_head(ran_on, sha)? {
                Target {
                    sha: ran_on.into(),
                    pipeline: Some(whole(pipeline, "/id")?),
                    branch: None,
                }
            } else {
                Target {
                    sha: sha.into(),
                    pipeline: None,
                    branch: Some(text(&mr, "/source_branch")?),
                }
            };
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        if targets.is_empty() {
            targets.push(Target {
                sha: sha.into(),
                pipeline: None,
                branch: None,
            });
        }
        Ok(targets)
    }

    /// Our own commit status is part of the pipeline that it is in, and keeps that running until it
    /// says how the jobs ended. So a pipeline has ended once each of its jobs has. The list of jobs
    /// has those of later stages too, and no commit statuses.
    fn with_end(&self, mut run: WorkflowRun) -> Result<WorkflowRun> {
        if run.status != "completed" {
            let jobs = self.run_jobs(run.id)?;
            if !jobs.is_empty() && jobs.iter().all(|job| job.conclusion.is_some()) {
                run.status = "completed".into();
            }
        }
        Ok(run)
    }

    /// Whether a pipeline's commit is `head`, or a temporary merge of `head` with the target
    /// branch. <https://docs.gitlab.com/ci/pipelines/merged_results_pipelines/>
    fn is_of_head(&self, ran_on: &str, head: &str) -> Result<bool> {
        if ran_on.is_empty() || ran_on == head {
            return Ok(!ran_on.is_empty());
        }
        let commit = match self.get(&["repository", "commits", ran_on], &[]) {
            Err(ForgeError::NotFound) => return Ok(false),
            commit => commit?,
        };
        let parents = commit["parent_ids"].as_array();
        Ok(parents.is_some_and(|parents| parents.len() > 1 && parents.iter().any(|p| p == head)))
    }

    /// The newest `preci/verified` at a target.
    fn current(&self, target: &Target) -> Result<Option<Value>> {
        let pipeline = target.pipeline.map(|id| id.to_string());
        let mut query = vec![("name", CHECK_NAME)];
        query.extend(pipeline.iter().map(|id| ("pipeline_id", id.as_str())));
        query.extend(target.branch.iter().map(|branch| ("ref", branch.as_str())));
        let at = ["repository", "commits", &target.sha, "statuses"];
        let found = self.all(&at, &query)?;
        Ok(found.into_iter().max_by_key(|status| status["id"].as_u64()))
    }

    /// <https://docs.gitlab.com/api/commits/#set-commit-pipeline-status>
    fn put_status(&self, target: &Target, run: &CheckRun) -> Result<u64> {
        let state = run.state.gitlab();
        let description: String = run.title.chars().take(MAX_STATUS_TEXT).collect();
        let details = Some(run.details_url.as_str())
            .filter(|url| url.chars().count() <= MAX_STATUS_TEXT)
            .unwrap_or_default();
        let ours = |status: &Value| {
            let author = status.pointer("/author/username").and_then(Value::as_str);
            status["status"] == state
                && author.is_some_and(|author| author.eq_ignore_ascii_case(&self.user))
        };
        if let Some(now) = self.current(target)?
            && ours(&now)
            // GitLab refuses to change a running status to running. Posting any other one again
            // sends a webhook, which leads back here.
            && (state == "running"
                || (now["description"].as_str().unwrap_or_default() == description
                    && now["target_url"].as_str().unwrap_or_default() == details))
        {
            return whole(&now, "/id");
        }
        let mut body = json!({"state": state, "name": CHECK_NAME, "description": description});
        if !details.is_empty() {
            body["target_url"] = details.into();
        }
        if let Some(pipeline) = target.pipeline {
            body["pipeline_id"] = pipeline.into();
        }
        if let Some(branch) = &target.branch {
            body["ref"] = branch.as_str().into();
        }
        let url = self.url(&["statuses", &target.sha])?;
        let mut tries = 1;
        let posted = loop {
            match self.http.post(&url, &body) {
                // Another update of the same commit is under way.
                Err(ForgeError::Refused { status: 409, .. }) if tries < STATUS_TRIES => {
                    std::thread::sleep(Duration::from_millis(200) * tries);
                    tries += 1;
                }
                // Another job of ours was faster.
                Err(ForgeError::Refused {
                    status: 400,
                    message,
                }) if state == "running" => {
                    break self.current(target)?.filter(|now| ours(now)).ok_or(
                        ForgeError::Refused {
                            status: 400,
                            message,
                        },
                    )?;
                }
                posted => break posted?,
            }
        };
        if posted["status"] != state {
            return Err(other(format!(
                "GitLab shows `{}` for {CHECK_NAME} instead of `{state}`",
                posted["status"].as_str().unwrap_or_default()
            )));
        }
        whole(&posted, "/id")
    }
}

fn with_query(mut url: Url, query: &[(&str, &str)]) -> Url {
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    url
}

/// The source project is null when the fork was deleted.
fn from_fork(mr: &Value) -> bool {
    let from = mr["source_project_id"].as_u64();
    from.is_none() || from != mr["target_project_id"].as_u64()
}

fn login(value: &Value, at: &str) -> String {
    text(value, at).unwrap_or_else(|_| "ghost".into())
}

fn pull_request(mr: &Value) -> Result<PullRequest> {
    Ok(PullRequest {
        number: whole(mr, "/iid")?,
        author: login(mr, "/author/username"),
        head_sha: text(mr, "/sha")?,
        head_ref: text(mr, "/source_branch")?,
        base_ref: text(mr, "/target_branch")?,
        from_fork: from_fork(mr),
        fork_hidden: false,
    })
}

/// <https://docs.gitlab.com/api/pipelines/>
fn pipeline_run(value: &Value) -> Result<WorkflowRun> {
    let status = text(value, "/status")?;
    let ended = matches!(
        status.as_str(),
        // A manual one waits for a person, maybe for ever. Its jobs say what passed.
        "success" | "failed" | "canceled" | "skipped" | "manual"
    );
    Ok(WorkflowRun {
        id: whole(value, "/id")?,
        head_sha: text(value, "/sha")?,
        status: if ended { "completed".into() } else { status },
        path: WORKFLOW.into(),
    })
}

/// A job's end in the words that GitHub has for it, or `None` while it can still go on.
/// <https://docs.gitlab.com/api/jobs/>
fn conclusion(status: &str) -> Option<&'static str> {
    Some(match status {
        "success" => "success",
        "failed" => "failure",
        "canceled" => "cancelled",
        "skipped" => "skipped",
        "manual" => "action_required",
        _ => return None,
    })
}

/// The files of this repo that a CI file includes, or what else it includes.
/// <https://docs.gitlab.com/ci/yaml/#include>
fn includes(text: &str) -> Result<Vec<String>, String> {
    let mut files = Vec::new();
    for document in yaml(text)? {
        let top = match &document {
            Yaml::Null => continue,
            Yaml::Mapping(top) if top.keys().all(Yaml::is_string) => top,
            _ => return Err("isn't a CI file that preci can read".into()),
        };
        // The header of a file can include files too.
        let header = top.get("spec").and_then(|spec| spec.get("include"));
        for value in top.get("include").into_iter().chain(header) {
            included(value, &mut files)?;
        }
    }
    Ok(files)
}

fn included(value: &Yaml, files: &mut Vec<String>) -> Result<(), String> {
    let path = match value {
        Yaml::Null => return Ok(()),
        Yaml::Sequence(list) => return list.iter().try_for_each(|value| included(value, files)),
        Yaml::String(path) => Some(path.as_str()),
        Yaml::Mapping(entry) => {
            let known = |key: &Yaml| matches!(key.as_str(), Some("local" | "rules" | "inputs"));
            let local = entry.get("local").and_then(Yaml::as_str);
            local.filter(|_| entry.keys().all(known))
        }
        _ => None,
    };
    let Some(path) = path else {
        return Err("includes something from outside this repo".into());
    };
    files.push(path_in_repo(path).ok_or_else(|| {
        format!("includes {path}, which isn't the name of one file in this repo")
    })?);
    Ok(())
}

impl Forge for Gitlab {
    fn kind(&self) -> Kind {
        Kind::Gitlab
    }

    fn changed_ci(&self, workflows: &BTreeSet<&str>, tip: &str, head: &str) -> Result<ChangedCi> {
        changed_between(self, workflows, [tip, head], |sha| self.ci_files(sha))
    }

    fn default_branch(&self) -> Result<Branch> {
        let name = text(&self.get(&[], &[])?, "/default_branch")?;
        let branch = self.get(&["repository", "branches", &name], &[])?;
        let sha = text(&branch, "/commit/id")?;
        Ok(Branch { name, sha })
    }

    fn commit_tree(&self, sha: &str) -> Result<Option<String>> {
        // A branch could move between two pages.
        if !is_object_id(sha) {
            return Err(other(format!("`{sha}` isn't a whole commit id")));
        }
        let url = with_query(self.url(&["repository", "tree"])?, &[("ref", sha)]);
        let entries = self.once(&url, true, || {
            Ok(Some(Value::Array(self.http.all(url.clone())?)))
        })?;
        let entries = entries.as_ref().as_ref().and_then(Value::as_array);
        tree_hash(entries.map_or(&[], Vec::as_slice)).map(Some)
    }

    fn merge_base(&self, base: &str, head: &str) -> Result<String> {
        let refs = [("refs[]", base), ("refs[]", head)];
        let url = with_query(self.url(&["repository", "merge_base"])?, &refs);
        let fixed = is_commit(base) && is_commit(head);
        let found = self.once(&url, fixed, || Ok(Some(self.http.get(&url)?.body)))?;
        text(found.as_ref().as_ref().unwrap_or(&Value::Null), "/id")
    }

    /// <https://docs.gitlab.com/api/repositories/#compare-branches-tags-or-commits>
    fn compare(&self, base: &str, head: &str) -> Result<Comparison> {
        // The comparison itself doesn't say where the branch left, or that it has nothing in common
        // with the other.
        let merge_base = self.merge_base(base, head)?;
        let query = [("from", base), ("to", head), ("straight", "false")];
        let url = with_query(self.url(&["repository", "compare"])?, &query);
        let fixed = is_commit(base) && is_commit(head);
        let found = match self.cache.get(url.as_str()).filter(|_| fixed) {
            Some(known) => known,
            None => {
                let found = self.http.get(&url)?.body;
                let size = found.to_string().len();
                let whole = found["compare_timeout"] == false;
                let found = Arc::new(Some(found));
                // Asking again may give the rest.
                if fixed && whole {
                    self.cache.put(url.as_str(), found.clone(), size);
                }
                found
            }
        };
        let found = found.as_ref().as_ref().unwrap_or(&Value::Null);
        let diffs = found["diffs"].as_array().ok_or_else(|| missing("/diffs"))?;
        // `compare_timeout` says that files may be missing.
        if found["compare_timeout"] != false || diffs.len() > MAX_CHANGED {
            return Ok(Comparison {
                merge_base,
                files: None,
            });
        }
        let changed = |diff: &Value| {
            let (old, new) = (text(diff, "/old_path")?, text(diff, "/new_path")?);
            let deleted = diff["deleted_file"]
                .as_bool()
                .ok_or_else(|| missing("/deleted_file"))?;
            Ok(ChangedFile {
                old_path: (old != new).then_some(old),
                path: new,
                deleted,
            })
        };
        Ok(Comparison {
            merge_base,
            files: Some(diffs.iter().map(changed).collect::<Result<_>>()?),
        })
    }

    fn file(&self, path: &str, rev: &str) -> Result<Option<String>> {
        let Some(found) = self.contents(path, rev)? else {
            return Ok(None);
        };
        if found["encoding"] != "base64" {
            return Err(other(format!(
                "GitLab sent `{path}` in an unknown encoding"
            )));
        }
        let content = text(&found, "/content")?.replace(['\n', '\r'], "");
        let bytes = STANDARD.decode(content).map_err(other)?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| other(format!("`{path}` isn't UTF-8 text")))
    }

    fn blob_sha(&self, path: &str, rev: &str) -> Result<Option<String>> {
        self.contents(path, rev)?
            .map(|found| text(&found, "/blob_id"))
            .transpose()
    }

    fn open_prs_for(&self, sha: &str) -> Result<Vec<PullRequest>> {
        let open = self.open_mrs()?;
        let at_head = open.iter().filter(|mr| mr["sha"] == sha);
        at_head.map(pull_request).collect()
    }

    fn open_prs(&self) -> Result<Vec<PullRequest>> {
        self.open_mrs()?.iter().map(pull_request).collect()
    }

    /// Oldest first. GitLab doesn't say which commit an approval was for, so it counts for the head
    /// only if it is newer than the head; otherwise its `commit_id` is empty.
    fn reviews(&self, pr: u64) -> Result<Vec<Review>> {
        let number = pr.to_string();
        // <https://docs.gitlab.com/api/merge_request_approvals/>
        let approvals = self.get(&["merge_requests", &number, "approvals"], &[])?;
        // <https://docs.gitlab.com/api/merge_requests/#list-merge-request-reviewers>
        let reviewers = self.all(&["merge_requests", &number, "reviewers"], &[])?;
        // Read last: a push in between makes consent look old, never new.
        let head = self.head_since(pr)?;
        let given = approvals["approved_by"]
            .as_array()
            .ok_or_else(|| missing("/approved_by"))?;
        let mut approved = Vec::new();
        for approval in given {
            let at = moment(approval, "/approved_at")?;
            let fresh = |since: &OffsetDateTime| at.is_some_and(|at| at > *since);
            let commit = head.as_ref().filter(|(_, since)| fresh(since));
            approved.push((
                at,
                Review {
                    login: login(approval, "/user/username"),
                    state: "APPROVED".into(),
                    commit_id: commit.map(|(sha, _)| sha.clone()).unwrap_or_default(),
                },
            ));
        }
        approved.sort_by_key(|(at, _)| *at);
        let mut reviews: Vec<Review> = approved.into_iter().map(|(_, review)| review).collect();
        // An earlier approval by the same person stays in the list above, so these go last.
        for reviewer in reviewers {
            if reviewer["state"] == "requested_changes" {
                reviews.push(Review {
                    login: login(&reviewer, "/user/username"),
                    state: "CHANGES_REQUESTED".into(),
                    commit_id: head
                        .as_ref()
                        .map(|(sha, _)| sha.clone())
                        .unwrap_or_default(),
                });
            }
        }
        Ok(reviews)
    }

    /// <https://docs.gitlab.com/api/resource_label_events/>
    fn label_appliers(&self, pr: u64, label: &str, head: &str) -> Result<Vec<String>> {
        let number = pr.to_string();
        let at = ["merge_requests", &number, "resource_label_events"];
        let mut events = Vec::new();
        for event in self.all(&at, &[])? {
            // Null when the label was deleted.
            let name = event.pointer("/label/name").and_then(Value::as_str);
            if name.is_some_and(|name| name.eq_ignore_ascii_case(label)) {
                let time = moment(&event, "/created_at")?.ok_or_else(|| missing("/created_at"))?;
                events.push((time, event["id"].as_u64(), event));
            }
        }
        events.sort_by_key(|(time, id, _)| (*time, *id));
        // Read last, for the same reason as in `reviews`.
        let Some((_, since)) = self.head_since(pr)?.filter(|(now, _)| now == head) else {
            return Ok(Vec::new());
        };
        let mut appliers: Vec<String> = Vec::new();
        for (time, _, event) in events {
            match event["action"].as_str() {
                Some("add") if time > since => {
                    if let Ok(login) = text(&event, "/user/username") {
                        appliers.push(login);
                    }
                }
                Some("add") => {}
                _ => appliers.clear(),
            }
        }
        Ok(appliers)
    }

    /// `@org/team` in CODEOWNERS, where `team` may be empty or go deeper. Only direct members count:
    /// <https://docs.gitlab.com/user/project/codeowners/reference/>. Roles such as `@@developer`
    /// aren't groups and grant nothing here.
    fn in_team(&self, org: &str, team: &str, login: &str) -> Result<bool> {
        let group = if team.is_empty() {
            org.to_string()
        } else {
            format!("{org}/{team}")
        };
        let known = |part: &str| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        if !group.split('/').all(known) {
            return Ok(false);
        }
        let Some(id) = self.user_id(login)? else {
            return Ok(false);
        };
        self.is_developer(&self.http.url(&["groups", &group, "members", &id])?)
    }

    /// Groups that the project is in, and those it was shared with as Developer or more:
    /// <https://docs.gitlab.com/user/project/codeowners/reference/>. GitLab also takes groups that
    /// were shared with a parent group. The list may not have those, and then they own nothing here.
    /// <https://docs.gitlab.com/api/projects/#list-all-ancestor-groups>
    fn team_can_own(&self, org: &str, team: &str) -> Result<bool> {
        let group = if team.is_empty() {
            org.to_string()
        } else {
            format!("{org}/{team}")
        };
        let least = DEVELOPER.to_string();
        let query = [("with_shared", "true"), ("shared_min_access_level", &least)];
        let groups = self.all(&["groups"], &query)?;
        Ok(groups
            .iter()
            .filter_map(|found| found["full_path"].as_str())
            .any(|path| path.eq_ignore_ascii_case(&group)))
    }

    /// Also counts members of the groups above. <https://docs.gitlab.com/api/project_members/>
    fn can_write(&self, login: &str) -> Result<bool> {
        let Some(id) = self.user_id(login)? else {
            return Ok(false);
        };
        self.is_developer(&self.url(&["members", "all", &id])?)
    }

    /// Never sure: [`Forge::put_check`] asks what GitLab shows in each pipeline that counts, and
    /// posts only what differs.
    fn shows_check(&self, _existing: Option<u64>, _run: &CheckRun) -> Result<bool> {
        Ok(false)
    }

    /// `existing` isn't needed: GitLab finds the status by its name.
    fn put_check(&self, _existing: Option<u64>, run: &CheckRun) -> Result<u64> {
        let mut id = 0;
        for target in self.targets(&run.sha)? {
            id = self.put_status(&target, run)?;
        }
        Ok(id)
    }

    /// <https://docs.gitlab.com/api/pipelines/#create-a-new-pipeline>
    fn dispatch(&self, workflow: &str, branch: &str, legs: &Value) -> Result<u64> {
        if workflow != WORKFLOW {
            // Not `Other`: nothing was started.
            return Err(ForgeError::Refused {
                status: 400,
                message: format!(
                    "GitLab can't start `{workflow}`: a project has one pipeline, so hosted ids \
                     there look like `{WORKFLOW}/test`"
                ),
            });
        }
        let body = json!({
            "ref": branch,
            "variables": [{"key": "PRECI_LEGS", "value": legs.to_string()}],
        });
        whole(&self.http.post(&self.url(&["pipeline"])?, &body)?, "/id")
    }

    fn run(&self, id: u64) -> Result<WorkflowRun> {
        self.with_end(pipeline_run(
            &self.get(&["pipelines", &id.to_string()], &[])?,
        )?)
    }

    fn runs_at(&self, sha: &str) -> Result<Vec<WorkflowRun>> {
        self.all(&["pipelines"], &[("sha", sha)])?
            .iter()
            // GitLab makes this kind to hold commit statuses, ours included. It has no jobs.
            .filter(|pipeline| pipeline["source"] != "external")
            .map(|pipeline| self.with_end(pipeline_run(pipeline)?))
            .collect()
    }

    fn run_jobs(&self, id: u64) -> Result<Vec<WorkflowJob>> {
        let job = |job: &Value| {
            Ok(WorkflowJob {
                name: text(job, "/name")?,
                conclusion: conclusion(&text(job, "/status")?).map(Into::into),
                started_at: seconds(job, "/started_at")?,
                completed_at: seconds(job, "/finished_at")?,
            })
        };
        self.all(&["pipelines", &id.to_string(), "jobs"], &[])?
            .iter()
            .map(job)
            .collect()
    }
}

// ---- webhooks ----

fn signing_key(token: &str) -> Option<Vec<u8>> {
    let key = STANDARD.decode(token.strip_prefix("whsec_")?).ok()?;
    (!key.is_empty()).then_some(key)
}

/// Whether one of the signatures in `header` (`v1,<base64>`, separated by spaces) is that of
/// `<id>.<timestamp>.<body>`. Compares in constant time.
/// <https://docs.gitlab.com/user/project/integrations/webhooks/#signing-tokens>
pub fn verify_signature(token: &str, id: &str, timestamp: &str, body: &[u8], header: &str) -> bool {
    let Some(key) = signing_key(token) else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC takes keys of any length");
    mac.update(format!("{id}.{timestamp}.").as_bytes());
    mac.update(body);
    header
        .split_ascii_whitespace()
        .filter_map(|signature| STANDARD.decode(signature.strip_prefix("v1,")?).ok())
        .any(|signature| mac.clone().verify_slice(&signature).is_ok())
}

/// `POST /webhooks/gitlab`. The signature is checked on the raw bytes, before anything reads them.
///
/// An event says only which commit to look at again; the facts are then read from the API.
async fn receive(
    State(app): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let header = |name: &str| {
        let value = headers.get(name).and_then(|value| value.to_str().ok());
        value.unwrap_or_default().to_string()
    };
    let id = header("webhook-id");
    let timestamp = header("webhook-timestamp");
    let signature = header("webhook-signature");
    blocking(&app, move |app| {
        let refused = |message: &str, next: &str| {
            ApiError::new(StatusCode::UNAUTHORIZED, "bad_signature", message, next)
        };
        let connection = Connection::load(app)?.filter(|connection| {
            verify_signature(
                &connection.signing_token,
                &id,
                &timestamp,
                &body,
                &signature,
            )
        });
        let Some(connection) = connection else {
            return Err(refused(
                "This webhook isn't signed with the signing token of the connected GitLab.",
                "Set the webhook's signing token to the one given to preci. The secret token \
                 (X-Gitlab-Token) isn't enough, and GitLab before 19.0 can't sign.",
            )
            .into());
        };
        let now = app.clock.now();
        let recent = |sent: i64| now.abs_diff(sent) <= MAX_SKEW_SECONDS;
        if !timestamp.parse().is_ok_and(recent) {
            return Err(refused(
                "This webhook was signed more than 5 minutes ago or in the future.",
                "Check the clocks of this server and of GitLab, then send the webhook again.",
            )
            .into());
        }
        let event = serde_json::from_slice(&body).map_err(|_| unreadable("readable JSON"))?;
        if let Some(job) = job(app, &connection, &event)? {
            queue(app, &id, job, now)?;
        }
        Ok(StatusCode::ACCEPTED)
    })
    .await
}

fn unreadable(what: &str) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "bad_webhook",
        format!("This webhook has no {what}."),
        "If you changed the webhook's custom template in GitLab, remove the template.",
    )
}

/// The commit to evaluate because of this event, if any.
/// <https://docs.gitlab.com/user/project/integrations/webhook_events/>
fn job(app: &App, connection: &Connection, event: &Value) -> anyhow::Result<Option<Job>> {
    let kind = event["object_kind"].as_str().unwrap_or_default();
    let at = match kind {
        "merge_request" => "/object_attributes/last_commit/id",
        "pipeline" => "/object_attributes/sha",
        "push" => "/after",
        _ => return Ok(None),
    };
    let sha = event.pointer(at).and_then(Value::as_str);
    let mut sha = sha
        .filter(|sha| is_object_id(sha))
        .ok_or_else(|| unreadable("commit id"))?
        .to_string();
    // All zeros: the branch was deleted.
    if sha.bytes().all(|digit| digit == b'0') {
        return Ok(None);
    }
    let path = event.pointer("/project/path_with_namespace");
    // On the connected server, whatever address the payload has.
    let repo = path
        .and_then(Value::as_str)
        .and_then(|path| connection.repo(path))
        .ok_or_else(|| unreadable("usable project name"))?;
    // A pipeline for a merge request can run on a temporary merge, which is nobody's head.
    if kind == "pipeline"
        && let Some(iid) = event.pointer("/merge_request/iid").and_then(Value::as_u64)
    {
        let gitlab = Gitlab::for_repo(app, &repo)?;
        let mr = gitlab.get(&["merge_requests", &iid.to_string()], &[]);
        sha = mr.and_then(|mr| text(&mr, "/sha")).map_err(|error| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "gitlab_failed",
                format!("The merge request of this pipeline couldn't be read: {error}."),
                "Send the webhook again from GitLab's list of recent events.",
            )
        })?;
    }
    Ok(Some(Job::Evaluate {
        repo: repo.to_string(),
        sha,
    }))
}

/// Queues the job, unless this webhook was here before: GitLab sends a retry under the same id.
fn queue(app: &App, id: &str, job: Job, now: i64) -> anyhow::Result<()> {
    // GitHub's delivery ids are in the same table.
    let id = format!("gitlab:{id}");
    app.store.tx(&mut |tx| {
        let new = tx.exec(
            "INSERT INTO deliveries (id, event, payload, received_at, handled_at) \
             VALUES ($1, 'gitlab', '', $2, $2) ON CONFLICT DO NOTHING",
            &vals![&id, now],
        )?;
        if new == 0 {
            return Ok(());
        }
        tx.exec(
            "DELETE FROM deliveries WHERE handled_at < $1",
            &vals![now - KEEP_SECONDS],
        )?;
        app.jobs.push(tx, job.clone(), now)
    })
}

// ---- connecting ----

#[derive(Deserialize)]
pub struct ConnectBody {
    pub url: String,
    pub token: String,
    pub signing_token: String,
}

/// Connects a GitLab server, or replaces its tokens. Tries the token before it saves anything.
pub fn connect(app: &App, body: ConnectBody) -> anyhow::Result<()> {
    let mut connection = checked(body)?;
    let http = Http::new(app, &connection)?;
    let ask = |what: &str| http.get(&http.url(&[what])?).map(|reply| reply.body);
    let user = ask("user").and_then(|user| text(&user, "/username"));
    let version = ask("version").and_then(|version| text(&version, "/version"));
    connection.user = user.map_err(cannot_use)?;
    let version = version.map_err(cannot_use)?;
    let major = version.split('.').next().and_then(|n| n.parse().ok());
    if major.is_none_or(|major: u64| major < MIN_VERSION) {
        return Err(bad_setting(
            format!("This server runs GitLab {version}, which can't sign its webhooks."),
            "Update GitLab to 19.0 or later.",
        )
        .into());
    }
    let saved = serde_json::to_string(&connection)?;
    settings::set(app.store.as_ref(), SETTING, &saved)?;
    Ok(())
}

fn bad_setting(message: impl Into<String>, next: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "bad_gitlab", message, next)
}

fn cannot_use(error: ForgeError) -> ApiError {
    match error {
        ForgeError::Refused { status, .. } => bad_setting(
            format!("GitLab refused the access token ({status})."),
            "Create an access token with the `api` scope for a user who is at least a Developer \
             in the projects, then try again.",
        ),
        ForgeError::Unavailable | ForgeError::RateLimited { .. } => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "gitlab_failed",
            "GitLab couldn't be reached at this address, or it is busy.",
            "Check that this server can open the address, then try again.",
        ),
        ForgeError::NotFound => bad_setting(
            "There is no GitLab API at this address.",
            "Enter the address of GitLab's start page, such as https://gitlab.com.",
        ),
        error => bad_setting(
            format!("GitLab can't be used: {error}."),
            "Enter the address of GitLab's start page, such as https://gitlab.com.",
        ),
    }
}

/// The settings, if they can work. No message repeats a secret.
fn checked(body: ConnectBody) -> Result<Connection, ApiError> {
    let bad_url = || {
        bad_setting(
            "This isn't an address that a GitLab server can have.",
            "Enter only the scheme and host, such as https://gitlab.com. A GitLab in a folder of \
             another site isn't supported.",
        )
    };
    let url = Url::parse(body.url.trim()).map_err(|_| bad_url())?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    if !plain {
        return Err(bad_url());
    }
    if let Some(port) = url.port()
        && RepoName::parse(&format!("{url}group/app")).is_none()
    {
        return Err(bad_setting(
            format!(
                "This address has a port of its own, port {port}. preci doesn't support that, because the names of repos have no port."
            ),
            "Serve GitLab on the usual port, 443 for https, and enter that address.",
        ));
    }
    let connection = Connection {
        url: url.as_str().trim_end_matches('/').to_string(),
        token: body.token,
        signing_token: body.signing_token,
        user: String::new(),
    };
    // A name must read the same with the address around it and without.
    let repo = connection.repo("group/app").ok_or_else(bad_url)?;
    if RepoName::parse(&repo.to_string()).as_ref() != Some(&repo) {
        return Err(bad_url());
    }
    if matches!(repo.host(), "github.com" | "bitbucket.org") {
        return Err(bad_setting(
            format!("{} isn't a GitLab server.", repo.host()),
            "Enter the address of your GitLab, such as https://gitlab.com.",
        ));
    }
    if connection.token.is_empty() || !connection.token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(bad_setting(
            "This isn't a GitLab access token.",
            "Paste the token again, without spaces or line breaks.",
        ));
    }
    // A short key could be guessed. GitLab generates longer ones.
    if signing_key(&connection.signing_token).is_none_or(|key| key.len() < 16) {
        return Err(bad_setting(
            "This isn't a signing token.",
            "In the webhook's settings in GitLab, select Generate signing token and copy it. It \
             starts with `whsec_`.",
        ));
    }
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(mode: &str, id: &str, name: &str) -> Value {
        json!({"mode": mode, "id": id, "name": name})
    }

    #[test]
    fn tree_hash_works_for_both_kinds_of_ids() {
        // From `git mktree` in a repo of each kind. GitLab lists folders first, git doesn't.
        for (blob, folder, whole) in [
            (
                "f3a34851d44d6b97c90fbb99dd3d18c261b9a237",
                "ad8c97eda6f1178f1b4384cf7ae28cc9a6fed74c",
                "cea1d5d250d09c0f92c47a42773b794f97725a53",
            ),
            (
                "c56bb082433561cd8027deff1d2a5094b26fac2b002480fdf7c7844c6cc2e349",
                "5167aff5e400b7f301ab964574e62321982f8eef060eb27ceb8af48d3bd6b3ff",
                "3f9f26ac44845235f87a7f0bd99d880a673e4fde9f910f8a40caa8f0dd724fee",
            ),
        ] {
            let file = entry("100644", blob, "foo.c");
            assert_eq!(tree_hash(std::slice::from_ref(&file)).unwrap(), folder);
            let folder = entry("040000", folder, "foo");
            assert_eq!(tree_hash(&[folder, file]).unwrap(), whole);
        }
    }

    #[test]
    fn tree_hash_refuses_what_it_does_not_know() {
        let id = "f3a34851d44d6b97c90fbb99dd3d18c261b9a237";
        let good = entry("100644", id, "a");
        assert!(tree_hash(std::slice::from_ref(&good)).is_ok());
        for bad in [
            entry("100664", id, "b"),
            entry("40000", id, "b"),
            entry("", id, "b"),
            entry("100644", &id[..39], "b"),
            entry("100644", &"a".repeat(64), "b"),
            entry("100644", id, ""),
            entry("100644", id, "b/c"),
            entry("100644", id, "caf\u{fffd}"),
            // Twice, as when a list shifts between two pages.
            entry("100644", id, "a"),
            entry("040000", id, "a"),
            json!({"mode": "100644", "name": "b"}),
        ] {
            assert!(tree_hash(&[good.clone(), bad.clone()]).is_err(), "{bad}");
        }
        assert!(tree_hash(&[]).is_err());
    }
}
