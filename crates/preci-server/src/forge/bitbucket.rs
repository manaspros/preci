//! Bitbucket Cloud: API client and webhooks.
//!
//! Endpoints and response shapes: <https://api.bitbucket.org/swagger.json>. Where Bitbucket differs
//! from GitHub in what the decisions rest on:
//! - It has no tree hash, no PR labels and no way to read who is in a group.
//! - It gives only the first 12 characters of a commit in pull requests, so the rest is looked up.
//! - An approval stays when the branch moves and doesn't name a commit, so the commit is taken from
//!   the pull request's activity.
//! - Anyone who may post a build status can post ours, so the check can't be pinned.
//!
//! The token is a workspace access token, sent as `Authorization: Bearer`:
//! <https://support.atlassian.com/bitbucket-cloud/docs/using-workspace-access-tokens/>

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result as AnyResult;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use preci_core::repo_name::RepoName;
use serde_json::{Value, json};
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
    Branch, Cache, ChangedFile, CheckRun, CheckState, Comparison, Result, Review, WorkflowJob,
    WorkflowRun, is_commit,
};
use crate::http::{ApiError, blocking};
use crate::jobs::Job;
use crate::settings;

pub(super) const HOST: &str = "bitbucket.org";
const API: &str = "https://api.bitbucket.org/2.0";

const WORKSPACE: &str = "bitbucket_workspace";
const TOKEN: &str = "bitbucket_token";
const WEBHOOK_SECRET: &str = "bitbucket_webhook_secret";
/// Only tests set it.
const API_URL: &str = "bitbucket_api_url";

/// The key of our build status. A second post with the same key replaces the first:
/// <https://developer.atlassian.com/cloud/bitbucket/rest/api-group-commit-statuses/>
pub const CHECK_KEY: &str = "preci-verified";
/// Bitbucket Cloud refuses a longer key.
pub const MAX_KEY: usize = 40;
const _: () = assert!(CHECK_KEY.len() <= MAX_KEY);

/// The custom pipeline in `bitbucket-pipelines.yml` that runs what a laptop didn't.
const PIPELINE: &str = "preci";
const PIPELINE_FILE: &str = "bitbucket-pipelines.yml";
/// As many changed files as GitHub lists, so both forges decide alike.
const MAX_CHANGED: usize = 300;
const MAX_REPLY: u64 = 64 * 1024 * 1024;
/// Stops a list that never ends.
const MAX_PAGES: usize = 100;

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
            .redirect_auth_headers(ureq::config::RedirectAuthHeaders::SameHost)
            .tls_config(tls)
            .build()
            .into()
    })
}

/// One repo on Bitbucket Cloud. It holds the token, so it has no `Debug`.
pub struct Bitbucket {
    base: Url,
    token: String,
    workspace: String,
    repo: String,
    clock: Arc<dyn Clock>,
    cache: Arc<Cache>,
}

/// The connected workspace, in lower case. `None` if there is none.
pub(crate) fn workspace(app: &App) -> AnyResult<Option<String>> {
    let get = |key: &str| settings::get(app.store.as_ref(), key);
    let token = get(TOKEN)?;
    Ok(get(WORKSPACE)?
        .filter(|_| token.is_some())
        .map(|name| name.to_ascii_lowercase()))
}

fn other(why: impl std::fmt::Display) -> ForgeError {
    ForgeError::Other(why.to_string())
}

fn missing(at: &str) -> ForgeError {
    other(format!("Bitbucket's answer has no `{at}`"))
}

fn text(value: &Value, at: &str) -> Result<String> {
    let found = value.pointer(at).and_then(Value::as_str);
    found.map(Into::into).ok_or_else(|| missing(at))
}

fn time_at(value: &Value, at: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value.pointer(at)?.as_str()?, &Rfc3339).ok()
}

/// Who an account is. Bitbucket has no unique user name, so this is the account's UUID, without the
/// braces: <https://developer.atlassian.com/cloud/bitbucket/bitbucket-api-changes-gdpr/>
fn login(user: &Value) -> Option<String> {
    let uuid = user["uuid"].as_str()?;
    Some(uuid.trim_matches(['{', '}']).to_string())
}

