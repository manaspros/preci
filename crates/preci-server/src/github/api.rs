//! REST calls. Response shapes: <https://docs.github.com/en/rest?apiVersion=2026-03-10>

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use preci_core::repo_name::RepoName;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::{Rfc2822, Rfc3339};
use ureq::http;
use ureq::tls::TlsConfig;
use url::Url;

use super::app_auth::{Credentials, Installation};
use super::cache::{Cache, is_commit};
use super::{
    Branch, CHECK_NAME, ChangedFile, CheckRun, CheckState, Comparison, Folder, Github, GithubError,
    Result, Review, WorkflowJob, WorkflowRun,
};
use crate::App;
use crate::app::PullRequest;
use crate::clock::Clock;
use crate::vals;

const NEWEST_API: &str = "2026-03-10";
/// The only version of GitHub Enterprise Server before 3.21. What we read is the same in both, except
/// that starting a workflow may not say which run it started.
/// <https://docs.github.com/en/rest/about-the-rest-api/breaking-changes>
const OLDEST_API: &str = "2022-11-28";
/// How long the answer of `GET /versions` is used, so that an upgraded server is noticed.
const VERSION_SECONDS: i64 = 3600;
/// How long a run that GitHub started without naming it may take to appear.
const APPEAR_SECONDS: u32 = 60;
const LOOK_EVERY: Duration = Duration::from_secs(2);
const VERSION_HEADER: &str = "x-github-api-version";
const JSON: &str = "application/vnd.github+json";
/// Answers with one object for files and folders alike, also for files over 1 MB.
const OBJECT: &str = "application/vnd.github.object+json";
/// Answers with what a team may do in a repo. Otherwise GitHub says only that it may do something.
const TEAM_REPO: &str = "application/vnd.github.v3.repository+json";
/// Answers with only the commit id.
const SHA: &str = "application/vnd.github.sha";
const MAX_REPLY: u64 = 64 * 1024 * 1024;
/// GitHub allows 65535 characters. Counting bytes stays below that.
const MAX_SUMMARY: usize = 65_535;
/// With 100 items a page, far more than any list we read. Stops a list that never ends.
const MAX_PAGES: usize = 100;
/// GitHub lists no more files than this in a comparison, all on the first page, and doesn't say when
/// it left some out. <https://docs.github.com/en/rest/commits/commits#compare-two-commits>
const MAX_COMPARED: usize = 300;
/// The same for a folder. <https://docs.github.com/en/rest/repos/contents#get-repository-content>
const MAX_ENTRIES: usize = 1000;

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
            // A renamed repo answers with a redirect on the same host.
            .redirect_auth_headers(ureq::config::RedirectAuthHeaders::SameHost)
            .tls_config(tls)
            .build()
            .into()
    })
}

#[derive(Clone, Copy)]
pub(super) enum Auth<'a> {
    None,
    Bearer(&'a str),
}

/// Sends requests to one API address and sorts the failures.
pub(super) struct Http {
    base: Url,
    clock: Arc<dyn Clock>,
    cache: Arc<Cache>,
}

pub(super) struct Reply {
    status: u16,
    next: Option<String>,
    /// GitHub's clock when it answered.
    date: Option<i64>,
    body: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Result<Value> {
        serde_json::from_slice(&self.body)
            .map_err(|error| GithubError::other(format!("GitHub's answer isn't JSON: {error}")))
    }
}

impl Http {
    pub fn new(app: &App) -> Result<Self> {
        Ok(Self {
            base: Url::parse(&app.urls.github_api).map_err(GithubError::other)?,
            clock: app.clock.clone(),
            cache: app.forge_cache.clone(),
        })
    }

    pub fn base(&self) -> &str {
        self.base.as_str()
    }

    pub fn now(&self) -> i64 {
        self.clock.now()
    }

