//! The parts of GitHub's REST API, webhooks and merge rules that preci touches, backed by
//! bare repositories on disk. One App, installed on every added repo.
//!
//! It is meant to be as strict as GitHub about who may call what, and as lenient as GitHub
//! about what satisfies a required check.
//!
//! Pushing to a bare repo tells nobody: call [`StubGithub::sync`] to send the `push` and
//! `synchronize` webhooks. API reads always see the current refs.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockWriteGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};

use crate::{Reply, Request, Server, decode, encode, lookup, random_hex, test_key};

const APP_ID: u64 = 12345;
const INSTALLATION_ID: u64 = 67890;
const APP_SLUG: &str = "preci-stub";
const CLIENT_ID: &str = "Iv1.precistub";
const USER_TOKEN: &str = "stub-user-token";

/// What GitHub assumes without an `X-GitHub-Api-Version` header.
const DEFAULT_API: &str = "2022-11-28";
const CURRENT_API: &str = "2026-03-10";
/// Where GitHub Enterprise Server has its API.
const ENTERPRISE_API: &str = "/api/v3";

/// The App's permissions and events, until one is registered from a manifest.
const PERMISSIONS: [(&str, &str); 7] = [
    ("actions", "write"),
    ("checks", "write"),
    ("contents", "read"),
    ("members", "read"),
    ("metadata", "read"),
    ("pull_requests", "read"),
    ("statuses", "write"),
];
const EVENTS: [&str; 4] = [
    "pull_request",
    "pull_request_review",
    "push",
    "workflow_run",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubCheckRun {
    pub id: u64,
    pub name: String,
    pub head_sha: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub app_id: u64,
    pub title: String,
    pub summary: String,
    pub details_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubRun {
    pub id: u64,
    /// The workflow's file name, such as `ci.yml`.
    pub workflow: String,
    pub r#ref: String,
    pub head_sha: String,
    pub inputs: BTreeMap<String, String>,
}

/// A webhook the stub sent. `status` is the receiver's answer, 0 if it couldn't be reached.
#[derive(Debug, Clone)]
pub struct StubDelivery {
    pub id: String,
    pub event: String,
    pub payload: Value,
    pub status: u16,
}

/// An API request the stub received.
#[derive(Debug, Clone)]
pub struct StubRequest {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub authorization: Option<String>,
    /// The `X-GitHub-Api-Version` header.
    pub api_version: Option<String>,
    pub body: Value,
}

struct Pr {
    number: u64,
    branch: String,
    base: String,
    author: String,
    fork: bool,
    title: String,
    body: String,
    merged: bool,
    closed: bool,
    /// The head last announced by webhook, and the final one once merged.
    head: String,
    labels: Vec<String>,
    reviews: Vec<Value>,
}

struct Repo {
    slug: String,
    bare: PathBuf,
    prs: Vec<Pr>,
    /// (context, App id; 0 = any source) on the default branch.
    required: Vec<(String, u64)>,
    permissions: HashMap<String, String>,
    tips: BTreeMap<String, String>,
}

struct Run {
    info: StubRun,
    slug: String,
    event: String,
    actor: String,
    by_app: bool,
    status: &'static str,
    conclusion: Option<&'static str>,
    created_at: i64,
    jobs: Vec<Value>,
    hidden: bool,
}

type Permissions = BTreeMap<String, String>;

struct Token {
    repos: Vec<String>,
    permissions: Permissions,
    expires_at: i64,
}

#[derive(Default)]
struct State {
    url: String,
    /// Set by a test; else the real time.
    clock: Option<i64>,
    /// Seconds added to the clock.
    ahead: i64,
    next_id: u64,
    repos: BTreeMap<String, Repo>,
    tokens: HashMap<String, Token>,
    checks: Vec<(String, StubCheckRun)>,
    statuses: Vec<(String, String, String, String, u64)>,
    runs: Vec<Run>,
    hook: Option<(String, String)>,
    webhook_secret: String,
    deliveries: Vec<StubDelivery>,
    requests: Vec<StubRequest>,
    unknown: Vec<String>,
    fails: Vec<(String, u16)>,
    /// (org, team, login) to `active` or `pending`.
    teams: HashMap<(String, String, String), &'static str>,
    /// By (org, team): whether the team is secret, and its role in every repo. A team that isn't
    /// here is visible and has write access.
    team_access: HashMap<(String, String), (bool, String)>,
    /// Code to expiry.
    manifest_codes: HashMap<String, i64>,
    permissions: Permissions,
    events: Vec<String>,
    user_login: String,
    /// GitHub Enterprise Server: the API is only under `/api/v3`.
    enterprise: bool,
    api_versions: Vec<String>,
    /// While set, new runs start hidden from the list of runs.
    hide_new_runs: bool,
    /// Who the App's own runs say started them, if not its bot.
    run_actor: Option<String>,
    /// Webhooks waiting to be sent once the state lock is free.
    outbox: Vec<(String, Value)>,
}

struct Shared {
    state: Mutex<State>,
    gate: RwLock<()>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn flush(&self) {
        let pending = std::mem::take(&mut self.lock().outbox);
        self.send(pending);
    }

    fn send(&self, pending: Vec<(String, Value)>) {
        for (event, payload) in pending {
            self.deliver(&format!("stub-{}", random_hex(16)), &event, payload);
        }
    }

    fn deliver(&self, id: &str, event: &str, payload: Value) {
        let Some((url, secret)) = self.lock().hook.clone() else {
            return;
        };
        let body = payload.to_string();
        let mut mac =
            Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
        mac.update(body.as_bytes());
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // GitHub gives a delivery 10 seconds.
            .timeout_global(Some(Duration::from_secs(10)))
            .proxy(None)
            .build()
            .into();
        let status = agent
            .post(&url)
            .header("user-agent", "GitHub-Hookshot/stub")
            .header("content-type", "application/json")
            .header("x-github-event", event)
            .header("x-github-delivery", id)
            .header("x-hub-signature-256", &signature)
            .send(&body)
            .map_or(0, |r| r.status().as_u16());
        self.lock().deliveries.push(StubDelivery {
            id: id.into(),
            event: event.into(),
            payload,
            status,
        });
    }
}

pub struct StubGithub {
    server: Server,
    shared: Arc<Shared>,
    webhook_secret: String,
}

// ---- git ----

fn run_git(bare: &Path, args: &[&str]) -> (bool, Vec<u8>) {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(bare)
        .args(["-c", "core.quotepath=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_AUTHOR_NAME", "GitHub")
        .env("GIT_AUTHOR_EMAIL", "noreply@github.test")
        .env("GIT_COMMITTER_NAME", "GitHub")
        .env("GIT_COMMITTER_EMAIL", "noreply@github.test")
        .output()
        .expect("run git");
    (out.status.success(), out.stdout)
}

fn git(bare: &Path, args: &[&str]) -> Option<String> {
    let (ok, out) = run_git(bare, args);
    ok.then(|| String::from_utf8_lossy(&out).trim_end().to_string())
}

/// The commit `rev` names. `rev` can't be read as an option.
fn commit(bare: &Path, rev: &str) -> Option<String> {
    if rev.is_empty() || rev.starts_with('-') {
        return None;
    }
    git(
        bare,
        &["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")],
    )
}

fn branch_tip(bare: &Path, branch: &str) -> Option<String> {
    commit(bare, &format!("refs/heads/{branch}"))
}

/// The branches of a repo at one moment, from a single start of git. A list of a hundred PRs would
/// take a minute on a busy computer if it asked git about each of them.
struct Refs {
    default: String,
    tips: BTreeMap<String, String>,
}

fn refs(bare: &Path) -> Refs {
    let format = "--format=%(HEAD) %(objectname) %(refname:lstrip=2)";
    let listed = git(bare, &["for-each-ref", format, "refs/heads"]).unwrap_or_default();
    let mut head = None;
    let mut tips = BTreeMap::new();
    for line in listed.lines() {
        let (marker, rest) = line.split_at(1);
        let Some((sha, branch)) = rest.trim_start().split_once(' ') else {
            continue;
        };
        if marker == "*" {
            head = Some(branch);
        }
        tips.insert(branch.to_string(), sha.to_string());
    }
    let known = |b: &&str| tips.contains_key(*b);
    let default = head.or_else(|| ["main", "master"].into_iter().find(known));
    Refs {
        default: default.unwrap_or("main").to_string(),
        tips,
    }
}

fn default_branch(bare: &Path) -> String {
    refs(bare).default
}

fn merge_base(bare: &Path, base: &str, head: &str) -> Option<String> {
    git(bare, &["merge-base", base, head])
}

/// The tree of merging `head` into `base`, or `None` on a conflict.
fn merge_tree(bare: &Path, base: &str, head: &str) -> Option<String> {
    git(bare, &["merge-tree", "--write-tree", base, head])
        .and_then(|o| o.lines().next().map(Into::into))
}

fn changed_files(bare: &Path, from: &str, to: &str) -> Vec<Value> {
    let out = git(bare, &["diff", "--raw", "--abbrev=40", "-M", from, to]).unwrap_or_default();
    out.lines()
        .filter_map(|line| {
            let (meta, paths) = line.split_once('\t')?;
            let meta: Vec<&str> = meta.split(' ').collect();
            let status = match meta.get(4)?.chars().next()? {
                'A' => "added",
                'D' => "removed",
                'R' => "renamed",
                _ => "modified",
            };
            let mut paths = paths.split('\t');
            let first = paths.next()?;
            let mut file = json!({"filename": first, "status": status, "sha": meta[3]});
            if let Some(new) = paths.next() {
                file["filename"] = new.into();
                file["previous_filename"] = first.into();
            }
            Some(file)
        })
        .collect()
}

// ---- JSON shapes ----

fn iso(unix: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(unix)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

/// As in the `Date` header: `Sun, 06 Nov 1994 08:49:37 GMT`.
fn http_date(unix: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(unix)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc2822)
                .ok()
        })
        .unwrap_or_default()
        .replace("+0000", "GMT")
}