fn is_full_sha(hash: &str) -> bool {
    hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Bitbucket {
    /// The client for a repo of the connected workspace.
    pub fn for_repo(app: &App, repo: &RepoName) -> Result<Self> {
        let full = repo.to_string();
        let parts = full
            .strip_prefix(HOST)
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(|slug| slug.split_once('/'));
        let Some((workspace, name)) = parts else {
            return Err(other(format!("`{full}` isn't a repo on {HOST}")));
        };
        let get = |key: &str| settings::get(app.store.as_ref(), key).map_err(other);
        let (Some(connected), Some(token)) = (get(WORKSPACE)?, get(TOKEN)?) else {
            return Err(ForgeError::NotRegistered);
        };
        if !connected.eq_ignore_ascii_case(workspace) {
            return Err(ForgeError::NotInstalled);
        }
        let api = get(API_URL)?.unwrap_or_else(|| API.into());
        Ok(Self {
            base: Url::parse(&api).map_err(other)?,
            token,
            workspace: workspace.into(),
            repo: name.into(),
            clock: app.clock.clone(),
            cache: app.forge_cache.clone(),
        })
    }

    /// The address of an endpoint. Each segment is escaped, so none can name another endpoint.
    fn url(&self, segments: &[&str]) -> Result<Url> {
        if segments.iter().any(|s| matches!(*s, "" | "." | "..")) {
            return Err(other(format!(
                "`{}` isn't a name on Bitbucket",
                segments.join("/")
            )));
        }
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| other("the Bitbucket API address has no path"))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    /// The address of something in this repo.
    fn repo_url(&self, rest: &[&str]) -> Result<Url> {
        let mut segments = vec!["repositories", &self.workspace, &self.repo];
        segments.extend(rest);
        self.url(&segments)
    }

    /// Sends one request and returns the body of a good answer.
    fn send(&self, method: &str, url: &Url, body: Option<&Value>) -> Result<Vec<u8>> {
        let mut request = http::Request::builder()
            .method(method)
            .uri(url.as_str())
            .header("authorization", format!("Bearer {}", self.token));
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let response = match body {
            None => agent().run(request.body(()).map_err(other)?),
            // Following a redirect could turn a write into a read.
            Some(body) => {
                let request = request.body(body.to_string()).map_err(other)?;
                let request = agent()
                    .configure_request(request)
                    .max_redirects(0)
                    .max_redirects_will_error(false)
                    .build();
                agent().run(request)
            }
        };
        let unreachable = |error: ureq::Error| {
            tracing::warn!("no answer from {}: {error}", url.path());
            ForgeError::Unavailable
        };
        let mut response = response.map_err(unreachable)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok());
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_REPLY)
            .read_to_vec()
            .map_err(unreachable)?;
        if (200..300).contains(&status) {
            return Ok(body);
        }
        let message = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|body| Some(body["error"]["message"].as_str()?.to_string()))
            .unwrap_or_default()
            .replace(&self.token, "<token>");
        Err(match status {
            404 => ForgeError::NotFound,
            // <https://support.atlassian.com/bitbucket-cloud/docs/api-request-limits/>
            429 => ForgeError::RateLimited {
                until: self.clock.now() + retry_after.unwrap_or(60).max(1),
            },
            500.. => {
                tracing::warn!("Bitbucket answered {status} to {}: {message}", url.path());
                ForgeError::Unavailable
            }
            _ => ForgeError::Refused { status, message },
        })
    }

    fn get(&self, url: &Url) -> Result<Value> {
        serde_json::from_slice(&self.send("GET", url, None)?)
            .map_err(|error| other(format!("Bitbucket's answer isn't JSON: {error}")))
    }

    /// Hands each page of a list to `take` until it returns `false` or the list ends.
    fn pages(&self, mut url: Url, mut take: impl FnMut(&[Value]) -> Result<bool>) -> Result<()> {
        for _ in 0..MAX_PAGES {
            let body = self.get(&url)?;
            let values = body["values"].as_array().ok_or_else(|| missing("values"))?;
            if !take(values)? {
                return Ok(());
            }
            let Some(next) = body["next"].as_str() else {
                return Ok(());
            };
            let next = Url::parse(next).map_err(other)?;
            // The token goes along, so the next page must be at the same place.
            if next.origin() != url.origin() {
                return Err(other(format!(
                    "Bitbucket's next page is on another host: {next}"
                )));
            }
            url = next;
        }
        Err(other(format!("the list at {} doesn't end", url.path())))
    }

    /// Every item of a list, `size` at a time.
    fn all(&self, mut url: Url, size: u32) -> Result<Vec<Value>> {
        url.query_pairs_mut()
            .append_pair("pagelen", &size.to_string());
        let mut items = Vec::new();
        self.pages(url, |page| {
            items.extend_from_slice(page);
            Ok(true)
        })?;
        Ok(items)
    }

    /// The whole id of a commit of this repo or of a fork, `full_name` being `workspace/repo`.
    fn resolve(&self, full_name: &str, hash: &str) -> Result<String> {
        let (workspace, repo) = full_name
            .split_once('/')
            .ok_or_else(|| missing("full_name"))?;
        let url = self.url(&["repositories", workspace, repo, "commit", hash])?;
        let full = text(&self.get(&url)?, "/hash")?;
        if !is_full_sha(&full) || !full.starts_with(&hash.to_ascii_lowercase()) {
            return Err(other("Bitbucket answered with another commit"));
        }
        Ok(full)
    }

    /// The whole id of the head of a PR from `source`, and whether that fork is hidden from us: its
    /// repo is `None` once it was deleted, or the token can't read it. Bitbucket often has the commit
    /// of such a PR in this repo too. `None` when it doesn't, since nothing can be said there then.
    fn head_of(&self, source: Option<&str>, hash: &str) -> Result<Option<(String, bool)>> {
        let own = self.own_name();
        if let Some(source) = source {
            match self.resolve(source, hash) {
                Err(ForgeError::NotFound | ForgeError::Refused { status: 403, .. })
                    if !source.eq_ignore_ascii_case(&own) => {}
                found => return found.map(|head| Some((head, false))),
            }
        }
        match self.resolve(&own, hash) {
            Ok(head) => Ok(Some((head, true))),
            Err(ForgeError::NotFound) => {
                tracing::warn!(
                    "commit {hash} of a pull request in {own} can't be checked: its fork was deleted or can't be read"
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn own_name(&self) -> String {
        format!("{}/{}", self.workspace, self.repo)
    }

    /// The open PRs, or only those whose head is `wanted`. One whose whole head can't be told is left
    /// out: see [`Self::head_of`].
    fn listed(&self, wanted: Option<&str>) -> Result<Vec<PullRequest>> {
        // Only open ones without a `state`.
        let open = self.all(self.repo_url(&["pullrequests"])?, 50)?;
        let mut found = Vec::new();
        for pr in &open {
            let short = text(pr, "/source/commit/hash")?;
            // Cheap, and saves looking up the head of every other PR.
            if wanted.is_some_and(|sha| short.len() < 7 || !sha.starts_with(&short)) {
                continue;
            }
            // Null when the fork was deleted.
            let source = pr
                .pointer("/source/repository/full_name")
                .and_then(Value::as_str);
            let into = text(pr, "/destination/repository/full_name")?;
            let from_fork = source.is_none_or(|source| !source.eq_ignore_ascii_case(&into));
            let Some((head, fork_hidden)) = self.head_of(source, &short)? else {
                continue;
            };
            if wanted.is_some_and(|sha| sha != head) {
                continue;
            }
            found.push(PullRequest {
                number: pr["id"].as_u64().ok_or_else(|| missing("id"))?,
                author: login(&pr["author"]).unwrap_or_else(|| "ghost".into()),
                head_sha: head,
                head_ref: text(pr, "/source/branch/name")?,
                base_ref: text(pr, "/destination/branch/name")?,
                from_fork,
                fork_hidden,
            });
        }
        Ok(found)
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

    /// What a file is at a commit, or `None` if the commit has no such file.
    fn source(&self, path: &str, rev: &str) -> Result<Option<Vec<u8>>> {
        // The path of a file has no room for a name with slashes, so a branch is looked up first.
        let tip = match rev.strip_prefix("refs/heads/") {
            Some(branch) => {
                let found = self.get(&self.repo_url(&["refs", "branches", branch])?)?;
                Some(text(&found, "/target/hash")?)
            }
            None => None,
        };
        let rev = tip.as_deref().unwrap_or(rev);
        let mut segments = vec!["src", rev];
        segments.extend(path.split('/'));
        let url = self.repo_url(&segments)?;
        let found = self.once(&url, is_commit(rev), || {
            let content = self.read(path, rev, &url)?;
            Ok(content.map(|bytes| STANDARD.encode(bytes).into()))
        })?;
        let encoded = found.as_ref().as_ref().and_then(Value::as_str);
        encoded
            .map(|text| STANDARD.decode(text).map_err(other))
            .transpose()
    }

    fn read(&self, path: &str, rev: &str, url: &Url) -> Result<Option<Vec<u8>>> {
        let mut meta = url.clone();
        meta.query_pairs_mut().append_pair("format", "meta");
        let meta = match self.get(&meta) {
            Ok(meta) => meta,
            // A missing commit is a 404 too. Only a commit that is there can lack a file.
            Err(ForgeError::NotFound) => {
                self.get(&self.repo_url(&["commit", rev])?)?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if meta["type"] != "commit_file" {
            return Ok(None);
        }
        // The answer for such a file is a redirect to other storage, not its content.
        if meta["attributes"].to_string().contains("\"lfs\"") {
            return Err(other(format!(
                "`{path}` is stored in Git LFS, which preci can't read"
            )));
        }
        self.send("GET", url, None).map(Some)
    }

    /// The pipeline with this build number. The API finds a pipeline only by its UUID, so the list
    /// is read newest first.
    fn pipeline(&self, id: u64) -> Result<Value> {
        let mut url = self.repo_url(&["pipelines"])?;
        url.query_pairs_mut()
            .append_pair("sort", "-created_on")
            .append_pair("pagelen", "100");
        let mut found = None;
        self.pages(url, |page| {
            found = page.iter().find(|p| p["build_number"] == id).cloned();
            let older = page
                .iter()
                .any(|p| p["build_number"].as_u64().is_some_and(|n| n < id));
            Ok(found.is_none() && !older)
        })?;
        found.ok_or(ForgeError::NotFound)
    }

    fn workflow_run(&self, pipeline: &Value) -> Result<WorkflowRun> {
        let state = text(pipeline, "/state/name")?;
        let mut head_sha = text(pipeline, "/target/commit/hash")?;
        if !is_full_sha(&head_sha) {
            head_sha = self.resolve(&self.own_name(), &head_sha)?;
        }
        Ok(WorkflowRun {
            id: pipeline["build_number"]
                .as_u64()
                .ok_or_else(|| missing("build_number"))?,
            head_sha,
            status: state.to_ascii_lowercase(),
            path: PIPELINE_FILE.into(),
        })
    }
}

fn state_word(state: CheckState) -> &'static str {
    match state {
        CheckState::InProgress => "INPROGRESS",
        CheckState::Success => "SUCCESSFUL",
        CheckState::Failure | CheckState::ActionRequired => "FAILED",
    }
}

/// A step's result in the words the decisions know. Only `SUCCESSFUL` is a pass, and only `FAILED`
/// counts against a device in a spot check: the others can be the runner's fault.
fn conclusion(result: &str) -> &'static str {
    match result {
        "SUCCESSFUL" => "success",
        "FAILED" => "failure",
        "ERROR" => "error",
        "STOPPED" | "EXPIRED" => "cancelled",
        "NOT_RUN" => "skipped",
        _ => "unknown",
    }
}

fn job(step: &Value) -> Result<WorkflowJob> {
    let seconds = |at| time_at(step, at).map(OffsetDateTime::unix_timestamp);
    Ok(WorkflowJob {
        // `name` isn't in the OpenAPI file, but the step has it:
        // <https://support.atlassian.com/bitbucket-cloud/kb/obtaining-step-names-as-environment-variables-in-bitbucket-cloud-pipelines/>
        name: text(step, "/name").or_else(|_| text(step, "/uuid"))?,
        conclusion: (step["state"]["name"] == "COMPLETED").then(|| {
            conclusion(step["state"]["result"]["name"].as_str().unwrap_or_default()).to_string()
        }),
        started_at: seconds("/started_on"),
        completed_at: seconds("/completed_on"),
    })
}

/// The id git gives a file with this content. Bitbucket doesn't tell it, and returns files as they
/// are stored.
fn blob_id(content: &[u8]) -> String {
    let mut data = format!("blob {}\0", content.len()).into_bytes();
    data.extend_from_slice(content);
    hex::encode(sha1(data))
}

/// SHA-1 (RFC 3174), only to name content as git does. Nothing is signed or trusted by it.
fn sha1(mut data: Vec<u8>) -> [u8; 20] {
    let bits = (data.len() as u64).wrapping_mul(8);
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bits.to_be_bytes());
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    for block in data.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a82_7999),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, next);
        }
        for (sum, value) in h.iter_mut().zip([a, b, c, d, e]) {
            *sum = sum.wrapping_add(value);
        }
    }
    let mut out = [0; 20];
    for (bytes, value) in out.chunks_exact_mut(4).zip(h) {
        bytes.copy_from_slice(&value.to_be_bytes());
    }
    out
}