    /// The address of an endpoint. Each segment is escaped, so none can name another endpoint.
    pub fn url(&self, segments: &[&str]) -> Result<Url> {
        if segments.iter().any(|s| matches!(*s, "" | "." | "..")) {
            return Err(GithubError::other(format!(
                "`{}` isn't a name on GitHub",
                segments.join("/")
            )));
        }
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| GithubError::other("the GitHub API address has no path"))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    /// The newest API version that both sides know. Only GitHub Enterprise Server, whose API is
    /// always under `/api/v3`, has to be asked.
    fn version(&self) -> Result<&'static str> {
        if !self.base.path().trim_end_matches('/').ends_with("/api/v3") {
            return Ok(NEWEST_API);
        }
        let now = self.now();
        let known = *self.cache.api_version();
        if let Some((version, until)) = known
            && until > now
        {
            return Ok(version);
        }
        let version = self.ask_version()?;
        *self.cache.api_version() = Some((version, now + VERSION_SECONDS));
        Ok(version)
    }

    fn ask_version(&self) -> Result<&'static str> {
        let url = self.url(&["versions"])?;
        let request = Self::request(Auth::None, "GET", &url, JSON)
            .body(())
            .map_err(GithubError::other)?;
        let offered = match self.finish(&url, agent().run(request)) {
            Ok(reply) => reply.json()?,
            // The docs list this endpoint for github.com only, and private mode wants a login for it.
            // Every release so far knows the oldest version.
            Err(error @ (GithubError::NotFound | GithubError::Refused { .. })) => {
                tracing::info!("{url} doesn't list the API versions ({error}); using {OLDEST_API}");
                return Ok(OLDEST_API);
            }
            Err(error) => return Err(error),
        };
        let offered: Vec<&str> = offered
            .as_array()
            .ok_or_else(|| missing("versions"))?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        [NEWEST_API, OLDEST_API]
            .into_iter()
            .find(|version| offered.contains(version))
            .ok_or_else(|| {
                GithubError::other(format!(
                    "the GitHub at {} offers the API versions {}, and this preci-server needs \
                     {NEWEST_API} or {OLDEST_API}. Install a preci-server release that knows one of \
                     them, or correct PRECI_GITHUB_API_URL if the address is wrong",
                    self.base(),
                    offered.join(", ")
                ))
            })
    }

    pub fn get(&self, auth: Auth, url: Url) -> Result<Reply> {
        self.get_as(auth, url, JSON)
    }

    fn get_as(&self, auth: Auth, url: Url, accept: &str) -> Result<Reply> {
        let request = Self::request(auth, "GET", &url, accept)
            .header(VERSION_HEADER, self.version()?)
            .body(())
            .map_err(GithubError::other)?;
        self.finish(&url, agent().run(request))
    }

    pub fn write(&self, auth: Auth, method: &str, url: Url, body: &Value) -> Result<Reply> {
        let request = Self::request(auth, method, &url, JSON)
            .header(VERSION_HEADER, self.version()?)
            .header("content-type", "application/json")
            .body(body.to_string())
            .map_err(GithubError::other)?;
        // Following a redirect could turn a write into a read.
        let request = agent()
            .configure_request(request)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build();
        self.finish(&url, agent().run(request))
    }

    fn request(auth: Auth, method: &str, url: &Url, accept: &str) -> http::request::Builder {
        let request = http::Request::builder()
            .method(method)
            .uri(url.as_str())
            .header("accept", accept);
        match auth {
            Auth::None => request,
            Auth::Bearer(token) => request.header("authorization", format!("Bearer {token}")),
        }
    }

    fn finish(
        &self,
        url: &Url,
        response: Result<http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<Reply> {
        let unreachable = |error: ureq::Error| {
            tracing::warn!("no answer from {}: {error}", url.path());
            GithubError::Unavailable
        };
        let mut response = response.map_err(unreachable)?;
        let status = response.status().as_u16();
        let header = |name: &str| response.headers().get(name)?.to_str().ok();
        let next = header("link").and_then(next_link).map(Into::into);
        let date = header("date")
            .and_then(|date| OffsetDateTime::parse(date, &Rfc2822).ok())
            .map(OffsetDateTime::unix_timestamp);
        let wait = self.rate_limit_end(status, &header);
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_REPLY)
            .read_to_vec()
            .map_err(unreachable)?;
        if (200..300).contains(&status) {
            return Ok(Reply {
                status,
                next,
                date,
                body,
            });
        }
        let message = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|body| Some(body["message"].as_str()?.to_string()))
            .unwrap_or_default();
        // A secondary limit may say so only in words. GitHub asks for at least a minute then.
        let limited =
            status == 429 || (status == 403 && message.to_ascii_lowercase().contains("rate limit"));
        if let Some(until) = wait.or(limited.then(|| self.now() + 60)) {
            return Err(GithubError::RateLimited { until });
        }
        Err(match status {
            404 | 410 => GithubError::NotFound,
            500.. => {
                tracing::warn!("GitHub answered {status} to {}: {message}", url.path());
                GithubError::Unavailable
            }
            _ => GithubError::Refused { status, message },
        })
    }

    /// When a rate limit ends, if the headers say there is one.
    /// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api#exceeding-the-rate-limit>
    fn rate_limit_end<'a>(
        &self,
        status: u16,
        header: &impl Fn(&str) -> Option<&'a str>,
    ) -> Option<i64> {
        if status != 403 && status != 429 {
            return None;
        }
        let now = self.now();
        let number = |name| header(name)?.parse::<i64>().ok();
        let until = if let Some(wait) = number("retry-after") {
            now.saturating_add(wait)
        } else if number("x-ratelimit-remaining") == Some(0) {
            number("x-ratelimit-reset")?
        } else {
            return None;
        };
        Some(until.max(now + 1))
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

fn missing(at: &str) -> GithubError {
    GithubError::other(format!("GitHub's answer has no `{at}`"))
}

pub(super) fn text(value: &Value, at: &str) -> Result<String> {
    let found = value.pointer(at).and_then(Value::as_str);
    found.map(Into::into).ok_or_else(|| missing(at))
}

pub(super) fn whole(value: &Value, at: &str) -> Result<u64> {
    let found = value.pointer(at).and_then(Value::as_u64);
    found.ok_or_else(|| missing(at))
}

/// A time as Unix seconds; `None` for null.
pub(super) fn seconds(value: &Value, at: &str) -> Result<Option<i64>> {
    let Some(found) = value.pointer(at).and_then(Value::as_str) else {
        return Ok(None);
    };
    OffsetDateTime::parse(found, &Rfc3339)
        .map(|time| Some(time.unix_timestamp()))
        .map_err(|_| GithubError::other(format!("GitHub's `{at}` isn't a time: {found}")))
}

/// Someone whose account is gone is null in the API and "ghost" on the website.
fn login(value: &Value, at: &str) -> String {
    text(value, at).unwrap_or_else(|_| "ghost".into())
}

fn pull_request(value: &Value) -> Result<PullRequest> {
    // Null when the fork was deleted.
    let from = value
        .pointer("/head/repo/full_name")
        .and_then(Value::as_str);
    let into = text(value, "/base/repo/full_name")?;
    Ok(PullRequest {
        number: whole(value, "/number")?,
        author: login(value, "/user/login"),
        head_sha: text(value, "/head/sha")?,
        head_ref: text(value, "/head/ref")?,
        base_ref: text(value, "/base/ref")?,
        from_fork: from.is_none_or(|from| !from.eq_ignore_ascii_case(&into)),
        fork_hidden: false,
    })
}

/// The workflow file of a run.
fn workflow_path(run: &Value) -> Result<String> {
    // GitHub may add the ref: `.github/workflows/ci.yml@main`.
    let path = text(run, "/path")?;
    Ok(path.split('@').next().unwrap_or_default().to_string())
}

fn workflow_run(value: &Value) -> Result<WorkflowRun> {
    Ok(WorkflowRun {
        id: whole(value, "/id")?,
        head_sha: text(value, "/head_sha")?,
        // Null is allowed, and isn't "completed".
        status: text(value, "/status").unwrap_or_default(),
        path: workflow_path(value)?,
    })
}

/// What a run must look like to be the one that we are about to start.
struct Expected {
    /// `.github/workflows/<file>`.
    path: String,
    branch: String,
    head: String,
    /// The login of our App.
    bot: String,
    /// GitHub's clock before the start.
    since: i64,
    /// Runs that were there before.
    older: HashSet<u64>,
}

impl Expected {
    /// Whether everything but who started it is right. A field that is missing or can't be read is a
    /// no.
    fn fits(&self, run: &Value) -> bool {
        let is = |at: &str, wanted: &str| run.pointer(at).and_then(Value::as_str) == Some(wanted);
        is("/event", "workflow_dispatch")
            && is("/head_sha", &self.head)
            && is("/head_branch", &self.branch)
            && workflow_path(run).is_ok_and(|path| path == self.path)
            && matches!(seconds(run, "/created_at"), Ok(Some(at)) if at >= self.since)
            && whole(run, "/id").is_ok_and(|id| !self.older.contains(&id))
    }

    /// Who else started `run`. Empty if it was our App. No person's login has brackets.
    fn strangers(&self, run: &Value) -> Vec<String> {
        ["/actor/login", "/triggering_actor/login"]
            .into_iter()
            .map(|at| text(run, at).unwrap_or_else(|_| "nobody GitHub names".into()))
            .filter(|login| *login != self.bot)
            .collect()
    }
}

impl CheckState {
    /// `status` and `conclusion` in GitHub's words.
    fn words(self) -> (&'static str, Option<&'static str>) {
        match self {
            Self::InProgress => ("in_progress", None),
            Self::Success => ("completed", Some("success")),
            Self::Failure => ("completed", Some("failure")),
            Self::ActionRequired => ("completed", Some("action_required")),
        }
    }
}

impl Github {
    /// The App on `owner/name`, or on a full name such as `github.com/owner/name`.
    pub fn for_repo(app: &App, slug: &str) -> Result<Github> {
        let repo = RepoName::parse(slug)
            .ok_or_else(|| GithubError::other(format!("`{slug}` isn't the name of a repo")))?;
        let (owner, name) = repo.slug().split_once('/').unwrap_or_default();
        let credentials = Credentials::load(app.store.as_ref())
            .map_err(GithubError::other)?
            .ok_or(GithubError::NotRegistered)?;
        let github = Github {
            http: Http::new(app)?,
            installation: Installation {
                credentials,
                owner: owner.into(),
                name: name.into(),
            },
            store: app.store.clone(),
            repo: slug.into(),
            cache: app.forge_cache.clone(),
        };
        github
            .installation
            .token(&github.http, &github.cache.tokens)?;
        Ok(github)
    }

    /// Runs `call` with a token, and once more with a new one if GitHub refuses the first.
    fn authorized(&self, call: impl Fn(Auth) -> Result<Reply>) -> Result<Reply> {
        let tokens = &self.cache.tokens;
        let token = self.installation.token(&self.http, tokens)?;
        match call(Auth::Bearer(&token)) {
            Err(GithubError::Refused { status: 401, .. }) => {
                self.installation.forget(&self.http, tokens, &token);
                let token = self.installation.token(&self.http, tokens)?;
                call(Auth::Bearer(&token))
            }
            reply => reply,
        }
    }

    /// The address of something in this repo.
    fn url(&self, rest: &[&str]) -> Result<Url> {
        let mut segments = vec!["repos", &self.installation.owner, &self.installation.name];
        segments.extend(rest);
        self.http.url(&segments)
    }

    fn get(&self, url: &Url) -> Result<Value> {
        self.authorized(|auth| self.http.get(auth, url.clone()))?
            .json()
    }

    /// Asks for something that `fixed` commits name, once. `None` if there is no such thing.
    fn once(
        &self,
        url: &Url,
        fixed: bool,
        ask: impl Fn(Auth) -> Result<Reply>,
    ) -> Result<Arc<Option<Value>>> {
        if fixed && let Some(known) = self.cache.get(url.as_str()) {
            return Ok(known);
        }
        let (found, size) = match self.authorized(ask) {
            Ok(reply) => (Some(reply.json()?), reply.body.len()),
            Err(GithubError::NotFound) => (None, 0),
            Err(error) => return Err(error),
        };
        let found = Arc::new(found);
        // A commit may still arrive, so its absence isn't kept here.
        if fixed && found.is_some() {
            self.cache.put(url.as_str(), found.clone(), size);
        }
        Ok(found)
    }

    /// Every item of a list. `field` holds the list when the answer isn't one itself.
    fn all(&self, mut url: Url, field: Option<&str>) -> Result<Vec<Value>> {
        url.query_pairs_mut().append_pair("per_page", "100");
        let mut items = Vec::new();
        for _ in 0..MAX_PAGES {
            let reply = self.authorized(|auth| self.http.get(auth, url.clone()))?;
            let mut body = reply.json()?;
            let page = match field {
                Some(field) => body[field].take(),
                None => body,
            };
            match page {
                Value::Array(page) => items.extend(page),
                _ => return Err(missing(field.unwrap_or("list"))),
            }
            let Some(next) = reply.next else {
                return Ok(items);
            };
            let next = Url::parse(&next).map_err(GithubError::other)?;
            // The token goes along, so the next page must be at the same place.
            if next.origin() != url.origin() {
                return Err(GithubError::other(format!(
                    "GitHub's next page is on another host: {next}"
                )));
            }
            url = next;
        }
        Err(GithubError::other(format!(
            "the list at {} doesn't end",
            url.path()
        )))
    }

    pub fn default_branch(&self) -> Result<Branch> {
        let name = text(&self.get(&self.url(&[])?)?, "/default_branch")?;
        let branch = self.get(&self.url(&["branches", &name])?)?;
        let sha = text(&branch, "/commit/sha")?;
        Ok(Branch { name, sha })
    }

    pub fn commit_tree(&self, sha: &str) -> Result<String> {
        let url = self.url(&["git", "commits", sha])?;
        let found = self.once(&url, is_commit(sha), |auth| {
            self.http.get(auth, url.clone())
        })?;
        text(
            found.as_ref().as_ref().ok_or(GithubError::NotFound)?,
            "/tree/sha",
        )
    }

    /// `base` and `head` are commits or branches. `head` may be a commit of a fork.
    pub fn merge_base(&self, base: &str, head: &str) -> Result<String> {
        Ok(self.compare(base, head)?.merge_base)
    }

    /// Where `head` left `base`, and the files it changed since. `NotFound` also when the two have
    /// no commit in common.
    pub fn compare(&self, base: &str, head: &str) -> Result<Comparison> {
        let mut url = self.url(&["compare", &format!("{base}...{head}")])?;
        // The commits in between aren't needed.
        url.query_pairs_mut().append_pair("per_page", "1");
        let fixed = is_commit(base) && is_commit(head);
        let found = self.once(&url, fixed, |auth| self.http.get(auth, url.clone()))?;
        let found = found.as_ref().as_ref().ok_or(GithubError::NotFound)?;
        let files = found["files"].as_array().ok_or_else(|| missing("files"))?;
        let changed = |file: &Value| {
            Ok(ChangedFile {
                path: text(file, "/filename")?,
                old_path: text(file, "/previous_filename").ok(),
                deleted: file["status"] == "removed",
            })
        };
        Ok(Comparison {
            merge_base: text(found, "/merge_base_commit/sha")?,
            files: (files.len() < MAX_COMPARED)
                .then(|| files.iter().map(changed).collect())
                .transpose()?,
        })
    }

    /// The text of a file, or `None` if the commit has no such file.
    pub fn file(&self, path: &str, rev: &str) -> Result<Option<String>> {
        let Some(found) = self.contents(path, rev)? else {
            return Ok(None);
        };
        if found["encoding"] != "base64" {
            return Err(GithubError::other(format!(
                "`{path}` is too large to read through GitHub's API"
            )));
        }
        let content = text(&found, "/content")?.replace(['\n', '\r'], "");
        let bytes = STANDARD.decode(content).map_err(GithubError::other)?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| GithubError::other(format!("`{path}` isn't UTF-8 text")))
    }

    /// The git id of a file's content, or `None` if the commit has no such file.
    pub fn blob_sha(&self, path: &str, rev: &str) -> Result<Option<String>> {
        self.contents(path, rev)?
            .map(|found| text(&found, "/sha"))
            .transpose()
    }

    /// What is in a folder, without its subfolders' contents. Empty if the commit has no such
    /// folder.
    pub fn folder(&self, path: &str, rev: &str) -> Result<Folder> {
        let object = self.object(path, rev)?;
        let Some(found) = object
            .as_ref()
            .as_ref()
            .filter(|found| found["type"] == "dir")
        else {
            return Ok(Folder {
                entries: BTreeMap::new(),
                complete: true,
            });
        };
        let entries = found["entries"]
            .as_array()
            .ok_or_else(|| missing("entries"))?;
        let entry = |entry: &Value| {
            let is_folder = entry["type"] == "dir";
            Ok((text(entry, "/name")?, (text(entry, "/sha")?, is_folder)))
        };
        Ok(Folder {
            complete: entries.len() < MAX_ENTRIES,
            entries: entries.iter().map(entry).collect::<Result<_>>()?,
        })
    }

    fn contents(&self, path: &str, rev: &str) -> Result<Option<Value>> {
        let found = self.object(path, rev)?;
        Ok(found
            .as_ref()
            .clone()
            .filter(|found| found["type"] == "file"))
    }

    fn object(&self, path: &str, rev: &str) -> Result<Arc<Option<Value>>> {
        let mut segments = vec!["contents"];
        segments.extend(path.split('/'));
        let mut url = self.url(&segments)?;
        url.query_pairs_mut().append_pair("ref", rev);
        let found = self.once(&url, is_commit(rev), |auth| {
            self.http.get_as(auth, url.clone(), OBJECT)
        })?;
        if found.is_none() {
            // A missing commit is a 404 too. Only a commit that is there can lack a file.
            self.must_exist(rev)?;
            if is_commit(rev) {
                self.cache.put(url.as_str(), found.clone(), 0);
            }
        }
        Ok(found)
    }

    fn must_exist(&self, rev: &str) -> Result<()> {
        let url = self.url(&["commits", rev])?;
        match self.authorized(|auth| self.http.get_as(auth, url.clone(), SHA)) {
            Ok(_) => Ok(()),
            Err(GithubError::Refused { status: 422, .. }) => Err(GithubError::NotFound),
            Err(error) => Err(error),
        }
    }

    /// Only PRs whose current head is `sha`.
    ///
    /// Reads every open PR. `/commits/{sha}/pulls` is shorter, but it leaves out open PRs once the
    /// commit is on the default branch.
    pub fn open_prs_for(&self, sha: &str) -> Result<Vec<PullRequest>> {
        let mut prs = self.open_prs()?;
        prs.retain(|pr| pr.head_sha == sha);
        Ok(prs)
    }

    /// Every open PR, from forks too. An error on any page is an error, never a shorter list.
    pub fn open_prs(&self) -> Result<Vec<PullRequest>> {
        let mut url = self.url(&["pulls"])?;
        url.query_pairs_mut().append_pair("state", "open");
        self.all(url, None)?.iter().map(pull_request).collect()
    }

    /// Oldest first.
    pub fn reviews(&self, pr: u64) -> Result<Vec<Review>> {
        self.all(self.url(&["pulls", &pr.to_string(), "reviews"])?, None)?
            .iter()
            .map(|review| {
                Ok(Review {
                    login: login(review, "/user/login"),
                    state: text(review, "/state")?,
                    // Null when the commit is gone, so it matches no head.
                    commit_id: text(review, "/commit_id").unwrap_or_default(),
                })
            })
            .collect()
    }

    pub fn has_label(&self, pr: u64, label: &str) -> Result<bool> {
        let labels = self.all(self.url(&["issues", &pr.to_string(), "labels"])?, None)?;
        Ok(labels
            .iter()
            .filter_map(|found| found["name"].as_str())
            .any(|name| name.eq_ignore_ascii_case(label)))
    }

    /// `team` is the team's slug, as in `@org/slug`. An invitation that isn't accepted doesn't count.
    pub fn in_team(&self, org: &str, team: &str, login: &str) -> Result<bool> {
        let url = self
            .http
            .url(&["orgs", org, "teams", team, "memberships", login])?;
        match self.get(&url) {
            Ok(member) => Ok(member["state"] == "active"),
            Err(GithubError::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Whether GitHub takes a team for a code owner: everyone in the org can see it, and it has
    /// write access to this repo itself. Its members' own access isn't enough.
    /// <https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/customizing-your-repository/about-code-owners#codeowners-syntax>
    pub fn team_can_own(&self, org: &str, team: &str) -> Result<bool> {
        let (owner, name) = (&self.installation.owner, &self.installation.name);
        let found = match self.get(&self.http.url(&["orgs", org, "teams", team])?) {
            Ok(found) => found,
            Err(GithubError::NotFound) => return Ok(false),
            Err(error) => return Err(error),
        };
        if text(&found, "/privacy")? == "secret" {
            return Ok(false);
        }
        let url = self
            .http
            .url(&["orgs", org, "teams", team, "repos", owner, name])?;
        match self.authorized(|auth| self.http.get_as(auth, url.clone(), TEAM_REPO)) {
            Ok(reply) => Ok(reply.json()?["permissions"]["push"] == true),
            Err(GithubError::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn can_write(&self, login: &str) -> Result<bool> {
        let url = self.url(&["collaborators", login, "permission"])?;
        match self.get(&url) {
            // GitHub maps `maintain` and custom roles onto these.
            Ok(found) => Ok(found["permission"] == "admin" || found["permission"] == "write"),
            Err(GithubError::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Whether the check run `id` of `preci/verified` on the commit `sha` is in this state on GitHub.
    pub fn shows_check(&self, sha: &str, id: u64, state: CheckState) -> Result<bool> {
        let (status, conclusion) = state.words();
        let mut url = self.url(&["commits", sha, "check-runs"])?;
        url.query_pairs_mut()
            .append_pair("check_name", CHECK_NAME)
            .append_pair("filter", "all");
        let found = self.all(url, Some("check_runs"))?;
        Ok(found.iter().any(|run| {
            run["id"] == id && run["status"] == status && run["conclusion"].as_str() == conclusion
        }))
    }

    /// Posts `preci/verified`, or updates the run `existing`. Returns the id of the run that now
    /// counts: it is a new one if GitHub no longer has `existing` or didn't take the change.
    pub fn put_check_run(&self, existing: Option<u64>, run: &CheckRun) -> Result<u64> {
        let (status, conclusion) = run.state.words();
        let mut summary = run.summary.as_str();
        if summary.len() > MAX_SUMMARY {
            let fits = (0..=MAX_SUMMARY)
                .rev()
                .find(|end| summary.is_char_boundary(*end));
            summary = &summary[..fits.unwrap_or_default()];
        }
        let mut body = json!({
            "name": CHECK_NAME,
            "status": status,
            "details_url": run.details_url,
            "output": {"title": run.title, "summary": summary},
        });
        if let Some(conclusion) = conclusion {
            body["conclusion"] = conclusion.into();
        }
        let took =
            |reply: &Value| reply["status"] == status && reply["conclusion"].as_str() == conclusion;
        if let Some(id) = existing {
            let url = self.url(&["check-runs", &id.to_string()])?;
            match self.authorized(|auth| self.http.write(auth, "PATCH", url.clone(), &body)) {
                Ok(reply) if took(&reply.json()?) => return Ok(id),
                Ok(_) | Err(GithubError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        body["head_sha"] = run.sha.as_str().into();
        let url = self.url(&["check-runs"])?;
        let reply = self
            .authorized(|auth| self.http.write(auth, "POST", url.clone(), &body))?
            .json()?;
        if !took(&reply) {
            return Err(GithubError::other(format!(
                "GitHub didn't set the check to {}",
                conclusion.unwrap_or(status)
            )));
        }
        whole(&reply, "/id")
    }

    /// Starts `workflow` (a file name) on `branch` and returns the workflow run id. GitHub takes the
    /// branch's newest commit, so check the run's `head_sha`.
    ///
    /// GitHub Enterprise Server may not say which run it started. Then this waits up to a minute for
    /// the run to appear. `NotFound`, `Refused`, `RateLimited` and `NotStartedYet` mean that nothing
    /// was started. After any other error it may have been.
    pub fn dispatch(&self, workflow: &str, branch: &str, legs: &Value) -> Result<u64> {
        let file = workflow.rsplit('/').next().unwrap_or(workflow);
        let expected = if self.http.version()? == OLDEST_API {
            let expected = self.expect_run(workflow, file, branch);
            Some(expected.map_err(|error| match error {
                GithubError::Unavailable | GithubError::Other(_) => GithubError::NotStartedYet {
                    until: self.http.now() + 60,
                    why: error.to_string(),
                },
                error => error,
            })?)
        } else {
            None
        };
        let url = self.url(&["actions", "workflows", file, "dispatches"])?;
        // Inputs are strings.
        let body = json!({"ref": branch, "inputs": {"preci_legs": legs.to_string()}});
        let until = self.http.now() + i64::from(APPEAR_SECONDS);
        let reply = self.authorized(|auth| self.http.write(auth, "POST", url.clone(), &body))?;
        match expected {
            Some(expected) if reply.status == 204 => self.find_run(&expected, until),
            _ if reply.status == 204 => Err(GithubError::other(
                "this GitHub starts workflows without saying which run it started",
            )),
            _ => whole(&reply.json()?, "/workflow_run_id"),
        }
    }

    /// What the run will look like. Nothing is started yet.
    fn expect_run(&self, workflow: &str, file: &str, branch: &str) -> Result<Expected> {
        let url = self.url(&["branches", branch])?;
        let reply = match self.authorized(|auth| self.http.get(auth, url.clone())) {
            // As when the start itself names a branch that isn't there.
            Err(GithubError::NotFound) => {
                return Err(GithubError::Refused {
                    status: 422,
                    message: format!("No ref found for: {branch}"),
                });
            }
            reply => reply?,
        };
        let since = reply.date.ok_or_else(|| missing("Date header"))?;
        let head = text(&reply.json()?, "/commit/sha")?;

        // The caller's own row is one of these. The run of another could appear at any time, and
        // nothing on a run says which start it came from.
        let unanswered = self
            .store
            .query(
                "SELECT id FROM hosted_runs \
                 WHERE repo = $1 AND sha = $2 AND workflow = $3 AND run_id IS NULL",
                &vals![&self.repo, &head, workflow],
            )
            .map_err(GithubError::other)?;
        if unanswered.len() > 1 {
            return Err(GithubError::NotStartedYet {
                until: self.http.now() + 60,
                why: format!("an earlier start of {workflow} at {head} has no run id"),
            });
        }

        let older = self
            .started_runs(&head)?
            .iter()
            .map(|run| whole(run, "/id"))
            .collect::<Result<_>>()?;
        Ok(Expected {
            path: format!(".github/workflows/{file}"),
            branch: branch.into(),
            head,
            bot: self.bot(),
            since,
            older,
        })
    }

    /// The login under which our App acts.
    pub(crate) fn bot(&self) -> String {
        format!("{}[bot]", self.installation.credentials.slug)
    }

    /// Waits for the run that was just started. If two could be it, takes neither.
    fn find_run(&self, expected: &Expected, until: i64) -> Result<u64> {
        let what = format!("{} at {}", expected.path, expected.head);
        let began = Instant::now();
        let mut actors = BTreeSet::new();
        let unrecognised = |why: String, actors: &BTreeSet<String>| {
            let mut why = format!("GitHub started {what}, but {why}");
            let actors: Vec<String> = actors.iter().take(5).cloned().collect();
            if !actors.is_empty() {
                why += &format!(
                    ". Runs that fit otherwise were started by {}, and only those of {} count",
                    actors.join(", "),
                    expected.bot
                );
            }
            Err(GithubError::Unrecognised { why, actors })
        };
        loop {
            // The real time too, in case the clock is set back.
            let last = self.http.now() >= until
                || began.elapsed() >= Duration::from_secs(APPEAR_SECONDS.into());
            match self.started_runs(&expected.head) {
                Ok(runs) => {
                    let mut fitting = Vec::new();
                    for run in runs.iter().filter(|run| expected.fits(run)) {
                        let strangers = expected.strangers(run);
                        if !strangers.is_empty() {
                            actors.extend(strangers);
                            continue;
                        }
                        let id = whole(run, "/id")?;
                        if !self.is_taken(id)? {
                            fitting.push(id);
                        }
                    }
                    match fitting.as_slice() {
                        [] => {}
                        [id] => return Ok(*id),
                        _ => {
                            return unrecognised(
                                format!("more than one run could be it: {fitting:?}"),
                                &actors,
                            );
                        }
                    }
                }
                Err(GithubError::Unavailable) => {}
                Err(error) => {
                    return unrecognised(format!("looking for the run failed: {error}"), &actors);
                }
            }
            if last {
                return unrecognised(
                    format!("no run of it appeared within {APPEAR_SECONDS} seconds"),
                    &actors,
                );
            }
            std::thread::sleep(LOOK_EVERY);
        }
    }

    /// The runs at `head` that `workflow_dispatch` started, by anyone.
    fn started_runs(&self, head: &str) -> Result<Vec<Value>> {
        let mut url = self.url(&["actions", "runs"])?;
        url.query_pairs_mut()
            .append_pair("head_sha", head)
            .append_pair("event", "workflow_dispatch");
        self.all(url, Some("workflow_runs"))
    }

    /// Whether another start already has this run.
    fn is_taken(&self, run_id: u64) -> Result<bool> {
        let id = i64::try_from(run_id).map_err(GithubError::other)?;
        let rows = self
            .store
            .query(
                "SELECT id FROM hosted_runs WHERE repo = $1 AND run_id = $2",
                &vals![&self.repo, id],
            )
            .map_err(GithubError::other)?;
        Ok(!rows.is_empty())
    }

    pub fn run(&self, id: u64) -> Result<WorkflowRun> {
        workflow_run(&self.get(&self.url(&["actions", "runs", &id.to_string()])?)?)
    }

    /// Every run whose head is `sha`. Used only in stage `report`.
    pub fn runs_at(&self, sha: &str) -> Result<Vec<WorkflowRun>> {
        let mut url = self.url(&["actions", "runs"])?;
        url.query_pairs_mut().append_pair("head_sha", sha);
        self.all(url, Some("workflow_runs"))?
            .iter()
            .map(workflow_run)
            .collect()
    }

    /// The jobs of a run's latest attempt, across all pages.
    pub fn run_jobs(&self, id: u64) -> Result<Vec<WorkflowJob>> {
        self.all(
            self.url(&["actions", "runs", &id.to_string(), "jobs"])?,
            Some("jobs"),
        )?
        .iter()
        .map(|job| {
            Ok(WorkflowJob {
                name: text(job, "/name")?,
                conclusion: job["conclusion"].as_str().map(Into::into),
                started_at: seconds(job, "/started_at")?,
                completed_at: seconds(job, "/completed_at")?,
            })
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::next_link;

    #[test]
    fn next_link_is_found_in_any_position() {
        let header = r#"<https://api.github.com/r/1/issues?page=2>; rel="prev", <https://api.github.com/r/1/issues?page=4>; rel="next", <https://api.github.com/r/1/issues?page=9>; rel="last""#;
        assert_eq!(
            next_link(header),
            Some("https://api.github.com/r/1/issues?page=4")
        );
        assert_eq!(next_link(r#"<https://x.test/?page=1>; rel="first""#), None);
        assert_eq!(next_link(""), None);
    }
}