fn pr_head(refs: &Refs, pr: &Pr) -> String {
    if pr.merged || pr.closed {
        pr.head.clone()
    } else {
        refs.tips.get(&pr.branch).unwrap_or(&pr.head).clone()
    }
}

fn repo_json(repo: &Repo, refs: &Refs) -> Value {
    let (owner, name) = repo.slug.split_once('/').unwrap_or(("", &repo.slug));
    json!({"full_name": repo.slug, "name": name, "owner": {"login": owner},
           "html_url": format!("https://github.com/{}", repo.slug),
           "default_branch": refs.default, "private": true})
}

fn pr_json(url: &str, repo: &Repo, refs: &Refs, pr: &Pr) -> Value {
    let name = repo.slug.split_once('/').map_or("", |(_, n)| n);
    let head_repo = if pr.fork {
        format!("{}/{name}", pr.author)
    } else {
        repo.slug.clone()
    };
    json!({
        "number": pr.number,
        "state": if pr.merged || pr.closed { "closed" } else { "open" },
        "merged": pr.merged,
        "title": pr.title,
        "body": pr.body,
        "user": {"login": pr.author},
        "head": {"ref": pr.branch, "sha": pr_head(refs, pr),
                 "repo": {"full_name": head_repo, "fork": pr.fork}},
        "base": {"ref": pr.base, "sha": refs.tips.get(&pr.base),
                 "repo": {"full_name": repo.slug}},
        "labels": pr.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
        "html_url": format!("{url}/{}/pull/{}", repo.slug, pr.number),
    })
}

fn check_json(c: &StubCheckRun) -> Value {
    json!({
        "id": c.id, "name": c.name, "head_sha": c.head_sha,
        "status": c.status, "conclusion": c.conclusion, "details_url": c.details_url,
        "app": {"id": c.app_id, "slug": if c.app_id == APP_ID { APP_SLUG } else { "other-app" }},
        "output": {"title": c.title, "summary": c.summary},
    })
}

fn run_json(url: &str, run: &Run) -> Value {
    json!({
        "id": run.info.id,
        "name": run.info.workflow,
        "path": format!(".github/workflows/{}", run.info.workflow),
        "head_branch": run.info.r#ref,
        "head_sha": run.info.head_sha,
        "event": run.event,
        "status": run.status,
        "conclusion": run.conclusion,
        "actor": {"login": run.actor},
        "triggering_actor": {"login": run.actor},
        "repository": {"full_name": run.slug},
        "created_at": iso(run.created_at),
        "html_url": format!("{url}/{}/actions/runs/{}", run.slug, run.info.id),
    })
}

// ---- state changes shared by the API and the test methods ----

impl State {
    fn now(&self) -> i64 {
        let clock = self.clock.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64)
        });
        clock + self.ahead
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn repo(&self, slug: &str) -> &Repo {
        self.repos
            .get(&slug.to_ascii_lowercase())
            .unwrap_or_else(|| panic!("no repo {slug}: call add_repo first"))
    }

    fn pr_mut(&mut self, slug: &str, number: u64) -> &mut Pr {
        self.repos
            .get_mut(&slug.to_ascii_lowercase())
            .and_then(|r| r.prs.iter_mut().find(|p| p.number == number))
            .unwrap_or_else(|| panic!("no PR {slug}#{number}"))
    }

    fn event(&mut self, slug: &str, event: &str, sender: &str, payload: Value) {
        let refs = refs(&self.repo(slug).bare);
        self.event_at(slug, &refs, event, sender, payload);
    }

    fn event_at(&mut self, slug: &str, refs: &Refs, event: &str, sender: &str, mut payload: Value) {
        payload["repository"] = repo_json(self.repo(slug), refs);
        payload["installation"] = json!({"id": INSTALLATION_ID});
        payload["sender"] = json!({"login": sender});
        if !self.events.iter().any(|e| e == event) {
            return;
        }
        self.outbox.push((event.into(), payload));
    }

    fn pr_event(&mut self, slug: &str, number: u64, action: &str, sender: &str, extra: Value) {
        let refs = refs(&self.repo(slug).bare);
        self.pr_event_at(slug, &refs, number, action, sender, extra);
    }

    fn pr_event_at(
        &mut self,
        slug: &str,
        refs: &Refs,
        number: u64,
        action: &str,
        sender: &str,
        extra: Value,
    ) {
        let repo = self.repo(slug);
        let pr = repo.prs.iter().find(|p| p.number == number).expect("PR");
        let mut payload = json!({"action": action, "number": number,
                                 "pull_request": pr_json(&self.url, repo, refs, pr)});
        if let (Some(into), Some(from)) = (payload.as_object_mut(), extra.as_object()) {
            into.extend(from.clone());
        }
        let event = if action == "submitted" {
            "pull_request_review"
        } else {
            "pull_request"
        };
        self.event_at(slug, refs, event, sender, payload);
    }

    fn create_pr(
        &mut self,
        slug: &str,
        refs: &Refs,
        branch: &str,
        base: &str,
        author: &str,
        fork: bool,
    ) -> u64 {
        let repo = self
            .repos
            .get_mut(&slug.to_ascii_lowercase())
            .unwrap_or_else(|| panic!("no repo {slug}"));
        let number = repo.prs.len() as u64 + 1;
        let head = refs
            .tips
            .get(branch)
            .cloned()
            .unwrap_or_else(|| panic!("no branch {branch} in {slug}"));
        repo.prs.push(Pr {
            number,
            branch: branch.into(),
            base: base.into(),
            author: author.into(),
            fork,
            title: branch.into(),
            body: String::new(),
            merged: false,
            closed: false,
            head,
            labels: Vec::new(),
            reviews: Vec::new(),
        });
        self.pr_event_at(slug, refs, number, "opened", author, json!({}));
        number
    }

    /// Announce branches that moved since the last look.
    fn sync(&mut self, slug: &str) {
        let key = slug.to_ascii_lowercase();
        let repo = self.repo(slug);
        let now = refs(&repo.bare).tips;
        let before = repo.tips.clone();
        let sender = self.user_login.clone();
        for (branch, sha) in &now {
            let old = before.get(branch);
            if old == Some(sha) {
                continue;
            }
            // A push to a fork is an event of the fork, not of this repo.
            let prs = &self.repo(slug).prs;
            if prs.iter().any(|p| p.fork && p.branch == *branch)
                && !prs.iter().any(|p| !p.fork && p.branch == *branch)
            {
                continue;
            }
            let payload = json!({"ref": format!("refs/heads/{branch}"), "after": sha,
                                 "before": old.cloned().unwrap_or_else(|| "0".repeat(40)),
                                 "created": old.is_none(), "deleted": false,
                                 "head_commit": {"id": sha}});
            self.event(slug, "push", &sender, payload);
        }
        for (branch, sha) in before.iter().filter(|(b, _)| !now.contains_key(*b)) {
            let payload = json!({"ref": format!("refs/heads/{branch}"), "after": "0".repeat(40),
                                 "before": sha, "created": false, "deleted": true,
                                 "head_commit": null});
            self.event(slug, "push", &sender, payload);
        }
        let moved: Vec<(u64, String)> = self
            .repo(slug)
            .prs
            .iter()
            .filter(|p| !p.merged && !p.closed)
            .filter(|p| now.get(&p.branch).is_some_and(|sha| *sha != p.head))
            .map(|p| (p.number, p.author.clone()))
            .collect();
        for (number, author) in moved {
            let repo = self.repo(slug);
            let pr = repo.prs.iter().find(|p| p.number == number).expect("PR");
            let head = now[&pr.branch].clone();
            self.pr_mut(slug, number).head = head;
            self.pr_event(slug, number, "synchronize", &author, json!({}));
        }
        self.repos.get_mut(&key).expect("repo").tips = now;
    }

    fn mergeable(&self, slug: &str, number: u64) -> Result<(), String> {
        let repo = self.repo(slug);
        let pr = repo
            .prs
            .iter()
            .find(|p| p.number == number)
            .ok_or_else(|| format!("no pull request #{number}"))?;
        if pr.merged || pr.closed {
            return Err("pull request is not open".into());
        }
        let refs = refs(&repo.bare);
        let head = pr_head(&refs, pr);
        if merge_tree(&repo.bare, &format!("refs/heads/{}", pr.base), &head).is_none() {
            return Err("pull request has merge conflicts".into());
        }
        if pr.base != refs.default {
            return Ok(());
        }
        let key = slug.to_ascii_lowercase();
        for (context, app_id) in &repo.required {
            let from = |id: u64| *app_id == 0 || id == *app_id;
            // Ids only rise, so the highest is the latest.
            let check = self
                .checks
                .iter()
                .filter(|(s, c)| {
                    *s == key && c.head_sha == head && c.name == *context && from(c.app_id)
                })
                .map(|(_, c)| c)
                .max_by_key(|c| c.id);
            let status =
                self.statuses.iter().rev().find(|(s, sha, c, _, id)| {
                    *s == key && *sha == head && c == context && from(*id)
                });
            if check.is_none() && status.is_none() {
                return Err(format!(
                    "required status check \"{context}\" is expected on {head}"
                ));
            }
            if let Some(c) = check {
                match c.conclusion.as_deref() {
                    Some("success" | "neutral" | "skipped") => {}
                    Some(other) => {
                        return Err(format!("required status check \"{context}\" is {other}"));
                    }
                    None => {
                        return Err(format!(
                            "required status check \"{context}\" is {}",
                            c.status
                        ));
                    }
                }
            }
            if let Some((_, _, _, state, _)) = status
                && state != "success"
            {
                return Err(format!("required status check \"{context}\" is {state}"));
            }
        }
        Ok(())
    }

    fn merge(&mut self, slug: &str, number: u64) -> Result<String, String> {
        self.mergeable(slug, number)?;
        let repo = self.repo(slug);
        let pr = repo.prs.iter().find(|p| p.number == number).expect("PR");
        let (bare, base, head) = (
            repo.bare.clone(),
            pr.base.clone(),
            pr_head(&refs(&repo.bare), pr),
        );
        let base_ref = format!("refs/heads/{base}");
        let base_sha = branch_tip(&bare, &base).ok_or("no base branch")?;
        let tree = merge_tree(&bare, &base_sha, &head).ok_or("merge conflicts")?;
        let message = format!("Merge pull request #{number}");
        let merged = git(
            &bare,
            &[
                "commit-tree",
                &tree,
                "-p",
                &base_sha,
                "-p",
                &head,
                "-m",
                &message,
            ],
        )
        .ok_or("git commit-tree failed")?;
        git(&bare, &["update-ref", &base_ref, &merged, &base_sha])
            .ok_or("git update-ref failed")?;
        let sender = self.user_login.clone();
        let pr = self.pr_mut(slug, number);
        pr.merged = true;
        pr.head = head;
        self.pr_event(slug, number, "closed", &sender, json!({}));
        self.sync(slug);
        Ok(merged)
    }

    fn new_run(
        &mut self,
        slug: &str,
        workflow: &str,
        branch: &str,
        actor: &str,
        event: &str,
    ) -> u64 {
        let repo = self.repo(slug);
        let head_sha =
            commit(&repo.bare, branch).unwrap_or_else(|| panic!("no branch {branch} in {slug}"));
        let slug = repo.slug.clone();
        let id = self.id();
        let created_at = self.now();
        let hidden = self.hide_new_runs;
        self.runs.push(Run {
            info: StubRun {
                id,
                workflow: workflow.into(),
                r#ref: branch.into(),
                head_sha,
                inputs: BTreeMap::new(),
            },
            slug,
            event: event.into(),
            actor: actor.into(),
            by_app: false,
            status: "queued",
            conclusion: None,
            created_at,
            jobs: Vec::new(),
            hidden,
        });
        id
    }
}