/// The files of this repo that a pipelines file imports from, or what else it imports.
/// <https://support.atlassian.com/bitbucket-cloud/docs/share-pipelines-configurations/>
fn imports(text: &str) -> Result<Vec<String>, String> {
    let mut files = Vec::new();
    for document in yaml(text)? {
        let mut sources = BTreeSet::new();
        let listed = document
            .get("definitions")
            .and_then(|definitions| definitions.get("imports"));
        if let Some(listed) = listed.filter(|listed| !listed.is_null()) {
            let listed = listed
                .as_mapping()
                .ok_or("lists its imports in a way that preci can't read")?;
            for (name, source) in listed {
                let source = source.as_str().unwrap_or_default();
                let file = path_in_repo(source).ok_or_else(|| {
                    format!("imports {source}, which isn't a file in this repo's commit")
                })?;
                files.push(file);
                sources.extend(name.as_str());
            }
        }
        check_imports(&document, &sources)?;
    }
    Ok(files)
}

/// Whether every `import:` takes from one of `sources`.
fn check_imports(value: &Yaml, sources: &BTreeSet<&str>) -> Result<(), String> {
    match value {
        Yaml::Sequence(list) => list.iter().try_for_each(|v| check_imports(v, sources)),
        Yaml::Mapping(map) => map.iter().try_for_each(|(key, value)| {
            if key == "import" {
                let from = value.as_str().and_then(|from| from.rsplit_once('@'));
                if from.is_none_or(|(_, source)| !sources.contains(source)) {
                    return Err("imports a pipeline from outside this repo".into());
                }
            }
            check_imports(value, sources)
        }),
        Yaml::Tagged(_) => Err("has a tag that preci can't read".into()),
        _ => Ok(()),
    }
}

impl Forge for Bitbucket {
    fn kind(&self) -> Kind {
        Kind::Bitbucket
    }

    fn changed_ci(&self, workflows: &BTreeSet<&str>, tip: &str, head: &str) -> Result<ChangedCi> {
        changed_between(self, workflows, [tip, head], |sha| -> Result<CiFiles> {
            follow(self, PIPELINE_FILE, sha, imports)
        })
    }

    fn default_branch(&self) -> Result<Branch> {
        let name = text(&self.get(&self.repo_url(&[])?)?, "/mainbranch/name")?;
        let branch = self.get(&self.repo_url(&["refs", "branches", &name])?)?;
        let sha = text(&branch, "/target/hash")?;
        Ok(Branch { name, sha })
    }

    /// `None`: the API has no tree hash. The commit is still looked up, so that one that isn't
    /// there is an error.
    fn commit_tree(&self, sha: &str) -> Result<Option<String>> {
        self.get(&self.repo_url(&["commit", sha])?)?;
        Ok(None)
    }

    fn merge_base(&self, base: &str, head: &str) -> Result<String> {
        let url = self.repo_url(&["merge-base", &format!("{base}..{head}")])?;
        let fixed = is_commit(base) && is_commit(head);
        let found = self.once(&url, fixed, || self.get(&url).map(Some))?;
        text(found.as_ref().as_ref().unwrap_or(&Value::Null), "/hash")
    }