// ---- the test-facing API ----

impl StubGithub {
    pub fn start() -> Self {
        Self::start_at("127.0.0.1:0")
    }

    /// Listens on `address`, for a server that is told GitHub's address before the test starts.
    pub fn start_at(address: &str) -> Self {
        let webhook_secret = random_hex(20);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                next_id: 1000,
                user_login: "stub-user".into(),
                webhook_secret: webhook_secret.clone(),
                permissions: PERMISSIONS.map(|(k, v)| (k.into(), v.into())).into(),
                events: EVENTS.map(Into::into).into(),
                api_versions: vec![CURRENT_API.into(), DEFAULT_API.into()],
                ..State::default()
            }),
            gate: RwLock::new(()),
        });
        test_key();
        let handler = shared.clone();
        let server = Server::start_at(address, move |req| handle(&handler, &req));
        shared.lock().url = server.url();
        StubGithub {
            server,
            shared,
            webhook_secret,
        }
    }

    /// GitHub Enterprise Server `release`, such as `3.19`. Its API is at [`Self::api_url`].
    /// Releases before 3.21 know only the API version 2022-11-28.
    /// <https://docs.github.com/en/enterprise-server@3.21/rest/about-the-rest-api/api-versions>
    pub fn start_enterprise(release: &str) -> Self {
        let minor: u32 = release
            .strip_prefix("3.")
            .and_then(|minor| minor.parse().ok())
            .unwrap_or_else(|| panic!("`{release}` isn't a release such as 3.19"));
        let stub = Self::start();
        stub.shared.lock().enterprise = true;
        if minor < 21 {
            stub.set_api_versions(&[DEFAULT_API]);
        }
        stub
    }

    /// The website, and on github.com also the API.
    pub fn url(&self) -> String {
        self.server.url()
    }

    pub fn api_url(&self) -> String {
        let path = if self.shared.lock().enterprise {
            ENTERPRISE_API
        } else {
            ""
        };
        format!("{}{path}", self.url())
    }

    /// The API versions that `GET /versions` lists and requests may name.
    pub fn set_api_versions(&self, versions: &[&str]) {
        self.shared.lock().api_versions = versions.iter().map(|v| (*v).into()).collect();
    }

    /// Runs that the App starts from now on name `login` as their actor, as after a rename.
    pub fn set_run_actor(&self, login: &str) {
        self.shared.lock().run_actor = Some(login.into());
    }

    /// `true`: runs made from now on are missing from the list of runs, as while GitHub is slow to
    /// make them. `false`: every run is listed.
    pub fn hide_new_runs(&self, hide: bool) {
        let mut s = self.shared.lock();
        s.hide_new_runs = hide;
        if !hide {
            for run in &mut s.runs {
                run.hidden = false;
            }
        }
    }

    /// Add a repo served from the bare repository at `bare`, with the App installed.
    pub fn add_repo(&self, slug: &str, bare: &Path) {
        let mut s = self.shared.lock();
        s.repos.insert(
            slug.to_ascii_lowercase(),
            Repo {
                slug: slug.into(),
                bare: bare.into(),
                prs: Vec::new(),
                required: Vec::new(),
                permissions: HashMap::new(),
                tips: refs(bare).tips,
            },
        );
    }

    /// Open a PR from `branch` to the default branch.
    pub fn open_pr(&self, slug: &str, branch: &str, author: &str, fork: bool) -> u64 {
        let number = {
            let mut s = self.shared.lock();
            let refs = refs(&s.repo(slug).bare);
            s.create_pr(slug, &refs, branch, &refs.default, author, fork)
        };
        self.shared.flush();
        number
    }

    /// Require `context` on the default branch from the App `app_id`; 0 accepts any source.
    pub fn require_check(&self, slug: &str, context: &str, app_id: u64) {
        let mut s = self.shared.lock();
        let repo = s
            .repos
            .get_mut(&slug.to_ascii_lowercase())
            .unwrap_or_else(|| panic!("no repo {slug}"));
        repo.required.retain(|(c, _)| c != context);
        repo.required.push((context.into(), app_id));
    }

    pub fn mergeable(&self, slug: &str, pr: u64) -> Result<(), String> {
        self.shared.lock().mergeable(slug, pr)
    }

    pub fn merge(&self, slug: &str, pr: u64) -> Result<String, String> {
        let merged = self.shared.lock().merge(slug, pr);
        self.shared.flush();
        merged
    }

    /// Changes what a check run shows, behind the server's back.
    pub fn set_check_conclusion(&self, slug: &str, id: u64, conclusion: &str) {
        let key = slug.to_ascii_lowercase();
        let mut state = self.shared.lock();
        let mut all = state.checks.iter_mut();
        let found = all.find(|(repo, check)| *repo == key && check.id == id);
        let (_, check) = found.unwrap_or_else(|| panic!("no check run {id} in {slug}"));
        check.conclusion = Some(conclusion.into());
    }

    /// Closes a PR without merging it.
    pub fn close_pr(&self, slug: &str, pr: u64) {
        self.shared.lock().pr_mut(slug, pr).closed = true;
    }

    pub fn check_runs(&self, slug: &str, sha: &str) -> Vec<StubCheckRun> {
        let key = slug.to_ascii_lowercase();
        self.shared
            .lock()
            .checks
            .iter()
            .filter(|(s, c)| *s == key && c.head_sha == sha)
            .map(|(_, c)| c.clone())
            .collect()
    }

    /// A completed check run from any App, for impostors.
    pub fn post_check_run(&self, slug: &str, sha: &str, name: &str, conclusion: &str, app_id: u64) {
        let mut s = self.shared.lock();
        let id = s.id();
        s.checks.push((
            slug.to_ascii_lowercase(),
            StubCheckRun {
                id,
                name: name.into(),
                head_sha: sha.into(),
                status: "completed".into(),
                conclusion: Some(conclusion.into()),
                app_id,
                title: String::new(),
                summary: String::new(),
                details_url: String::new(),
            },
        ));
    }

    /// Runs the App started by `workflow_dispatch`.
    pub fn dispatched(&self, slug: &str) -> Vec<StubRun> {
        self.shared
            .lock()
            .runs
            .iter()
            .filter(|r| r.by_app && r.slug.eq_ignore_ascii_case(slug))
            .map(|r| r.info.clone())
            .collect()
    }

    /// A run someone else started (a person, or a `push` or `pull_request` trigger).
    pub fn start_run(
        &self,
        slug: &str,
        workflow: &str,
        branch: &str,
        actor: &str,
        event: &str,
    ) -> u64 {
        self.shared
            .lock()
            .new_run(slug, workflow, branch, actor, event)
    }

    /// Change a run's head, as when the branch moved between dispatch and start.
    pub fn set_run_head(&self, id: u64, sha: &str) {
        let mut s = self.shared.lock();
        let run = s.runs.iter_mut().find(|r| r.info.id == id).expect("run");
        run.info.head_sha = sha.into();
    }

    /// Complete a run with (job name, conclusion, seconds) and send `workflow_run`.
    pub fn finish_run(&self, id: u64, jobs: &[(&str, &str, u32)]) {
        {
            let mut s = self.shared.lock();
            let now = s.now();
            let mut made = Vec::new();
            for (name, conclusion, seconds) in jobs {
                let job_id = s.id();
                made.push(json!({
                    "id": job_id, "run_id": id, "name": name,
                    "status": "completed", "conclusion": conclusion,
                    "started_at": iso(now - i64::from(*seconds)), "completed_at": iso(now),
                }));
            }
            let has = |c: &str| jobs.iter().any(|j| j.1 == c);
            let conclusion = if has("failure") || has("timed_out") {
                "failure"
            } else if has("cancelled") {
                "cancelled"
            } else if !jobs.is_empty() && jobs.iter().all(|j| j.1 == "skipped") {
                "skipped"
            } else {
                "success"
            };
            let url = s.url.clone();
            let run = s.runs.iter_mut().find(|r| r.info.id == id).expect("run");
            for job in &mut made {
                job["head_sha"] = run.info.head_sha.clone().into();
            }
            run.jobs = made;
            run.status = "completed";
            run.conclusion = Some(conclusion);
            let payload = json!({"action": "completed", "workflow_run": run_json(&url, run)});
            let (slug, actor) = (run.slug.clone(), run.actor.clone());
            s.event(&slug, "workflow_run", &actor, payload);
        }
        self.shared.flush();
    }

    pub fn review(&self, slug: &str, pr: u64, login: &str, state: &str) {
        {
            let mut s = self.shared.lock();
            let repo = s.repo(slug);
            let head = repo
                .prs
                .iter()
                .find(|p| p.number == pr)
                .map(|p| pr_head(&refs(&repo.bare), p))
                .expect("PR");
            let review = json!({
                "id": s.id(), "user": {"login": login}, "state": state.to_ascii_uppercase(),
                "commit_id": head, "submitted_at": iso(s.now()),
            });
            s.pr_mut(slug, pr).reviews.push(review.clone());
            // The REST API writes the state in capitals, the webhook in lower case.
            let mut sent = review;
            sent["state"] = state.to_ascii_lowercase().into();
            s.pr_event(slug, pr, "submitted", login, json!({"review": sent}));
        }
        self.shared.flush();
    }

    pub fn label(&self, slug: &str, pr: u64, login: &str, label: &str) {
        {
            let mut s = self.shared.lock();
            s.pr_mut(slug, pr).labels.push(label.into());
            let extra = json!({"label": {"name": label}});
            s.pr_event(slug, pr, "labeled", login, extra);
        }
        self.shared.flush();
    }

    pub fn unlabel(&self, slug: &str, pr: u64, login: &str, label: &str) {
        {
            let mut s = self.shared.lock();
            s.pr_mut(slug, pr).labels.retain(|l| l != label);
            let extra = json!({"label": {"name": label}});
            s.pr_event(slug, pr, "unlabeled", login, extra);
        }
        self.shared.flush();
    }

    /// Send `push` and `synchronize` for branches pushed to the bare repo since the last call.
    pub fn sync(&self, slug: &str) {
        self.shared.lock().sync(slug);
        self.shared.flush();
    }

    pub fn webhook_target(&self, url: &str, secret: &str) {
        self.shared.lock().hook = Some((url.into(), secret.into()));
    }

    pub fn deliveries(&self) -> Vec<StubDelivery> {
        self.shared.lock().deliveries.clone()
    }

    /// Send a delivery again under the same id.
    pub fn redeliver(&self, id: &str) {
        let delivery = self
            .shared
            .lock()
            .deliveries
            .iter()
            .find(|d| d.id == id)
            .cloned()
            .unwrap_or_else(|| panic!("no delivery {id}"));
        self.shared.deliver(id, &delivery.event, delivery.payload);
    }

    /// The next request whose path contains `path_contains` fails with `status`.
    pub fn fail_next(&self, path_contains: &str, status: u16) {
        self.shared
            .lock()
            .fails
            .push((path_contains.into(), status));
    }

    /// No API request is answered until the guard is dropped.
    pub fn hold(&self) -> RwLockWriteGuard<'_, ()> {
        self.shared.gate.write().unwrap_or_else(|p| p.into_inner())
    }

    /// Take a permission away from the App, or change its level. Tokens made before keep theirs.
    pub fn set_app_permission(&self, name: &str, level: Option<&str>) {
        let mut s = self.shared.lock();
        match level {
            Some(level) => s.permissions.insert(name.into(), level.into()),
            None => s.permissions.remove(name),
        };
    }

    /// End every installation token now, as when the App is reinstalled.
    pub fn revoke_tokens(&self) {
        self.shared.lock().tokens.clear();
    }

    pub fn requests(&self) -> Vec<StubRequest> {
        self.shared.lock().requests.clone()
    }

    /// `METHOD /path` of requests answered 501.
    pub fn unknown_requests(&self) -> Vec<String> {
        self.shared.lock().unknown.clone()
    }

    pub fn app_id(&self) -> u64 {
        APP_ID
    }

    pub fn installation_id(&self) -> u64 {
        INSTALLATION_ID
    }

    pub fn client_id(&self) -> &str {
        CLIENT_ID
    }

    /// The App's private key (PKCS#1 PEM), as the manifest conversion returns it.
    pub fn private_key_pem(&self) -> &str {
        &test_key().private_pem
    }

    pub fn webhook_secret(&self) -> &str {
        &self.webhook_secret
    }

    /// The token of the signed-in person, as `gh` would use it.
    pub fn user_token(&self) -> &str {
        USER_TOKEN
    }

    pub fn set_user(&self, login: &str) {
        self.shared.lock().user_login = login.into();
    }

    /// The stub's clock, in Unix seconds. JWT and token expiry are judged by it.
    pub fn now(&self) -> i64 {
        self.shared.lock().now()
    }

    /// Sets the stub's clock and stops it there, like the server's manual clock.
    pub fn set_time(&self, unix: i64) {
        self.shared.lock().clock = Some(unix);
    }

    /// Moves the stub's clock forward and lets it run on.
    pub fn advance(&self, seconds: i64) {
        self.shared.lock().ahead += seconds;
    }

    /// `admin`, `maintain`, `write`, `triage`, `read` or `none` (the default).
    pub fn set_permission(&self, slug: &str, login: &str, permission: &str) {
        let mut s = self.shared.lock();
        let repo = s
            .repos
            .get_mut(&slug.to_ascii_lowercase())
            .unwrap_or_else(|| panic!("no repo {slug}"));
        repo.permissions
            .insert(login.to_ascii_lowercase(), permission.into());
    }

    pub fn add_team_member(&self, org: &str, team: &str, login: &str) {
        self.set_membership(org, team, login, "active");
    }

    /// Someone who hasn't accepted the invitation to the org yet.
    pub fn invite_team_member(&self, org: &str, team: &str, login: &str) {
        self.set_membership(org, team, login, "pending");
    }

    /// `role` is the team's role in the org's repos, such as `push` or `pull`. Empty for none.
    pub fn set_team_access(&self, org: &str, team: &str, secret: bool, role: &str) {
        let key = (org.to_ascii_lowercase(), team.to_ascii_lowercase());
        let mut state = self.shared.lock();
        state.team_access.insert(key, (secret, role.into()));
    }

    fn set_membership(&self, org: &str, team: &str, login: &str, state: &'static str) {
        self.shared.lock().teams.insert(
            (
                org.to_ascii_lowercase(),
                team.to_ascii_lowercase(),
                login.to_ascii_lowercase(),
            ),
            state,
        );
    }
}