    fn compare(&self, base: &str, head: &str) -> Result<Comparison> {
        // The list of files doesn't say where the branch left, or that it has nothing in common with
        // the other.
        let merge_base = self.merge_base(base, head)?;
        // The first commit is the one with the changes, the opposite of `git diff`. `topic` compares
        // it with where it left the other.
        let mut url = self.repo_url(&["diffstat", &format!("{head}..{base}")])?;
        url.query_pairs_mut()
            .append_pair("topic", "true")
            .append_pair("pagelen", "100");
        let fixed = is_commit(base) && is_commit(head);
        let found = self.once(&url, fixed, || {
            let mut entries = Vec::new();
            self.pages(url.clone(), |page| {
                entries.extend_from_slice(page);
                Ok(entries.len() <= MAX_CHANGED)
            })?;
            Ok(Some(Value::Array(entries)))
        })?;
        let entries = found.as_ref().as_ref().and_then(Value::as_array);
        let entries = entries.ok_or_else(|| missing("values"))?;
        if entries.len() > MAX_CHANGED {
            return Ok(Comparison {
                merge_base,
                files: None,
            });
        }
        let changed = |entry: &Value| {
            // `old` is null for a new file, and `new` for one that is gone.
            let side = |side: &str| entry[side]["path"].as_str().map(str::to_string);
            let (old, new) = (side("old"), side("new"));
            Ok(ChangedFile {
                deleted: new.is_none(),
                old_path: old.clone().filter(|_| new.is_some() && old != new),
                path: new.or(old).ok_or_else(|| missing("path"))?,
            })
        };
        Ok(Comparison {
            merge_base,
            files: Some(entries.iter().map(changed).collect::<Result<_>>()?),
        })
    }

    fn file(&self, path: &str, rev: &str) -> Result<Option<String>> {
        let Some(bytes) = self.source(path, rev)? else {
            return Ok(None);
        };
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| other(format!("`{path}` isn't UTF-8 text")))
    }

    fn blob_sha(&self, path: &str, rev: &str) -> Result<Option<String>> {
        Ok(self.source(path, rev)?.map(|bytes| blob_id(&bytes)))
    }

    fn open_prs_for(&self, sha: &str) -> Result<Vec<PullRequest>> {
        self.listed(Some(sha))
    }

    fn open_prs(&self) -> Result<Vec<PullRequest>> {
        self.listed(None)
    }

    /// An approval counts for the commit that the pull request had when it was given. An update
    /// at the same moment leaves that open, so then it counts for none.
    fn reviews(&self, pr: u64) -> Result<Vec<Review>> {
        let number = pr.to_string();
        let found = self.get(&self.repo_url(&["pullrequests", &number])?)?;
        let participants = found["participants"]
            .as_array()
            .ok_or_else(|| missing("participants"))?;
        if participants
            .iter()
            .all(|p| p["state"].is_null() && p["approved"] != true)
        {
            return Ok(Vec::new());
        }
        let url = self.repo_url(&["pullrequests", &number, "activity"])?;
        let activity = self.all(url, 50)?;
        let updates: Vec<(OffsetDateTime, &str)> = activity
            .iter()
            .filter_map(|entry| {
                let hash = entry.pointer("/update/source/commit/hash")?.as_str()?;
                Some((time_at(entry, "/update/date")?, hash))
            })
            .collect();
        let approved_at = |who: &str| {
            activity
                .iter()
                .filter(|entry| login(&entry["approval"]["user"]).as_deref() == Some(who))
                .filter_map(|entry| time_at(entry, "/approval/date"))
                .max()
        };
        let source = found
            .pointer("/source/repository/full_name")
            .and_then(Value::as_str);
        let mut whole: HashMap<&str, String> = HashMap::new();
        let mut reviews = Vec::new();
        for participant in participants {
            let Some(who) = login(&participant["user"]) else {
                continue;
            };
            if participant["state"] == "changes_requested" {
                reviews.push(Review {
                    login: who,
                    state: "CHANGES_REQUESTED".into(),
                    commit_id: String::new(),
                });
            } else if participant["approved"] == true {
                let then = approved_at(&who).and_then(|at| {
                    let (when, hash) = updates
                        .iter()
                        .filter(|(when, _)| *when <= at)
                        .max_by_key(|(when, _)| *when)?;
                    (*when < at).then_some(*hash)
                });
                let commit_id = match then {
                    None => String::new(),
                    Some(short) => match whole.get(short) {
                        Some(full) => full.clone(),
                        None => {
                            let full = match self.head_of(source, short) {
                                Ok(Some((full, _))) => full,
                                // A commit that a force push removed matches no head.
                                Ok(None) | Err(ForgeError::NotFound) => String::new(),
                                Err(error) => return Err(error),
                            };
                            whole.insert(short, full.clone());
                            full
                        }
                    },
                };
                reviews.push(Review {
                    login: who,
                    state: "APPROVED".into(),
                    commit_id,
                });
            }
        }
        Ok(reviews)
    }

    /// Bitbucket has no PR labels, so only an approval can override.
    fn label_appliers(&self, _pr: u64, _label: &str, _head: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Nobody: the API doesn't say who is in a group. The groups API of version 1.0 is gone:
    /// <https://support.atlassian.com/bitbucket-cloud/docs/groups-endpoint/>
    fn in_team(&self, _org: &str, _team: &str, _login: &str) -> Result<bool> {
        Ok(false)
    }

    fn team_can_own(&self, _org: &str, _team: &str) -> Result<bool> {
        Ok(false)
    }

    /// Needs a token with `repository:admin`.
    fn can_write(&self, who: &str) -> Result<bool> {
        // It goes into a query, so only what a UUID or account id has.
        if who.is_empty()
            || !who
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
        {
            return Ok(false);
        }
        let mut url = self.url(&[
            "workspaces",
            &self.workspace,
            "permissions",
            "repositories",
            &self.repo,
        ])?;
        url.query_pairs_mut()
            .append_pair("q", &format!("user.uuid=\"{{{who}}}\""));
        Ok(self.all(url, 100)?.iter().any(|found| {
            login(&found["user"]).as_deref() == Some(who)
                && (found["permission"] == "admin" || found["permission"] == "write")
        }))
    }

    /// Anyone who may post a build status can replace ours.
    /// <https://developer.atlassian.com/cloud/bitbucket/rest/api-group-commit-statuses/>
    fn shows_check(&self, _existing: Option<u64>, run: &CheckRun) -> Result<bool> {
        let url = self.repo_url(&["commit", &run.sha, "statuses", "build", CHECK_KEY])?;
        match self.get(&url) {
            Ok(shown) => Ok(shown["state"] == state_word(run.state)),
            Err(ForgeError::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Returns 0: a build status is found by its key.
    fn put_check(&self, _existing: Option<u64>, run: &CheckRun) -> Result<u64> {
        let body = json!({
            "key": CHECK_KEY,
            "state": state_word(run.state),
            "name": crate::github::CHECK_NAME,
            "description": run.title,
            "url": run.details_url,
        });
        let url = self.repo_url(&["commit", &run.sha, "statuses", "build"])?;
        self.send("POST", &url, Some(&body))?;
        Ok(0)
    }

    /// Starts the custom pipeline `preci` at the branch's newest commit, and returns its build
    /// number. `workflow` is `bitbucket-pipelines.yml` or empty: a repo has no other.
    fn dispatch(&self, workflow: &str, branch: &str, legs: &Value) -> Result<u64> {
        if !matches!(workflow, "" | PIPELINE_FILE) {
            return Err(ForgeError::Refused {
                status: 400,
                message: format!(
                    "Bitbucket can't start `{workflow}`: a repo has one pipelines file, so hosted \
                     ids there look like `{PIPELINE_FILE}/test`"
                ),
            });
        }
        let head = self.get(&self.repo_url(&["refs", "branches", branch])?)?;
        let body = json!({
            "target": {
                "type": "pipeline_ref_target",
                "ref_type": "branch",
                "ref_name": branch,
                "commit": {"type": "commit", "hash": text(&head, "/target/hash")?},
                "selector": {"type": "custom", "pattern": PIPELINE},
            },
            "variables": [{"key": "PRECI_LEGS", "value": legs.to_string()}],
        });
        let url = self.repo_url(&["pipelines"])?;
        let reply = self.send("POST", &url, Some(&body))?;
        let reply: Value = serde_json::from_slice(&reply).map_err(other)?;
        reply["build_number"]
            .as_u64()
            .ok_or_else(|| missing("build_number"))
    }

    fn run(&self, id: u64) -> Result<WorkflowRun> {
        self.workflow_run(&self.pipeline(id)?)
    }

    fn runs_at(&self, sha: &str) -> Result<Vec<WorkflowRun>> {
        let mut url = self.repo_url(&["pipelines"])?;
        url.query_pairs_mut()
            .append_pair("target.commit.hash", sha)
            .append_pair("sort", "-created_on");
        let mut runs = Vec::new();
        for pipeline in self.all(url, 100)? {
            let run = self.workflow_run(&pipeline)?;
            if run.head_sha == sha {
                runs.push(run);
            }
        }
        Ok(runs)
    }

    fn run_jobs(&self, id: u64) -> Result<Vec<WorkflowJob>> {
        let uuid = text(&self.pipeline(id)?, "/uuid")?;
        let url = self.repo_url(&["pipelines", &uuid, "steps"])?;
        self.all(url, 100)?.iter().map(job).collect()
    }
}

// ---- routes ----

pub fn routes() -> Router<App> {
    Router::new().route("/webhooks/bitbucket", post(receive))
}

pub struct Connect {
    pub workspace: String,
    pub token: String,
    pub webhook_secret: String,
}

/// Connects a workspace, or replaces the one that is connected.
pub fn connect(app: &App, request: Connect) -> anyhow::Result<()> {
    let name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    let secret = |s: &str| !s.is_empty() && !s.chars().any(char::is_control);
    if request.workspace.is_empty()
        || !request.workspace.chars().all(name)
        || !secret(&request.token)
        || !secret(&request.webhook_secret)
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_bitbucket_settings",
            "Connecting Bitbucket needs the workspace's ID, an access token and a webhook secret.",
            "Copy the ID from the workspace's address, such as acme in bitbucket.org/acme.",
        )
        .into());
    }
    app.store.tx(&mut |tx| {
        settings::set(tx, WORKSPACE, &request.workspace.to_ascii_lowercase())?;
        settings::set(tx, TOKEN, &request.token)?;
        settings::set(tx, WEBHOOK_SECRET, &request.webhook_secret)
    })
}