// ---- the HTTP API ----

enum Caller {
    Anonymous,
    App,
    Installation(Vec<String>, Permissions),
    User,
}

fn message(status: u16, text: &str) -> Reply {
    Reply::json(status, json!({"message": text}))
}

fn not_found() -> Reply {
    message(404, "Not Found")
}

fn forbidden() -> Reply {
    message(403, "Resource not accessible by integration")
}

/// Whether `granted` holds one of `names` at `level` or above.
fn allows(granted: &Permissions, names: &[&str], level: &str) -> bool {
    names.iter().any(|name| {
        granted
            .get(*name)
            .is_some_and(|have| have == level || have == "write")
    })
}

/// The permission a repo endpoint needs; any one of the names is enough.
/// <https://docs.github.com/en/rest/authentication/permissions-required-for-github-apps>
fn needed(method: &str, rest: &[&str]) -> (&'static [&'static str], &'static str) {
    match (method, rest) {
        ("GET", [] | ["collaborators" | "rules", ..]) => (&["metadata"], "read"),
        ("GET", ["commits", .., "pulls"] | ["pulls", ..]) => (&["pull_requests"], "read"),
        ("GET", ["commits", .., "check-runs"] | ["check-runs", ..]) => (&["checks"], "read"),
        ("GET", ["issues", ..]) => (&["issues", "pull_requests"], "read"),
        ("GET", ["actions", ..]) => (&["actions"], "read"),
        (_, ["check-runs", ..]) => (&["checks"], "write"),
        (_, ["statuses", ..]) => (&["statuses"], "write"),
        (_, ["actions", ..]) => (&["actions"], "write"),
        (_, ["pulls", ..]) => (&["pull_requests"], "write"),
        ("GET", _) => (&["contents"], "read"),
        _ => (&["contents"], "write"),
    }
}

fn api_version(req: &Request) -> &str {
    req.header("x-github-api-version").unwrap_or(DEFAULT_API)
}

fn caller(s: &State, req: &Request) -> Result<Caller, Reply> {
    let Some(auth) = req.header("authorization") else {
        return Ok(Caller::Anonymous);
    };
    let token = auth
        .strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("token "))
        .unwrap_or_default();
    if token == USER_TOKEN {
        return Ok(Caller::User);
    }
    if let Some(t) = s.tokens.get(token)
        && t.expires_at > s.now()
    {
        return Ok(Caller::Installation(t.repos.clone(), t.permissions.clone()));
    }
    if token.matches('.').count() == 2 {
        return app_jwt(s, token).map(|()| Caller::App);
    }
    Err(message(401, "Bad credentials"))
}

/// RS256, signed with the App's key, issued by the App, not from the future, at most 10 min.
fn app_jwt(s: &State, token: &str) -> Result<(), Reply> {
    let bad = || message(401, "A JSON web token could not be decoded");
    let key = test_key();
    let key = jsonwebtoken::DecodingKey::from_rsa_raw_components(&key.n, &key.e);
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    // Times are checked below, against the stub's clock.
    validation.validate_exp = false;
    validation.required_spec_claims.clear();
    let claims = jsonwebtoken::decode::<Value>(token, &key, &validation)
        .map_err(|_| bad())?
        .claims;
    let iss = &claims["iss"];
    if *iss != json!(CLIENT_ID) && *iss != json!(APP_ID) && *iss != json!(APP_ID.to_string()) {
        return Err(bad());
    }
    let (Some(iat), Some(exp)) = (claims["iat"].as_i64(), claims["exp"].as_i64()) else {
        return Err(bad());
    };
    let now = s.now();
    if iat > now || exp <= now || exp > now + 600 {
        return Err(message(
            401,
            "'Expiration time' claim ('exp') or 'Issued at' claim ('iat') is out of range",
        ));
    }
    Ok(())
}

fn handle(shared: &Arc<Shared>, req: &Request) -> Reply {
    drop(shared.gate.read().unwrap_or_else(|p| p.into_inner()));
    let (reply, pending) = {
        let mut s = shared.lock();
        s.requests.push(StubRequest {
            method: req.method.to_string(),
            path: req.path.clone(),
            query: req.query.clone(),
            authorization: req.header("authorization").map(Into::into),
            api_version: req.header("x-github-api-version").map(Into::into),
            body: req.json(),
        });
        let reply = route(&mut s, req).header("date", http_date(s.now()));
        (reply, std::mem::take(&mut s.outbox))
    };
    // Like GitHub, answer first: the webhook's receiver may call back before it replies.
    if !pending.is_empty() {
        let shared = shared.clone();
        std::thread::spawn(move || shared.send(pending));
    }
    reply
}

fn route(s: &mut State, req: &Request) -> Reply {
    if let Some(i) = s
        .fails
        .iter()
        .position(|(p, _)| req.path.contains(p.as_str()))
    {
        let (_, status) = s.fails.remove(i);
        let mut reply = message(status, "injected failure");
        if status == 403 || status == 429 {
            reply = reply
                .header("x-ratelimit-remaining", "0")
                .header("x-ratelimit-reset", (s.now() + 60).to_string())
                .header("retry-after", "60");
        }
        return reply;
    }
    if req.header("user-agent").is_none() {
        return message(403, "Request forbidden: missing User-Agent header");
    }
    let under_api = req.path.strip_prefix(ENTERPRISE_API);
    let path = under_api.unwrap_or(&req.path);
    if path == "/versions" && (under_api.is_some() || !s.enterprise) {
        return Reply::json(200, json!(s.api_versions));
    }
    if !s.api_versions.iter().any(|v| v == api_version(req)) {
        return message(400, "unsupported X-GitHub-Api-Version");
    }
    let parts: Vec<String> = path
        .split('/')
        .filter(|p| !p.is_empty())
        .map(|p| decode(p, false))
        .collect();
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    let method = req.method.as_str();

    // Not part of GitHub: how `stub-gh` turns a remote URL into a repo.
    if (method, parts.as_slice()) == ("GET", &["_stub", "repo"][..]) {
        return find_repo(s, req.query("remote").unwrap_or_default());
    }

    // The browser and code-exchange halves of the manifest flow carry no token.
    match (method, parts.as_slice()) {
        ("POST", ["settings", "apps", "new"])
        | ("POST", ["organizations", _, "settings", "apps", "new"]) => return manifest(s, req),
        _ if s.enterprise && under_api.is_none() => return not_found(),
        ("POST", ["app-manifests", code, "conversions"]) => return conversion(s, code),
        _ => {}
    }

    let caller = match caller(s, req) {
        Ok(c) => c,
        Err(reply) => return reply,
    };
    match (method, parts.as_slice()) {
        ("GET", ["user"]) => match caller {
            Caller::User => Reply::json(200, json!({"login": s.user_login})),
            Caller::Anonymous => message(401, "Requires authentication"),
            _ => forbidden(),
        },
        ("GET", ["app"]) => match caller {
            Caller::App => Reply::json(
                200,
                json!({"id": APP_ID, "slug": APP_SLUG, "client_id": CLIENT_ID}),
            ),
            _ => message(401, "A JSON web token could not be decoded"),
        },
        ("GET", ["app", "installations"]) => match caller {
            Caller::App => Reply::json(200, json!([{"id": INSTALLATION_ID, "app_id": APP_ID}])),
            _ => message(401, "A JSON web token could not be decoded"),
        },
        ("POST", ["app", "installations", id, "access_tokens"]) => match caller {
            Caller::App if *id == INSTALLATION_ID.to_string() => access_token(s, req),
            Caller::App => not_found(),
            _ => message(401, "A JSON web token could not be decoded"),
        },
        ("GET", ["orgs", org, "teams", team, "memberships", login]) => {
            let member = (
                org.to_ascii_lowercase(),
                team.to_ascii_lowercase(),
                login.to_ascii_lowercase(),
            );
            match caller {
                Caller::Installation(_, granted) if !allows(&granted, &["members"], "read") => {
                    forbidden()
                }
                Caller::Installation(..) | Caller::User => match s.teams.get(&member) {
                    Some(state) => Reply::json(200, json!({"state": state, "role": "member"})),
                    None => not_found(),
                },
                _ => forbidden(),
            }
        }
        ("GET", ["orgs", org, "teams", team, rest @ ..]) => {
            match caller {
                Caller::Installation(_, granted) if !allows(&granted, &["members"], "read") => {
                    return forbidden();
                }
                Caller::Installation(..) | Caller::User => {}
                _ => return forbidden(),
            }
            let key = (org.to_ascii_lowercase(), team.to_ascii_lowercase());
            let known = s.team_access.get(&key).cloned();
            let has_member = || s.teams.keys().any(|(o, t, _)| (o, t) == (&key.0, &key.1));
            let Some((secret, role)) =
                known.or_else(|| has_member().then(|| (false, "push".to_string())))
            else {
                return not_found();
            };
            match rest {
                [] => {
                    let privacy = if secret { "secret" } else { "closed" };
                    Reply::json(200, json!({"slug": key.1, "privacy": privacy}))
                }
                ["repos", ..] if role.is_empty() => not_found(),
                // Only this media type asks for the permissions.
                ["repos", owner, name]
                    if req
                        .header("accept")
                        .is_some_and(|a| a.contains("v3.repository+json")) =>
                {
                    let push = ["push", "maintain", "admin"].contains(&role.as_str());
                    Reply::json(
                        200,
                        json!({"full_name": format!("{owner}/{name}"),
                               "permissions": {"pull": true, "push": push}}),
                    )
                }
                ["repos", _, _] => Reply {
                    status: 204,
                    headers: vec![],
                    body: vec![],
                },
                _ => unknown(s, req),
            }
        }
        (_, ["repos", owner, name, rest @ ..]) => {
            let key = format!("{owner}/{name}").to_ascii_lowercase();
            if rest == ["installation"] && method == "GET" {
                return match caller {
                    Caller::App if s.repos.contains_key(&key) => Reply::json(
                        200,
                        json!({"id": INSTALLATION_ID, "app_id": APP_ID,
                               "account": {"login": owner}}),
                    ),
                    Caller::App => not_found(),
                    _ => message(401, "A JSON web token could not be decoded"),
                };
            }
            match &caller {
                Caller::Anonymous => return not_found(),
                Caller::App => return forbidden(),
                Caller::Installation(repos, _) if !repos.contains(&key) => return not_found(),
                Caller::Installation(_, granted) => {
                    let (names, level) = needed(method, rest);
                    if !allows(granted, names, level) {
                        return forbidden();
                    }
                }
                Caller::User => {}
            }
            if !s.repos.contains_key(&key) {
                return not_found();
            }
            repo_route(s, req, &key, matches!(caller, Caller::User), rest)
        }
        _ => unknown(s, req),
    }
}

/// The repo a remote URL names: the bare repo's own path, else its last two segments.
fn find_repo(s: &State, remote: &str) -> Reply {
    let path = std::fs::canonicalize(remote.strip_prefix("file://").unwrap_or(remote)).ok();
    let cleaned = remote.trim_end_matches('/').trim_end_matches(".git");
    let mut segments = cleaned.rsplit(['/', ':']);
    let name = segments.next().unwrap_or_default();
    let owner = segments.next().unwrap_or_default();
    let key = format!("{owner}/{name}").to_ascii_lowercase();
    s.repos
        .values()
        .find(|r| path.is_some() && std::fs::canonicalize(&r.bare).ok() == path)
        .or_else(|| s.repos.get(&key))
        .map_or_else(not_found, |r| {
            Reply::json(200, repo_json(r, &refs(&r.bare)))
        })
}

fn unknown(s: &mut State, req: &Request) -> Reply {
    s.unknown.push(format!("{} {}", req.method, req.path));
    message(501, "the stub doesn't implement this")
}