/// Whether `header` (`sha256=<hex>`, in `X-Hub-Signature`) is the signature of `body`:
/// <https://support.atlassian.com/bitbucket-cloud/docs/manage-webhooks/>
pub fn verify_signature(secret: &str, body: &[u8], header: &str) -> bool {
    !secret.is_empty() && crate::github::verify_signature(secret, body, header)
}

/// `POST /webhooks/bitbucket`. An event only says which commit to look at again, so one that comes
/// twice does no harm, and nothing of it is stored.
async fn receive(
    State(app): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<StatusCode, ApiError> {
    let header = |name: &str| {
        let value = headers.get(name).and_then(|v| v.to_str().ok());
        value.unwrap_or_default().to_string()
    };
    let (signature, event) = (header("x-hub-signature"), header("x-event-key"));
    blocking(&app, move |app| {
        let secret = settings::get(app.store.as_ref(), WEBHOOK_SECRET)?;
        if !secret.is_some_and(|secret| verify_signature(&secret, &body, &signature)) {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "bad_signature",
                "This webhook isn't signed with the secret that this server has for Bitbucket.",
                "Set the webhook's secret in Bitbucket to the one you connected the workspace with.",
            )
            .into());
        }
        let payload: Value = serde_json::from_slice(&body).map_err(|_| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "bad_webhook",
                "This webhook isn't JSON.",
                "Point Bitbucket's webhook at this address, and nothing else.",
            )
        })?;
        queue(app, &event, &payload)?;
        Ok(StatusCode::ACCEPTED)
    })
    .await
}