fn manifest(s: &mut State, req: &Request) -> Reply {
    let form = req.form();
    let manifest: Value = lookup(&form, "manifest")
        .and_then(|m| serde_json::from_str(m).ok())
        .unwrap_or_default();
    if manifest["url"].as_str().is_none() {
        return message(422, "manifest needs a url");
    }
    if !manifest["hook_attributes"].is_null()
        && manifest["hook_attributes"]["url"].as_str().is_none()
    {
        return message(422, "hook_attributes needs a url");
    }
    if manifest["name"]
        .as_str()
        .is_some_and(|name| name.chars().count() > 34)
    {
        return message(422, "name is longer than 34 characters");
    }
    let Some(redirect) = manifest["redirect_url"].as_str() else {
        return message(422, "manifest needs a redirect_url");
    };
    s.permissions = manifest["default_permissions"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, level)| Some((name.clone(), level.as_str()?.to_string())))
        .collect();
    s.events = manifest["default_events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|event| Some(event.as_str()?.to_string()))
        .collect();
    if let Some(url) = manifest["hook_attributes"]["url"].as_str() {
        s.hook = Some((url.into(), s.webhook_secret.clone()));
    }
    let code = random_hex(20);
    let expires_at = s.now() + 3600;
    s.manifest_codes.insert(code.clone(), expires_at);
    let mut location = format!("{redirect}?code={code}");
    if let Some(state) = req.query("state") {
        location.push_str(&format!("&state={}", encode(state)));
    }
    Reply::redirect(location)
}

fn conversion(s: &mut State, code: &str) -> Reply {
    if s.manifest_codes
        .remove(code)
        .is_none_or(|expires_at| expires_at <= s.now())
    {
        return not_found();
    }
    Reply::json(
        201,
        json!({
            "id": APP_ID, "slug": APP_SLUG, "client_id": CLIENT_ID,
            "client_secret": random_hex(20), "pem": test_key().private_pem,
            "webhook_secret": s.webhook_secret,
            "html_url": format!("{}/apps/{APP_SLUG}", s.url),
            "permissions": s.permissions, "events": s.events,
        }),
    )
}

fn access_token(s: &mut State, req: &Request) -> Reply {
    let body = req.json();
    let repos: Vec<String> = match body["repositories"].as_array() {
        None => s.repos.keys().cloned().collect(),
        Some(names) => {
            let mut keys = Vec::new();
            for name in names.iter().filter_map(Value::as_str) {
                let suffix = format!("/{}", name.to_ascii_lowercase());
                let found: Vec<&String> = s.repos.keys().filter(|k| k.ends_with(&suffix)).collect();
                if found.is_empty() {
                    return message(422, "repository does not exist or is not accessible");
                }
                keys.extend(found.into_iter().cloned());
            }
            keys
        }
    };
    let mut permissions = s.permissions.clone();
    if let Some(asked) = body["permissions"].as_object() {
        permissions.clear();
        for (name, level) in asked {
            let level = level.as_str().unwrap_or_default();
            if !allows(&s.permissions, &[name], level) {
                return message(422, "The permissions requested are not granted to this App");
            }
            permissions.insert(name.clone(), level.into());
        }
    }
    // The format since April 2026, `ghs_<App id>_<JWT>`: longer than 40 characters, with dots.
    let part = || random_hex(40);
    let token = format!("ghs_{APP_ID}_{}.{}.{}", part(), part(), part());
    let expires_at = s.now() + 3600;
    let listed: Vec<Value> = repos
        .iter()
        .map(|k| s.repo(k))
        .map(|r| repo_json(r, &refs(&r.bare)))
        .collect();
    let reply = json!({"token": token, "expires_at": iso(expires_at), "repositories": listed,
                       "permissions": permissions, "repository_selection": "selected"});
    let token_info = Token {
        repos,
        permissions,
        expires_at,
    };
    s.tokens.insert(token, token_info);
    Reply::json(201, reply)
}

/// One page of `items`, with GitHub's `Link` header while there are more.
fn page(s: &State, req: &Request, items: Vec<Value>, wrap: Option<&str>) -> Reply {
    let number = |name, default: usize| {
        req.query(name)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let per_page = number("per_page", 30).clamp(1, 100);
    let page = number("page", 1).max(1);
    let total = items.len();
    let some: Vec<Value> = items
        .into_iter()
        .skip((page - 1) * per_page)
        .take(per_page)
        .collect();
    let body = match wrap {
        Some(field) => json!({"total_count": total, field: some}),
        None => Value::Array(some),
    };
    let mut reply = Reply::json(200, body);
    if page * per_page < total {
        let query: String = req
            .query
            .iter()
            .filter(|(k, _)| k != "page")
            .map(|(k, v)| format!("{}={}&", encode(k), encode(v)))
            .collect();
        let at = |n: usize| format!("<{}{}?{query}page={n}>", s.url, req.path);
        let last = total.div_ceil(per_page);
        reply = reply.header(
            "link",
            format!("{}; rel=\"next\", {}; rel=\"last\"", at(page + 1), at(last)),
        );
    }
    reply
}

fn repo_route(s: &mut State, req: &Request, key: &str, user: bool, rest: &[&str]) -> Reply {
    let repo = &s.repos[key];
    let bare = repo.bare.clone();
    let url = s.url.clone();
    match (req.method.as_str(), rest) {
        ("GET", []) => Reply::json(200, repo_json(repo, &refs(&bare))),
        ("GET", ["branches", branch @ ..]) => {
            let name = branch.join("/");
            match branch_tip(&bare, &name) {
                Some(sha) => Reply::json(200, json!({"name": name, "commit": {"sha": sha}})),
                None => message(404, "Branch not found"),
            }
        }
        ("GET", ["git", "ref", kind, name @ ..]) => {
            let full = format!("refs/{kind}/{}", name.join("/"));
            match commit(&bare, &full) {
                Some(sha) => Reply::json(
                    200,
                    json!({"ref": full, "object": {"type": "commit", "sha": sha}}),
                ),
                None => not_found(),
            }
        }
        // Unlike `/commits/{ref}`, this takes only a full SHA.
        ("GET", ["git", "commits", sha]) => match commit(&bare, sha).filter(|full| full == sha) {
            Some(sha) => {
                let (tree, parents) = tree_and_parents(&bare, &sha);
                Reply::json(
                    200,
                    json!({"sha": sha, "tree": {"sha": tree}, "parents": parents}),
                )
            }
            None => not_found(),
        },
        ("GET", ["git", "trees", rev]) => trees(&bare, rev, req.query("recursive").is_some()),
        ("GET", ["git", "blobs", sha]) => match blob(&bare, sha) {
            Some(bytes) => Reply::json(
                200,
                json!({"sha": sha, "encoding": "base64", "content": wrapped(&bytes),
                       "size": bytes.len()}),
            ),
            None => not_found(),
        },
        ("GET", ["contents", path @ ..]) => contents(&bare, req, &path.join("/")),
        ("GET", ["compare", range]) => compare(&bare, range),
        ("GET", ["commits", rev @ .., "check-runs"]) => {
            let Some(sha) = commit(&bare, &rev.join("/")) else {
                return message(422, "No commit found");
            };
            let mut latest: BTreeMap<(String, u64), &StubCheckRun> = BTreeMap::new();
            let mut all = Vec::new();
            for (_, c) in s
                .checks
                .iter()
                .filter(|(k, c)| k == key && c.head_sha == sha)
            {
                if req.query("check_name").is_some_and(|n| n != c.name)
                    || req
                        .query("app_id")
                        .is_some_and(|a| a != c.app_id.to_string())
                {
                    continue;
                }
                all.push(c);
                latest.insert((c.name.clone(), c.app_id), c);
            }
            if req.query("filter") != Some("all") {
                all = latest.into_values().collect();
            }
            page(
                s,
                req,
                all.into_iter().map(check_json).collect(),
                Some("check_runs"),
            )
        }
        ("GET", ["commits", sha, "pulls"]) => {
            let Some(sha) = commit(&bare, sha) else {
                return message(422, "No commit found for SHA");
            };
            let refs = refs(&bare);
            let default = &refs.default;
            let on_default = git(&bare, &["merge-base", "--is-ancestor", &sha, default]).is_some();
            // Every PR that carries the commit, not only those headed by it. Once the commit is
            // on the default branch, only merged ones.
            let found: Vec<Value> = repo
                .prs
                .iter()
                .filter(|p| if on_default { p.merged } else { !p.closed })
                .filter(|p| {
                    let head = pr_head(&refs, p);
                    head == sha
                        || (git(&bare, &["merge-base", "--is-ancestor", &sha, &head]).is_some()
                            && git(&bare, &["merge-base", "--is-ancestor", &sha, &p.base])
                                .is_none())
                })
                .map(|p| pr_json(&url, repo, &refs, p))
                .collect();
            page(s, req, found, None)
        }
        ("GET", ["commits", rev @ ..]) => match commit(&bare, &rev.join("/")) {
            Some(sha)
                if req
                    .header("accept")
                    .is_some_and(|a| a.contains("github.sha")) =>
            {
                Reply {
                    status: 200,
                    headers: vec![("content-type", "application/vnd.github.sha".into())],
                    body: sha.into_bytes(),
                }
            }
            Some(sha) => {
                let (tree, parents) = tree_and_parents(&bare, &sha);
                Reply::json(
                    200,
                    json!({"sha": sha, "commit": {"tree": {"sha": tree}}, "parents": parents}),
                )
            }
            None => message(422, "No commit found for SHA"),
        },
        ("GET", ["pulls"]) => {
            let state = req.query("state").unwrap_or("open");
            let head = req
                .query("head")
                .map(|h| h.split_once(':').map_or(h, |(_, b)| b));
            let refs = refs(&bare);
            let found = repo
                .prs
                .iter()
                .filter(|p| state == "all" || (state == "open") != (p.merged || p.closed))
                .filter(|p| head.is_none_or(|h| h == p.branch))
                .filter(|p| req.query("base").is_none_or(|b| b == p.base))
                .map(|p| pr_json(&url, repo, &refs, p))
                .collect();
            page(s, req, found, None)
        }
        ("POST", ["pulls"]) if !user => forbidden(),
        ("POST", ["pulls"]) => create_pull(s, req, key),
        ("GET", ["pulls", n, tail @ ..]) | ("GET", ["issues", n, tail @ ..]) => {
            let Some(pr) = repo.prs.iter().find(|p| p.number.to_string() == *n) else {
                return not_found();
            };
            match (rest[0], tail) {
                (_, []) => Reply::json(200, pr_json(&url, repo, &refs(&bare), pr)),
                ("pulls", ["reviews"]) => page(s, req, pr.reviews.clone(), None),
                ("pulls", ["files"]) => {
                    let head = pr_head(&refs(&bare), pr);
                    let from = merge_base(&bare, &pr.base, &head).unwrap_or_default();
                    page(s, req, changed_files(&bare, &from, &head), None)
                }
                ("issues", ["labels"]) => {
                    let labels = pr.labels.iter().map(|l| json!({"name": l})).collect();
                    page(s, req, labels, None)
                }
                _ => unknown(s, req),
            }
        }
        ("GET", ["collaborators", login, "permission"]) => {
            let level = repo
                .permissions
                .get(&login.to_ascii_lowercase())
                .map_or("none", String::as_str);
            // `permission` is the legacy four-level value.
            let legacy = match level {
                "maintain" => "write",
                "triage" => "read",
                other => other,
            };
            Reply::json(
                200,
                json!({"permission": legacy, "role_name": level, "user": {"login": login}}),
            )
        }
        ("POST", ["check-runs"]) if user => message(403, "You must authenticate via a GitHub App."),
        ("POST", ["check-runs"]) => write_check(s, req, key, None),
        ("PATCH", ["check-runs", _]) if user => {
            message(403, "You must authenticate via a GitHub App.")
        }
        ("PATCH", ["check-runs", id]) => write_check(s, req, key, Some(id)),
        ("GET", ["check-runs", id]) => s
            .checks
            .iter()
            .find(|(k, c)| k == key && c.id.to_string() == *id)
            .map_or_else(not_found, |(_, c)| Reply::json(200, check_json(c))),
        ("POST", ["statuses", sha]) => {
            let body = req.json();
            let Some(sha) = commit(&bare, sha) else {
                return message(422, "No commit found for SHA");
            };
            let state = body["state"].as_str().unwrap_or_default();
            if !["error", "failure", "pending", "success"].contains(&state) {
                return message(422, "Validation Failed: state");
            }
            let context = body["context"].as_str().unwrap_or("default").to_string();
            let app_id = if user { 0 } else { APP_ID };
            s.statuses
                .push((key.into(), sha, context.clone(), state.into(), app_id));
            Reply::json(201, json!({"state": state, "context": context}))
        }
        ("GET", ["rules", "branches", branch @ ..]) => {
            let mut rules = Vec::new();
            if branch.join("/") == default_branch(&bare) && !repo.required.is_empty() {
                let checks: Vec<Value> = repo
                    .required
                    .iter()
                    .map(|(context, app_id)| {
                        let mut check = json!({"context": context});
                        if *app_id != 0 {
                            check["integration_id"] = (*app_id).into();
                        }
                        check
                    })
                    .collect();
                rules.push(json!({
                    "type": "required_status_checks",
                    "parameters": {"required_status_checks": checks,
                                   "strict_required_status_checks_policy": false},
                }));
            }
            page(s, req, rules, None)
        }
        ("POST", ["actions", "workflows", workflow, "dispatches"]) => {
            dispatch(s, req, key, user, workflow)
        }
        ("GET", ["actions", "runs"]) => {
            let found = s
                .runs
                .iter()
                .rev()
                .filter(|r| r.slug.eq_ignore_ascii_case(key) && !r.hidden)
                .filter(|r| {
                    req.query("head_sha")
                        .is_none_or(|sha| sha == r.info.head_sha)
                })
                .map(|r| run_json(&url, r))
                .collect();
            page(s, req, found, Some("workflow_runs"))
        }
        ("GET", ["actions", "runs", id, tail @ ..]) => {
            let Some(run) = s
                .runs
                .iter()
                .find(|r| r.slug.eq_ignore_ascii_case(key) && r.info.id.to_string() == *id)
            else {
                return not_found();
            };
            match tail {
                [] => Reply::json(200, run_json(&url, run)),
                ["jobs"] => page(s, req, run.jobs.clone(), Some("jobs")),
                _ => unknown(s, req),
            }
        }
        _ => unknown(s, req),
    }
}

fn tree_and_parents(bare: &Path, sha: &str) -> (String, Vec<Value>) {
    let out = git(bare, &["log", "-1", "--format=%T %P", sha]).unwrap_or_default();
    let mut ids = out.split_whitespace();
    let tree = ids.next().unwrap_or_default().to_string();
    (tree, ids.map(|p| json!({"sha": p})).collect())
}

fn trees(bare: &Path, rev: &str, recursive: bool) -> Reply {
    let Some(tree) = (!rev.starts_with('-'))
        .then(|| {
            git(
                bare,
                &["rev-parse", "--verify", "-q", &format!("{rev}^{{tree}}")],
            )
        })
        .flatten()
    else {
        return not_found();
    };
    let mut args = vec!["ls-tree"];
    if recursive {
        args.extend(["-r", "-t"]);
    }
    args.push(&tree);
    let entries: Vec<Value> = git(bare, &args)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (meta, path) = line.split_once('\t')?;
            let mut meta = meta.split(' ');
            let (mode, kind, sha) = (meta.next()?, meta.next()?, meta.next()?);
            Some(json!({"path": path, "mode": mode, "type": kind, "sha": sha}))
        })
        .collect();
    Reply::json(
        200,
        json!({"sha": tree, "tree": entries, "truncated": false}),
    )
}

fn blob(bare: &Path, sha: &str) -> Option<Vec<u8>> {
    if sha.starts_with('-') {
        return None;
    }
    let (ok, bytes) = run_git(bare, &["cat-file", "blob", sha]);
    ok.then_some(bytes)
}

/// Base64 in 60-character lines, as GitHub sends it.
fn wrapped(bytes: &[u8]) -> String {
    STANDARD
        .encode(bytes)
        .as_bytes()
        .chunks(60)
        .map(|line| format!("{}\n", String::from_utf8_lossy(line)))
        .collect()
}

/// (mode, kind, sha) of `path` in commit `at`.
fn entry(bare: &Path, at: &str, path: &str) -> Option<(String, String, String)> {
    let line = git(bare, &["ls-tree", at, "--", path])?;
    let mut meta = line.split_once('\t')?.0.split(' ');
    Some((
        meta.next()?.into(),
        meta.next()?.into(),
        meta.next()?.into(),
    ))
}

/// The regular file a symlink at `path` leads to, if it is one in this repo.
fn link_target(bare: &Path, at: &str, path: &str, link: &str) -> Option<String> {
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    for step in link.split('/') {
        match step {
            "." => {}
            ".." => {
                parts.pop()?;
            }
            step => parts.push(step),
        }
    }
    let (mode, _, sha) = entry(bare, at, &parts.join("/"))?;
    mode.starts_with("100").then_some(sha)
}

fn contents(bare: &Path, req: &Request, path: &str) -> Reply {
    let rev = req
        .query("ref")
        .map_or_else(|| default_branch(bare), Into::into);
    let Some(at) = commit(bare, &rev) else {
        return message(404, "No commit found for the ref");
    };
    let path = path.trim_end_matches('/');
    let accept = req.header("accept").unwrap_or_default();
    let as_object = accept.contains("github.object");
    let name = path.rsplit('/').next().unwrap_or(path);
    let found = if path.is_empty() {
        git(bare, &["rev-parse", &format!("{at}^{{tree}}")])
            .map(|sha| ("040000".into(), "tree".into(), sha))
    } else {
        entry(bare, &at, path)
    };
    let Some((mode, kind, mut sha)) = found else {
        return not_found();
    };
    if mode == "120000" {
        let link = blob(bare, &sha).unwrap_or_default();
        let link = String::from_utf8_lossy(&link).into_owned();
        // GitHub answers with the target when that is a normal file in the repo.
        match link_target(bare, &at, path, &link) {
            Some(target) => sha = target,
            None => {
                return Reply::json(
                    200,
                    json!({"type": "symlink", "target": link, "name": name, "path": path,
                           "sha": sha}),
                );
            }
        }
    }
    match kind.as_str() {
        "blob" => {
            let bytes = blob(bare, &sha).unwrap_or_default();
            if accept.contains("raw") {
                return Reply {
                    status: 200,
                    headers: vec![("content-type", "application/vnd.github.raw".into())],
                    body: bytes,
                };
            }
            let large = bytes.len() > 1024 * 1024;
            if large && !as_object {
                return message(403, "This API returns blobs up to 1 MB in size.");
            }
            let (encoding, content) = if large {
                ("none", String::new())
            } else {
                ("base64", wrapped(&bytes))
            };
            Reply::json(
                200,
                json!({"type": "file", "name": name, "path": path, "sha": sha,
                       "size": bytes.len(), "encoding": encoding, "content": content}),
            )
        }
        "tree" => {
            let entries: Vec<Value> = git(bare, &["ls-tree", &sha])
                .unwrap_or_default()
                .lines()
                .filter_map(|line| {
                    let (meta, name) = line.split_once('\t')?;
                    let mut meta = meta.split(' ');
                    let kind = match meta.next()? {
                        "040000" => "dir",
                        "120000" => "symlink",
                        // `file` before API version 2026-03-10.
                        "160000" if api_version(req) == CURRENT_API => "submodule",
                        _ => "file",
                    };
                    let child = format!("{path}/{name}");
                    Some(json!({"type": kind, "name": name, "sha": meta.nth(1)?,
                                "path": child.trim_start_matches('/')}))
                })
                .take(1000)
                .collect();
            if as_object {
                let dir = json!({"type": "dir", "name": name, "path": path, "sha": sha,
                                 "entries": entries});
                return Reply::json(200, dir);
            }
            Reply::json(200, Value::Array(entries))
        }
        _ => Reply::json(
            200,
            json!({"type": "submodule", "name": name, "path": path, "sha": sha}),
        ),
    }
}