/// The commits this event is about, as `(repo that has them, whole or shortened id)`. A fork that
/// was deleted has no name.
fn commits(event: &str, payload: &Value) -> Vec<(Option<String>, String)> {
    let text = |value: &Value, at: &str| Some(value.pointer(at)?.as_str()?.to_string());
    let own = text(payload, "/repository/full_name");
    let (from, hashes) = if event == "repo:push" {
        let changes = payload.pointer("/push/changes").and_then(Value::as_array);
        let heads = changes
            .into_iter()
            .flatten()
            // `new` is null when a branch was deleted.
            .filter(|change| change["new"]["type"] == "branch")
            .filter_map(|change| text(change, "/new/target/hash"))
            .collect();
        (own, heads)
    } else if event.starts_with("pullrequest:") {
        let from = text(payload, "/pullrequest/source/repository/full_name");
        let hash = text(payload, "/pullrequest/source/commit/hash");
        (from, hash.into_iter().collect::<Vec<_>>())
    } else if event.starts_with("repo:commit_status_")
        // Our own status would queue the commit for ever.
        && payload["commit_status"]["key"] != CHECK_KEY
    {
        let href = text(payload, "/commit_status/links/commit/href");
        let hash = href.and_then(|href| href.rsplit('/').next().map(String::from));
        (own, hash.into_iter().collect())
    } else {
        (None, Vec::new())
    };
    hashes
        .into_iter()
        .map(|hash| (from.clone(), hash))
        .collect()
}

fn queue(app: &App, event: &str, payload: &Value) -> AnyResult<()> {
    let repo = payload
        .pointer("/repository/full_name")
        .and_then(Value::as_str)
        .and_then(|full| RepoName::parse(&format!("{HOST}/{full}")));
    let Some(repo) = repo else {
        return Ok(());
    };
    let client = match Bitbucket::for_repo(app, &repo) {
        Ok(client) => client,
        // Not a repo of the connected workspace.
        Err(ForgeError::NotRegistered | ForgeError::NotInstalled) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for (from, hash) in commits(event, payload) {
        let sha = if is_full_sha(&hash) {
            hash.to_ascii_lowercase()
        } else {
            match client.head_of(from.as_deref(), &hash) {
                Ok(Some((sha, _))) => sha,
                Ok(None) | Err(ForgeError::NotFound | ForgeError::Refused { .. }) => continue,
                // Bitbucket sends the event again.
                Err(error) => {
                    tracing::warn!("a Bitbucket webhook can't be handled yet: {error}");
                    return Err(ApiError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "forge_unavailable",
                        "Bitbucket's API didn't answer, so this event isn't handled yet.",
                        "Send it again from the webhook's request history in Bitbucket.",
                    )
                    .into());
                }
            }
        };
        let job = Job::Evaluate {
            repo: repo.to_string(),
            sha,
        };
        app.jobs.push(app.store.as_ref(), job, app.clock.now())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::blob_id;

    /// `git hash-object` gives these.
    #[test]
    fn blob_ids_are_git_ids() {
        assert_eq!(blob_id(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(
            blob_id(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }
}