fn compare(bare: &Path, range: &str) -> Reply {
    let Some((base, head)) = range.split_once("...") else {
        return not_found();
    };
    let head = head.split_once(':').map_or(head, |(_, b)| b);
    let (Some(base), Some(head)) = (commit(bare, base), commit(bare, head)) else {
        return not_found();
    };
    let Some(from) = merge_base(bare, &base, &head) else {
        return message(404, "No common ancestor");
    };
    let count = |range: String| -> u64 {
        git(bare, &["rev-list", "--count", &range])
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    let ahead = count(format!("{from}..{head}"));
    let behind = count(format!("{from}..{base}"));
    let status = match (ahead, behind) {
        (0, 0) => "identical",
        (_, 0) => "ahead",
        (0, _) => "behind",
        _ => "diverged",
    };
    let mut files = changed_files(bare, &from, &head);
    files.truncate(300);
    Reply::json(
        200,
        json!({"status": status, "ahead_by": ahead, "behind_by": behind, "total_commits": ahead,
               "base_commit": {"sha": base}, "merge_base_commit": {"sha": from},
               "files": files}),
    )
}

fn create_pull(s: &mut State, req: &Request, key: &str) -> Reply {
    let body = req.json();
    let field = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    let head = field("head");
    let branch = head.split_once(':').map_or(head.as_str(), |(_, b)| b);
    let base = field("base");
    let title = field("title");
    let repo = &s.repos[key];
    let invalid = |why: &str| message(422, &format!("Validation Failed: {why}"));
    let refs = refs(&repo.bare);
    let (Some(tip), Some(base_tip)) = (refs.tips.get(branch), refs.tips.get(&base)) else {
        return invalid("head or base branch does not exist");
    };
    if title.is_empty() {
        return invalid("title is missing");
    }
    if git(&repo.bare, &["merge-base", "--is-ancestor", tip, base_tip]).is_some() {
        return invalid(&format!("No commits between {base} and {branch}"));
    }
    if repo
        .prs
        .iter()
        .any(|p| !p.merged && !p.closed && p.branch == branch && p.base == base)
    {
        return invalid("A pull request already exists");
    }
    let (slug, author) = (repo.slug.clone(), s.user_login.clone());
    let number = s.create_pr(&slug, &refs, branch, &base, &author, false);
    let pr = s.pr_mut(&slug, number);
    pr.title = title;
    pr.body = field("body");
    let repo = &s.repos[key];
    let pr = &repo.prs[number as usize - 1];
    Reply::json(201, pr_json(&s.url, repo, &refs, pr))
}

fn write_check(s: &mut State, req: &Request, key: &str, id: Option<&str>) -> Reply {
    let body = req.json();
    let invalid = |why: &str| message(422, &format!("Invalid request: {why}"));
    let existing = match id {
        Some(id) => match s
            .checks
            .iter()
            .position(|(k, c)| k == key && c.id.to_string() == id)
        {
            Some(i) if s.checks[i].1.app_id != APP_ID => return forbidden(),
            Some(i) => Some(i),
            None => return not_found(),
        },
        None => None,
    };
    let mut check = match existing {
        Some(i) => s.checks[i].1.clone(),
        None => {
            let (Some(name), Some(sha)) = (body["name"].as_str(), body["head_sha"].as_str()) else {
                return invalid("name and head_sha are required");
            };
            if commit(&s.repos[key].bare, sha).as_deref() != Some(sha) {
                return invalid("No commit found for SHA");
            }
            StubCheckRun {
                id: 0,
                name: name.into(),
                head_sha: sha.into(),
                status: "queued".into(),
                conclusion: None,
                app_id: APP_ID,
                title: String::new(),
                summary: String::new(),
                details_url: String::new(),
            }
        }
    };
    if let Some(name) = body["name"].as_str() {
        check.name = name.into();
    }
    if let Some(status) = body["status"].as_str() {
        if !["queued", "in_progress", "completed"].contains(&status) {
            return invalid("status");
        }
        check.status = status.into();
        if status != "completed" {
            check.conclusion = None;
        }
    }
    if let Some(conclusion) = body["conclusion"].as_str() {
        const CONCLUSIONS: [&str; 7] = [
            "action_required",
            "cancelled",
            "failure",
            "neutral",
            "success",
            "skipped",
            "timed_out",
        ];
        if !CONCLUSIONS.contains(&conclusion) {
            return invalid("conclusion");
        }
        check.conclusion = Some(conclusion.into());
        check.status = "completed".into();
    }
    if check.status == "completed" && check.conclusion.is_none() {
        return invalid("conclusion is required when status is completed");
    }
    if let Some(output) = body.get("output") {
        let (Some(title), Some(summary)) = (output["title"].as_str(), output["summary"].as_str())
        else {
            return invalid("output needs title and summary");
        };
        if summary.chars().count() > 65535 {
            return invalid("output.summary is longer than 65535 characters");
        }
        check.title = title.into();
        check.summary = summary.into();
    }
    if let Some(url) = body["details_url"].as_str() {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return invalid("details_url must use http or https");
        }
        check.details_url = url.into();
    }
    let reply = |check: &StubCheckRun, status| Reply::json(status, check_json(check));
    match existing {
        Some(i) => {
            s.checks[i].1 = check.clone();
            reply(&check, 200)
        }
        None => {
            check.id = s.id();
            s.checks.push((key.into(), check.clone()));
            reply(&check, 201)
        }
    }
}

fn dispatch(s: &mut State, req: &Request, key: &str, user: bool, workflow: &str) -> Reply {
    let body = req.json();
    let repo = &s.repos[key];
    let bare = repo.bare.clone();
    let slug = repo.slug.clone();
    let given = body["ref"].as_str().unwrap_or_default();
    // A branch or tag name, never a SHA. A fork PR's branch isn't a ref of this repo.
    let name = given
        .strip_prefix("refs/heads/")
        .or_else(|| given.strip_prefix("refs/tags/"))
        .unwrap_or(given);
    let fork_only = repo.prs.iter().any(|p| p.fork && p.branch == name)
        && !repo.prs.iter().any(|p| !p.fork && p.branch == name);
    let target = ["heads", "tags"]
        .iter()
        .find_map(|kind| commit(&bare, &format!("refs/{kind}/{name}")));
    let Some(head_sha) = target.filter(|_| !fork_only) else {
        return message(422, &format!("No ref found for: {given}"));
    };
    let file = format!(".github/workflows/{workflow}");
    let default = default_branch(&bare);
    let exists = |rev: &str| git(&bare, &["show", &format!("{rev}:{file}")]);
    if exists(&default).is_none() {
        return not_found();
    }
    let yaml: Value = exists(&head_sha)
        .and_then(|y| serde_norway::from_str(&y).ok())
        .unwrap_or_default();
    let on = &yaml["on"];
    let has_trigger = on.get("workflow_dispatch").is_some()
        || on == "workflow_dispatch"
        || on
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "workflow_dispatch"));
    if !has_trigger {
        return message(422, "Workflow does not have 'workflow_dispatch' trigger");
    }
    let declared = on["workflow_dispatch"]["inputs"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let given_inputs = body["inputs"].as_object().cloned().unwrap_or_default();
    if given_inputs.len() > 25 {
        return message(422, "Invalid request: at most 25 inputs");
    }
    let mut inputs = BTreeMap::new();
    for (input, value) in given_inputs {
        if !declared.contains_key(&input) {
            return message(422, &format!("Unexpected inputs provided: [\"{input}\"]"));
        }
        let value = match value {
            Value::String(v) => v,
            Value::Bool(v) => v.to_string(),
            Value::Number(v) => v.to_string(),
            _ => return message(422, "Invalid value for input"),
        };
        inputs.insert(input, value);
    }
    for (input, spec) in &declared {
        if spec["required"] == json!(true)
            && spec.get("default").is_none()
            && !inputs.contains_key(input)
        {
            return message(422, &format!("Required input '{input}' not provided"));
        }
    }
    let actor = if user {
        s.user_login.clone()
    } else {
        let bot = || format!("{APP_SLUG}[bot]");
        s.run_actor.clone().unwrap_or_else(bot)
    };
    let id = s.new_run(&slug, workflow, name, &actor, "workflow_dispatch");
    let run = s.runs.last_mut().expect("new run");
    run.info.inputs = inputs;
    run.by_app = !user;
    if api_version(req) != CURRENT_API {
        // Older versions answer without a body.
        return Reply {
            status: 204,
            headers: Vec::new(),
            body: Vec::new(),
        };
    }
    let url = format!("{}/{slug}/actions/runs/{id}", s.url);
    Reply::json(
        200,
        json!({"workflow_run_id": id, "run_url": url, "html_url": url}),
    )
}
