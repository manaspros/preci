//! The parts of GitLab's REST API, webhooks and merge rules that preci touches, backed by bare
//! repositories on disk. One token, a member of every added project.
//!
//! The shapes and rules are those of <https://docs.gitlab.com/api/rest/> and
//! <https://docs.gitlab.com/user/project/integrations/webhooks/>. How a commit status moves from
//! one state to the next comes from GitLab's source, `Ci::CreateCommitStatusService`.
//!
//! Pushing to a bare repo tells nobody: call [`StubGitlab::sync`]. Merge requests get their new
//! head then, as on GitLab, where that happens a moment after the push.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};

use crate::{Reply, Request, Server, decode, encode, random_hex};

/// Who the token belongs to.
const BOT: &str = "preci-bot";
const DEVELOPER: u64 = 30;
const REPORTER: u64 = 20;

/// A commit status, newest last in the list it is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubStatus {
    pub id: u64,
    pub pipeline: u64,
    pub sha: String,
    pub name: String,
    pub state: String,
    pub description: String,
    pub target_url: String,
    pub author: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubPipeline {
    pub id: u64,
    pub sha: String,
    pub r#ref: String,
    /// `push`, `api`, `merge_request_event`, `external`, …
    pub source: String,
    pub variables: BTreeMap<String, String>,
}

/// A webhook the stub sent. `status` is the receiver's answer, 0 if it couldn't be reached.
#[derive(Debug, Clone)]
pub struct StubHook {
    pub id: String,
    pub event: String,
    pub payload: Value,
    pub status: u16,
}

/// An API request the stub received. `path` is as sent, so `%2F` stays visible.
#[derive(Debug, Clone)]
pub struct StubCallToGitlab {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Value,
}

struct Version {
    id: u64,
    head: String,
    at: i64,
}

struct Mr {
    iid: u64,
    branch: String,
    author: String,
    fork: bool,
    closed: bool,
    /// Oldest first.
    versions: Vec<Version>,
    /// (user, action, label, time)
    label_events: Vec<(String, &'static str, String, i64)>,
    /// (user, time)
    approvals: Vec<(String, i64)>,
    /// (user, state)
    reviewers: Vec<(String, &'static str)>,
}

impl Mr {
    fn head(&self) -> &str {
        self.versions.last().map_or("", |v| &v.head)
    }
}

struct Project {
    id: u64,
    path: String,
    bare: PathBuf,
    mrs: Vec<Mr>,
    must_succeed: bool,
    ci_config_path: String,
    members: HashMap<String, u64>,
    /// Groups the project was shared with, and their role.
    shared: BTreeMap<String, u64>,
    tips: BTreeMap<String, String>,
}

struct Pipeline {
    info: StubPipeline,
    project: String,
    /// Without the commit statuses.
    status: &'static str,
    created_at: i64,
    jobs: Vec<Value>,
}

/// An answer for the next request whose path contains `part`.
struct Failure {
    part: String,
    status: u16,
    headers: Vec<(&'static str, String)>,
}

#[derive(Default)]
struct State {
    url: String,
    clock: Option<i64>,
    next_id: u64,
    version: String,
    token: String,
    projects: BTreeMap<String, Project>,
    /// Group path to its direct members.
    groups: BTreeMap<String, Vec<String>>,
    users: Vec<(u64, String, &'static str)>,
    pipelines: Vec<Pipeline>,
    statuses: Vec<StubStatus>,
    hook: Option<(String, String)>,
    hooks_sent: Vec<StubHook>,
    outbox: Vec<(String, Value)>,
    requests: Vec<StubCallToGitlab>,
    unknown: Vec<String>,
    fails: Vec<Failure>,
    compare_timeout: bool,
    /// Where the links to next pages point, if not here.
    pages_at: Option<String>,
    /// Leaves out the links to next pages.
    pages_unlinked: bool,
}

struct Shared(Mutex<State>);

pub struct StubGitlab {
    server: Server,
    shared: Arc<Shared>,
    token: String,
    signing_token: String,
}

// ---- git ----

fn run_git(bare: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(bare)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_AUTHOR_NAME", "GitLab")
        .env("GIT_AUTHOR_EMAIL", "noreply@gitlab.test")
        .env("GIT_COMMITTER_NAME", "GitLab")
        .env("GIT_COMMITTER_EMAIL", "noreply@gitlab.test")
        .output()
        .expect("run git");
    out.status.success().then_some(out.stdout)
}

fn git(bare: &Path, args: &[&str]) -> Option<String> {
    run_git(bare, args).map(|out| String::from_utf8_lossy(&out).trim_end().to_string())
}

/// The commit `rev` names. `rev` can't be read as an option.
fn commit(bare: &Path, rev: &str) -> Option<String> {
    if rev.is_empty() || rev.starts_with('-') {
        return None;
    }
    let rev = format!("{rev}^{{commit}}");
    git(bare, &["rev-parse", "--verify", "-q", &rev])
}

fn tips(bare: &Path) -> BTreeMap<String, String> {
    let format = "--format=%(refname:lstrip=2) %(objectname)";
    git(bare, &["for-each-ref", format, "refs/heads"])
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.rsplit_once(' '))
        .map(|(branch, sha)| (branch.to_string(), sha.to_string()))
        .collect()
}

fn default_branch(bare: &Path) -> String {
    git(bare, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_else(|| "main".into())
}

/// Entries of a root folder, folders first as GitLab lists them.
fn tree(bare: &Path, sha: &str) -> Vec<Value> {
    let out = run_git(bare, &["ls-tree", "-z", sha]).unwrap_or_default();
    let mut entries: Vec<Value> = String::from_utf8_lossy(&out)
        .split('\0')
        .filter_map(|line| {
            let (meta, name) = line.split_once('\t')?;
            let mut meta = meta.split(' ');
            let (mode, kind, id) = (meta.next()?, meta.next()?, meta.next()?);
            Some(json!({"id": id, "name": name, "type": kind, "path": name, "mode": mode}))
        })
        .collect();
    entries.sort_by_key(|entry| entry["type"] != "tree");
    entries
}

fn diffs(bare: &Path, from: &str, to: &str) -> Vec<Value> {
    let out = run_git(bare, &["diff", "--raw", "-z", "-M", from, to]).unwrap_or_default();
    let out = String::from_utf8_lossy(&out).into_owned();
    let mut fields = out.split('\0');
    let mut found = Vec::new();
    while let Some(meta) = fields.next().filter(|meta| !meta.is_empty()) {
        let status = meta.rsplit(' ').next().unwrap_or_default();
        let old = fields.next().unwrap_or_default();
        let renamed = status.starts_with('R');
        let new = if renamed {
            fields.next().unwrap_or_default()
        } else {
            old
        };
        found.push(json!({
            "old_path": old, "new_path": new, "renamed_file": renamed,
            "new_file": status == "A", "deleted_file": status == "D", "diff": "",
            "collapsed": false, "too_large": false, "generated_file": null,
        }));
    }
    found
}

// ---- JSON shapes ----

fn iso(unix: i64) -> String {
    let format = &time::format_description::well_known::Rfc3339;
    time::OffsetDateTime::from_unix_timestamp(unix)
        .ok()
        .and_then(|time| time.format(format).ok())
        .unwrap_or_default()
}

fn commit_json(bare: &Path, sha: &str) -> Value {
    let parents = git(bare, &["log", "-1", "--format=%P", sha]).unwrap_or_default();
    json!({"id": sha, "short_id": &sha[..8], "title": "change", "message": "change\n",
           "parent_ids": parents.split_whitespace().collect::<Vec<_>>()})
}

impl State {
    fn now(&self) -> i64 {
        self.clock.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs() as i64)
        })
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn project(&self, path: &str) -> &Project {
        self.projects
            .get(&path.to_ascii_lowercase())
            .unwrap_or_else(|| panic!("no project {path}: call add_repo first"))
    }

    fn project_mut(&mut self, path: &str) -> &mut Project {
        self.projects
            .get_mut(&path.to_ascii_lowercase())
            .unwrap_or_else(|| panic!("no project {path}: call add_repo first"))
    }

    fn mr(&self, path: &str, iid: u64) -> &Mr {
        let mrs = &self.project(path).mrs;
        mrs.iter().find(|mr| mr.iid == iid).expect("the MR exists")
    }

    fn mr_mut(&mut self, path: &str, iid: u64) -> &mut Mr {
        let mrs = &mut self.project_mut(path).mrs;
        mrs.iter_mut()
            .find(|mr| mr.iid == iid)
            .expect("the MR exists")
    }

    /// The person with this name, added on first use.
    fn user(&mut self, login: &str) -> Value {
        if !self.users.iter().any(|(_, name, _)| name == login) {
            let id = self.id();
            self.users.push((id, login.into(), "active"));
        }
        self.user_json(login)
    }

    fn user_json(&self, login: &str) -> Value {
        self.users
            .iter()
            .find(|(_, name, _)| name.eq_ignore_ascii_case(login))
            .map(|(id, name, state)| {
                json!({"id": id, "username": name, "name": name, "state": state,
                       "web_url": format!("{}/{name}", self.url)})
            })
            .unwrap_or_default()
    }

    fn project_json(&self, project: &Project) -> Value {
        json!({"id": project.id, "path_with_namespace": project.path,
               "web_url": format!("{}/{}", self.url, project.path),
               "default_branch": default_branch(&project.bare),
               "ci_config_path": project.ci_config_path,
               "only_allow_merge_if_pipeline_succeeds": project.must_succeed})
    }

    fn mr_json(&self, project: &Project, mr: &Mr, whole: bool) -> Value {
        let from = if mr.fork {
            project.id + 5000
        } else {
            project.id
        };
        let mut found = json!({
            "id": 7000 + mr.iid, "iid": mr.iid, "project_id": project.id, "title": mr.branch,
            "state": if mr.closed { "closed" } else { "opened" },
            "source_branch": mr.branch, "target_branch": default_branch(&project.bare),
            "source_project_id": from, "target_project_id": project.id,
            "author": self.user_json(&mr.author), "sha": mr.head(),
        });
        if whole {
            found["head_pipeline"] = self
                .head_pipeline(project, mr)
                .map(|pipeline| self.pipeline_json(pipeline))
                .unwrap_or_default();
        }
        found
    }

    fn pipeline_json(&self, pipeline: &Pipeline) -> Value {
        let project = self.project(&pipeline.project);
        json!({"id": pipeline.info.id, "project_id": project.id, "sha": pipeline.info.sha,
               "ref": pipeline.info.r#ref, "source": pipeline.info.source,
               "status": self.pipeline_status(pipeline), "created_at": iso(pipeline.created_at)})
    }

    /// The newest status of each name in a pipeline.
    fn latest(&self, pipeline: u64) -> Vec<&StubStatus> {
        let mut latest: BTreeMap<&str, &StubStatus> = BTreeMap::new();
        for status in self.statuses.iter().filter(|s| s.pipeline == pipeline) {
            latest.insert(&status.name, status);
        }
        latest.into_values().collect()
    }

    /// What the jobs and the commit statuses of a pipeline come to.
    fn pipeline_status(&self, pipeline: &Pipeline) -> &'static str {
        let latest = self.latest(pipeline.info.id);
        let any = |state: &str| pipeline.status == state || latest.iter().any(|s| s.state == state);
        ["running", "pending", "manual", "failed", "canceled"]
            .into_iter()
            .find(|state| any(state))
            .unwrap_or(match (pipeline.status, latest.is_empty()) {
                ("skipped", true) => "skipped",
                _ => "success",
            })
    }

    /// The pipeline that "Pipelines must succeed" looks at: merge request pipelines go first.
    fn head_pipeline(&self, project: &Project, mr: &Mr) -> Option<&Pipeline> {
        let ours = |p: &&Pipeline| p.project.eq_ignore_ascii_case(&project.path);
        let own_ref = format!("refs/merge-requests/{}/", mr.iid);
        let newest = |wanted: &dyn Fn(&Pipeline) -> bool| {
            self.pipelines
                .iter()
                .filter(ours)
                .filter(|p| wanted(p))
                .max_by_key(|p| p.info.id)
        };
        newest(&|p| p.info.r#ref.starts_with(&own_ref)).or_else(|| {
            newest(&|p| !mr.fork && p.info.r#ref == mr.branch && p.info.sha == mr.head())
        })
    }

    fn mergeable(&self, path: &str, iid: u64) -> Result<(), String> {
        let project = self.project(path);
        let mr = self.mr(path, iid);
        if mr.closed {
            return Err("the merge request is closed".into());
        }
        if !project.must_succeed {
            return Ok(());
        }
        match self
            .head_pipeline(project, mr)
            .map(|p| self.pipeline_status(p))
        {
            Some("success") => Ok(()),
            Some(status) => Err(format!("the pipeline is {status}")),
            None => Err("there is no pipeline".into()),
        }
    }

    fn hook(&mut self, path: &str, event: &str, user: &str, mut payload: Value) {
        self.user(user);
        payload["project"] = self.project_json(self.project(path));
        payload["user"] = self.user_json(user);
        self.outbox.push((event.into(), payload));
    }

    fn mr_hook(&mut self, path: &str, iid: u64, action: &str, user: &str, oldrev: Option<&str>) {
        let (project, mr) = (self.project(path), self.mr(path, iid));
        let mut attributes = self.mr_json(project, mr, false);
        attributes["action"] = action.into();
        attributes["last_commit"] = json!({"id": mr.head(), "message": "change\n"});
        if let Some(oldrev) = oldrev {
            attributes["oldrev"] = oldrev.into();
        }
        let payload = json!({"object_kind": "merge_request", "event_type": "merge_request",
                             "object_attributes": attributes, "changes": {}});
        self.hook(path, "Merge Request Hook", user, payload);
    }

    fn pipeline_hook(&mut self, id: u64) {
        let pipeline = self
            .pipelines
            .iter()
            .find(|p| p.info.id == id)
            .expect("the pipeline exists");
        let path = pipeline.project.clone();
        let mut payload = json!({"object_kind": "pipeline",
                                 "object_attributes": self.pipeline_json(pipeline)});
        let mut name = pipeline.info.r#ref.split('/');
        if let (Some("refs"), Some("merge-requests"), Some(iid)) =
            (name.next(), name.next(), name.next())
        {
            // It has the MR's number but not its head.
            payload["merge_request"] = json!({"iid": number(iid), "state": "opened"});
        }
        self.hook(&path, "Pipeline Hook", BOT, payload);
    }

    fn new_pipeline(&mut self, path: &str, branch: &str, sha: &str, source: &str) -> u64 {
        let id = self.id();
        let created_at = self.now();
        let external = source == "external";
        self.pipelines.push(Pipeline {
            info: StubPipeline {
                id,
                sha: sha.into(),
                r#ref: branch.into(),
                source: source.into(),
                variables: BTreeMap::new(),
            },
            project: self.project(path).path.clone(),
            status: if external { "success" } else { "pending" },
            created_at,
            jobs: Vec::new(),
        });
        id
    }

    fn sync(&mut self, path: &str) {
        let now = tips(&self.project(path).bare);
        let before = std::mem::replace(&mut self.project_mut(path).tips, now.clone());
        let zero = "0".repeat(40);
        let branches: Vec<&String> = now.keys().chain(before.keys()).collect();
        for branch in branches {
            let (old, new) = (before.get(branch), now.get(branch));
            if old == new {
                continue;
            }
            let payload = json!({"object_kind": "push", "event_name": "push",
                                 "ref": format!("refs/heads/{branch}"),
                                 "before": old.unwrap_or(&zero), "after": new.unwrap_or(&zero),
                                 "checkout_sha": new});
            // A deleted branch is in one of the two lists only, a moved one in both.
            let sent = self.outbox.iter().any(|(_, sent)| {
                sent["ref"] == payload["ref"] && sent["after"] == payload["after"]
            });
            if !sent {
                self.hook(path, "Push Hook", "dev", payload);
            }
        }
        let moved: Vec<(u64, String, String)> = self
            .project(path)
            .mrs
            .iter()
            .filter(|mr| !mr.closed)
            .filter_map(|mr| Some((mr, now.get(&mr.branch)?)))
            .filter(|(mr, tip)| mr.head() != tip.as_str())
            .map(|(mr, tip)| (mr.iid, mr.author.clone(), tip.clone()))
            .collect();
        for (iid, author, head) in moved {
            let (id, at) = (self.id(), self.now());
            let mr = self.mr_mut(path, iid);
            let old = mr.head().to_string();
            mr.versions.push(Version { id, head, at });
            self.mr_hook(path, iid, "update", &author, Some(&old));
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn flush(&self) {
        let pending = std::mem::take(&mut self.lock().outbox);
        for (event, payload) in pending {
            self.deliver(&random_hex(16), &event, payload);
        }
    }

    fn deliver(&self, id: &str, event: &str, payload: Value) {
        let (now, Some((url, token))) = ({
            let state = self.lock();
            (state.now(), state.hook.clone())
        }) else {
            return;
        };
        let body = payload.to_string();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(10)))
            .proxy(None)
            .build()
            .into();
        let status = agent
            .post(&url)
            .header("user-agent", "GitLab/19.1.0")
            .header("content-type", "application/json")
            .header("x-gitlab-event", event)
            .header("webhook-id", id)
            .header("webhook-timestamp", now.to_string())
            .header("webhook-signature", sign(&token, id, now, &body))
            .send(&body)
            .map_or(0, |response| response.status().as_u16());
        self.lock().hooks_sent.push(StubHook {
            id: id.into(),
            event: event.into(),
            payload,
            status,
        });
    }
}

/// The `webhook-signature` header.
fn sign(token: &str, id: &str, timestamp: i64, body: &str) -> String {
    let key = STANDARD
        .decode(token.trim_start_matches("whsec_"))
        .expect("a signing token");
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&key).expect("any key length");
    mac.update(format!("{id}.{timestamp}.{body}").as_bytes());
    format!("v1,{}", STANDARD.encode(mac.finalize().into_bytes()))
}

// ---- the test-facing API ----

impl StubGitlab {
    pub fn start() -> Self {
        let token = format!("glpat-{}", random_hex(10));
        let key: Vec<u8> = random_hex(16).into_bytes();
        let shared = Arc::new(Shared(Mutex::new(State {
            next_id: 1000,
            version: "19.1.0-ee".into(),
            token: token.clone(),
            ..State::default()
        })));
        let handler = shared.clone();
        let server = Server::start(move |request| {
            let reply = handle(&handler, &request);
            handler.flush();
            reply
        });
        shared.lock().url = server.url();
        shared.lock().user(BOT);
        StubGitlab {
            server,
            shared,
            token,
            signing_token: format!("whsec_{}", STANDARD.encode(key)),
        }
    }

    pub fn url(&self) -> String {
        self.server.url()
    }

    /// The access token of the user `preci-bot`.
    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn signing_token(&self) -> &str {
        &self.signing_token
    }

    /// What `GET /version` says.
    pub fn set_version(&self, version: &str) {
        self.shared.lock().version = version.into();
    }

    /// Add a project (`group/sub/app`) served from the bare repository at `bare`.
    pub fn add_repo(&self, path: &str, bare: &Path) {
        let mut state = self.shared.lock();
        let id = state.id();
        let project = Project {
            id,
            path: path.into(),
            bare: bare.into(),
            mrs: Vec::new(),
            must_succeed: false,
            ci_config_path: String::new(),
            members: HashMap::new(),
            shared: BTreeMap::new(),
            tips: tips(bare),
        };
        state.projects.insert(path.to_ascii_lowercase(), project);
    }

    /// Open a merge request from `branch` to the default branch.
    pub fn open_pr(&self, path: &str, branch: &str, author: &str, fork: bool) -> u64 {
        let iid = {
            let mut state = self.shared.lock();
            state.user(author);
            let (id, at) = (state.id(), state.now());
            let project = state.project_mut(path);
            let head = commit(&project.bare, &format!("refs/heads/{branch}"))
                .unwrap_or_else(|| panic!("no branch {branch} in {path}"));
            let iid = project.mrs.len() as u64 + 1;
            project.mrs.push(Mr {
                iid,
                branch: branch.into(),
                author: author.into(),
                fork,
                closed: false,
                versions: vec![Version { id, head, at }],
                label_events: Vec::new(),
                approvals: Vec::new(),
                reviewers: Vec::new(),
            });
            state.mr_hook(path, iid, "open", author, None);
            iid
        };
        self.shared.flush();
        iid
    }

    pub fn close_pr(&self, path: &str, iid: u64) {
        self.shared.lock().mr_mut(path, iid).closed = true;
    }

    /// Turn "Pipelines must succeed" on or off.
    pub fn require_pipelines(&self, path: &str, on: bool) {
        self.shared.lock().project_mut(path).must_succeed = on;
    }

    /// The project's own place for its CI file. Empty means `.gitlab-ci.yml`.
    pub fn set_ci_config_path(&self, path: &str, config: &str) {
        self.shared.lock().project_mut(path).ci_config_path = config.into();
    }

    pub fn mergeable(&self, path: &str, iid: u64) -> Result<(), String> {
        self.shared.lock().mergeable(path, iid)
    }

    /// `APPROVED` or `CHANGES_REQUESTED`. GitLab keeps an approval when changes are requested.
    pub fn review(&self, path: &str, iid: u64, login: &str, state: &str) {
        {
            let mut s = self.shared.lock();
            s.user(login);
            let at = s.now();
            let mr = s.mr_mut(path, iid);
            let approve = state.eq_ignore_ascii_case("APPROVED");
            mr.reviewers.retain(|(user, _)| user != login);
            if approve {
                mr.approvals.retain(|(user, _)| user != login);
                mr.approvals.push((login.into(), at));
            }
            let shown = if approve {
                "approved"
            } else {
                "requested_changes"
            };
            mr.reviewers.push((login.into(), shown));
            let action = if approve { "approval" } else { "update" };
            s.mr_hook(path, iid, action, login, None);
        }
        self.shared.flush();
    }

    pub fn label(&self, path: &str, iid: u64, login: &str, label: &str) {
        self.label_event(path, iid, login, "add", label);
    }

    pub fn unlabel(&self, path: &str, iid: u64, login: &str, label: &str) {
        self.label_event(path, iid, login, "remove", label);
    }

    fn label_event(&self, path: &str, iid: u64, login: &str, action: &'static str, label: &str) {
        {
            let mut s = self.shared.lock();
            s.user(login);
            let at = s.now();
            let events = &mut s.mr_mut(path, iid).label_events;
            events.push((login.into(), action, label.into(), at));
            s.mr_hook(path, iid, "update", login, None);
        }
        self.shared.flush();
    }

    /// Announce branches pushed to the bare repo since the last call.
    pub fn sync(&self, path: &str) {
        self.shared.lock().sync(path);
        self.shared.flush();
    }

    /// A role of a person in a project: 30 is Developer, 20 Reporter.
    pub fn set_access(&self, path: &str, login: &str, level: u64) {
        let mut state = self.shared.lock();
        state.user(login);
        let members = &mut state.project_mut(path).members;
        members.insert(login.to_ascii_lowercase(), level);
    }

    pub fn add_developer(&self, path: &str, login: &str) {
        self.set_access(path, login, DEVELOPER);
    }

    pub fn add_reporter(&self, path: &str, login: &str) {
        self.set_access(path, login, REPORTER);
    }

    /// Makes a person a direct member of a group.
    pub fn add_group_member(&self, group: &str, login: &str) {
        let mut state = self.shared.lock();
        state.user(login);
        let members = state.groups.entry(group.to_ascii_lowercase()).or_default();
        members.push(login.to_ascii_lowercase());
    }

    /// Shares a project with a group, which the token's user can see.
    pub fn share_with(&self, path: &str, group: &str, level: u64) {
        let mut state = self.shared.lock();
        let shared = &mut state.project_mut(path).shared;
        shared.insert(group.into(), level);
    }

    pub fn block_user(&self, login: &str) {
        let mut state = self.shared.lock();
        state.user(login);
        for user in state.users.iter_mut().filter(|(_, name, _)| name == login) {
            user.2 = "blocked";
        }
    }

    /// Pipelines started through the API.
    pub fn dispatched(&self, path: &str) -> Vec<StubPipeline> {
        self.pipelines(path)
            .into_iter()
            .filter(|pipeline| pipeline.source == "api")
            .collect()
    }

    pub fn pipelines(&self, path: &str) -> Vec<StubPipeline> {
        self.shared
            .lock()
            .pipelines
            .iter()
            .filter(|p| p.project.eq_ignore_ascii_case(path))
            .map(|p| p.info.clone())
            .collect()
    }

    /// A pipeline of `branch` that someone else started, such as a `push` one.
    pub fn start_run(&self, path: &str, branch: &str, source: &str) -> u64 {
        let id = {
            let mut state = self.shared.lock();
            let sha = commit(&state.project(path).bare, branch).expect("the branch exists");
            let id = state.new_pipeline(path, branch, &sha, source);
            state.pipeline_hook(id);
            id
        };
        self.shared.flush();
        id
    }

    /// A pipeline of a merge request. A `merged` one runs on a temporary merge with the target.
    pub fn start_mr_run(&self, path: &str, iid: u64, merged: bool) -> u64 {
        let id = {
            let mut state = self.shared.lock();
            let bare = state.project(path).bare.clone();
            let head = state.mr(path, iid).head().to_string();
            let (sha, kind) = if merged {
                let tree = format!("{head}^{{tree}}");
                let base = default_branch(&bare);
                let args = [
                    "commit-tree",
                    &tree,
                    "-p",
                    &base,
                    "-p",
                    &head,
                    "-m",
                    "merge",
                ];
                let sha = git(&bare, &args).expect("git commit-tree");
                let name = format!("refs/merge-requests/{iid}/merge");
                git(&bare, &["update-ref", &name, &sha]).expect("git update-ref");
                (sha, "merge")
            } else {
                (head, "head")
            };
            let name = format!("refs/merge-requests/{iid}/{kind}");
            let id = state.new_pipeline(path, &name, &sha, "merge_request_event");
            state.pipeline_hook(id);
            id
        };
        self.shared.flush();
        id
    }

    /// End a pipeline with (job name, job status, seconds), in GitLab's words.
    pub fn finish_run(&self, id: u64, jobs: &[(&str, &str, u32)]) {
        {
            let mut state = self.shared.lock();
            let now = state.now();
            let has = |status: &str| jobs.iter().any(|job| job.1 == status);
            let status = if has("manual") {
                "manual"
            } else if has("failed") {
                "failed"
            } else if has("canceled") {
                "canceled"
            } else if !jobs.is_empty() && jobs.iter().all(|job| job.1 == "skipped") {
                "skipped"
            } else {
                "success"
            };
            let mut made = Vec::new();
            for (name, job_status, seconds) in jobs {
                let ran = matches!(*job_status, "success" | "failed" | "canceled");
                let job_id = state.id();
                made.push(json!({
                    "id": job_id, "name": name, "status": job_status, "stage": "test",
                    "allow_failure": false, "duration": seconds,
                    "started_at": ran.then(|| iso(now - i64::from(*seconds))),
                    "finished_at": ran.then(|| iso(now)),
                    "pipeline": {"id": id, "status": status},
                }));
            }
            let pipeline = state
                .pipelines
                .iter_mut()
                .find(|p| p.info.id == id)
                .expect("the pipeline exists");
            pipeline.status = status;
            // Newest first.
            made.reverse();
            pipeline.jobs = made;
            state.pipeline_hook(id);
        }
        self.shared.flush();
    }

    /// Every commit status with this name on `sha`, oldest first.
    pub fn statuses(&self, sha: &str, name: &str) -> Vec<StubStatus> {
        let state = self.shared.lock();
        let wanted = |s: &&StubStatus| s.sha == sha && s.name == name;
        state.statuses.iter().filter(wanted).cloned().collect()
    }

    /// A commit status from someone else, as any Developer can post one.
    pub fn post_status(&self, pipeline: u64, name: &str, state: &str, author: &str) {
        let mut s = self.shared.lock();
        let id = s.id();
        let sha = s
            .pipelines
            .iter()
            .find(|p| p.info.id == pipeline)
            .map(|p| p.info.sha.clone())
            .expect("the pipeline exists");
        s.statuses.push(StubStatus {
            id,
            pipeline,
            sha,
            name: name.into(),
            state: state.into(),
            description: String::new(),
            target_url: String::new(),
            author: author.into(),
        });
    }

    /// Send webhooks to `url`, signed with `signing_token`.
    pub fn webhook_target(&self, url: &str, signing_token: &str) {
        self.shared.lock().hook = Some((url.into(), signing_token.into()));
    }

    pub fn deliveries(&self) -> Vec<StubHook> {
        self.shared.lock().hooks_sent.clone()
    }

    /// Send a webhook again under the same id, as "Resend Request" does.
    pub fn redeliver(&self, id: &str) {
        let sent = self.deliveries();
        let hook = sent.iter().find(|hook| hook.id == id).expect("it was sent");
        self.shared.deliver(id, &hook.event, hook.payload.clone());
    }

    /// The next request whose path contains `path_contains` fails with `status`. The message
    /// repeats the caller's token, which a client must not pass on.
    pub fn fail_next(&self, path_contains: &str, status: u16) {
        self.fail_next_with(path_contains, status, &[]);
    }

    pub fn fail_next_with(
        &self,
        path_contains: &str,
        status: u16,
        headers: &[(&'static str, &str)],
    ) {
        let headers = headers.iter().map(|(k, v)| (*k, v.to_string())).collect();
        let fail = Failure {
            part: path_contains.into(),
            status,
            headers,
        };
        self.shared.lock().fails.push(fail);
    }

    /// Comparisons hit GitLab's limits from now on: `compare_timeout` is true and files are missing.
    pub fn set_compare_timeout(&self, on: bool) {
        self.shared.lock().compare_timeout = on;
    }

    /// Links to next pages point at another server.
    pub fn link_pages_to(&self, url: &str) {
        self.shared.lock().pages_at = Some(url.into());
    }

    /// Lists say that there is a next page, but not where.
    pub fn hide_page_links(&self) {
        self.shared.lock().pages_unlinked = true;
    }

    pub fn requests(&self) -> Vec<StubCallToGitlab> {
        self.shared.lock().requests.clone()
    }

    /// `METHOD /path` of requests answered 501.
    pub fn unknown_requests(&self) -> Vec<String> {
        self.shared.lock().unknown.clone()
    }

    pub fn now(&self) -> i64 {
        self.shared.lock().now()
    }

    /// Sets the stub's clock and stops it there.
    pub fn set_time(&self, unix: i64) {
        self.shared.lock().clock = Some(unix);
    }
}

// ---- the HTTP API ----

fn message(status: u16, text: &str) -> Reply {
    Reply::json(status, json!({"message": text}))
}

fn not_found(what: &str) -> Reply {
    message(404, &format!("404 {what} Not Found"))
}

fn bearer(request: &Request) -> Option<&str> {
    let auth = request.header("authorization");
    auth.and_then(|auth| auth.strip_prefix("Bearer "))
        .or_else(|| request.header("private-token"))
}

fn handle(shared: &Shared, request: &Request) -> Reply {
    let mut state = shared.lock();
    state.requests.push(StubCallToGitlab {
        method: request.method.to_string(),
        path: request.path.clone(),
        query: request.query.clone(),
        body: request.json(),
    });
    let given = bearer(request).unwrap_or_default().to_string();
    let failing = state
        .fails
        .iter()
        .position(|fail| request.path.contains(&fail.part));
    if let Some(at) = failing {
        let Failure {
            status, headers, ..
        } = state.fails.remove(at);
        let mut reply = message(status, &format!("{status} refused for {given}"));
        for (name, value) in headers {
            reply = reply.header(name, value);
        }
        return reply;
    }
    if given != state.token {
        return message(401, "401 Unauthorized");
    }
    let segments: Vec<String> = request
        .path
        .trim_start_matches('/')
        .split('/')
        .map(|segment| decode(segment, false))
        .collect();
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    let method = request.method.as_str();
    let reply = match (method, &segments[..]) {
        ("GET", ["api", "v4", "version"]) => Some(Reply::json(
            200,
            json!({"version": state.version, "revision": "stub"}),
        )),
        ("GET", ["api", "v4", "user"]) => Some(Reply::json(200, state.user_json(BOT))),
        ("GET", ["api", "v4", "users"]) => {
            let user = state.user_json(request.query("username").unwrap_or_default());
            let found = if user.is_null() { vec![] } else { vec![user] };
            Some(Reply::json(200, found.into()))
        }
        ("GET", ["api", "v4", "groups", group, "members", id]) => {
            let member = state.users.iter().find(|user| user.0.to_string() == *id);
            let members = state.groups.get(&group.to_ascii_lowercase());
            Some(match (member, members) {
                (Some((_, name, _)), Some(members))
                    if members.contains(&name.to_ascii_lowercase()) =>
                {
                    let mut found = state.user_json(name);
                    found["access_level"] = DEVELOPER.into();
                    Reply::json(200, found)
                }
                _ => not_found("Member"),
            })
        }
        (_, ["api", "v4", "projects", path, rest @ ..]) => {
            let key = path.to_ascii_lowercase();
            if state.projects.contains_key(&key) {
                project_call(&mut state, request, method, &key, rest)
            } else {
                Some(not_found("Project"))
            }
        }
        _ => None,
    };
    reply.unwrap_or_else(|| {
        let call = format!("{method} {}", request.path);
        state.unknown.push(call.clone());
        message(501, &format!("the stub doesn't know {call}"))
    })
}

fn number(text: &str) -> u64 {
    text.parse().unwrap_or_default()
}

fn paged(state: &State, request: &Request, items: Vec<Value>) -> Reply {
    let size = number(request.query("per_page").unwrap_or("20")).clamp(1, 100) as usize;
    let page = number(request.query("page").unwrap_or("1")).max(1) as usize;
    let total = items.len();
    let shown: Vec<Value> = items
        .into_iter()
        .skip((page - 1) * size)
        .take(size)
        .collect();
    let more = page * size < total;
    let mut reply = Reply::json(200, shown.into())
        .header("x-total", total.to_string())
        .header("x-page", page.to_string())
        .header(
            "x-next-page",
            if more {
                (page + 1).to_string()
            } else {
                String::new()
            },
        );
    if more && !state.pages_unlinked {
        let mut query: Vec<String> = request
            .query
            .iter()
            .filter(|(name, _)| name != "page")
            .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
            .collect();
        query.push(format!("page={}", page + 1));
        let base = state.pages_at.as_ref().unwrap_or(&state.url);
        let link = format!("<{base}{}?{}>; rel=\"next\"", request.path, query.join("&"));
        reply = reply.header("link", link);
    }
    reply
}

fn project_call(
    state: &mut State,
    request: &Request,
    method: &str,
    key: &str,
    rest: &[&str],
) -> Option<Reply> {
    let bare = state.project(key).bare.clone();
    let query = |name: &str| request.query(name).unwrap_or_default();
    let ok = |body: Value| Some(Reply::json(200, body));
    match (method, rest) {
        ("GET", []) => ok(state.project_json(state.project(key))),
        ("GET", ["repository", "branches", branch]) => {
            match commit(&bare, &format!("refs/heads/{branch}")) {
                Some(sha) => ok(json!({"name": branch, "commit": commit_json(&bare, &sha)})),
                None => Some(not_found("Branch")),
            }
        }
        ("GET", ["repository", "commits", rev]) => match commit(&bare, rev) {
            Some(sha) => ok(commit_json(&bare, &sha)),
            None => Some(not_found("Commit")),
        },
        ("GET", ["repository", "commits", sha, "statuses"]) => {
            let wanted = |p: &&Pipeline| {
                let (id, branch) = (query("pipeline_id"), query("ref"));
                (id.is_empty() || p.info.id == number(id))
                    && (branch.is_empty() || p.info.r#ref == branch)
            };
            let found: Vec<Value> = state
                .pipelines
                .iter()
                .filter(wanted)
                .flat_map(|p| state.latest(p.info.id))
                .filter(|s| s.sha == *sha && s.name == query("name"))
                .map(|s| status_json(state, s))
                .collect();
            Some(paged(state, request, found))
        }
        ("GET", ["repository", "merge_base"]) => {
            let refs: Vec<&str> = request
                .query
                .iter()
                .filter(|(name, _)| name == "refs[]")
                .map(|(_, value)| value.as_str())
                .collect();
            let [one, two] = refs[..] else {
                return Some(message(400, "Provide exactly 2 refs"));
            };
            let (Some(one), Some(two)) = (commit(&bare, one), commit(&bare, two)) else {
                return Some(message(400, "Could not find ref"));
            };
            match git(&bare, &["merge-base", &one, &two]) {
                Some(sha) => ok(commit_json(&bare, &sha)),
                None => Some(not_found("Merge Base")),
            }
        }
        ("GET", ["repository", "compare"]) => {
            let (Some(from), Some(to)) = (commit(&bare, query("from")), commit(&bare, query("to")))
            else {
                return Some(not_found("Ref"));
            };
            let from = git(&bare, &["merge-base", &from, &to])?;
            let mut files = diffs(&bare, &from, &to);
            if state.compare_timeout {
                files.truncate(1);
            }
            ok(
                json!({"commits": [], "diffs": files, "compare_timeout": state.compare_timeout,
                      "compare_same_ref": from == to}),
            )
        }
        ("GET", ["repository", "files", path]) => {
            let blob = commit(&bare, query("ref"))
                .and_then(|sha| {
                    git(
                        &bare,
                        &["rev-parse", "-q", "--verify", &format!("{sha}:{path}")],
                    )
                })
                .filter(|id| git(&bare, &["cat-file", "-t", id]).as_deref() == Some("blob"));
            let Some(blob) = blob else {
                return Some(not_found("File"));
            };
            let content = run_git(&bare, &["cat-file", "blob", &blob])?;
            ok(
                json!({"file_path": path, "encoding": "base64", "content": STANDARD.encode(content),
                      "ref": query("ref"), "blob_id": blob}),
            )
        }
        ("GET", ["repository", "tree"]) => match commit(&bare, query("ref")) {
            Some(sha) => Some(paged(state, request, tree(&bare, &sha))),
            None => Some(not_found("Tree")),
        },
        ("GET", ["groups"]) => {
            let project = state.project(key);
            let mut groups: Vec<&str> = Vec::new();
            // The groups that the project is in.
            for (at, _) in project.path.match_indices('/') {
                groups.push(&project.path[..at]);
            }
            if query("with_shared") == "true" {
                let least = number(query("shared_min_access_level"));
                let shared = project.shared.iter().filter(|(_, level)| **level >= least);
                groups.extend(shared.map(|(group, _)| group.as_str()));
            }
            let found = groups
                .into_iter()
                .map(|path| json!({"full_path": path}))
                .collect();
            Some(paged(state, request, found))
        }
        ("GET", ["members", "all", id]) => {
            let user = state.users.iter().find(|user| user.0.to_string() == *id);
            let level = |name: &str| state.project(key).members.get(&name.to_ascii_lowercase());
            match user.and_then(|user| Some((user, level(&user.1)?))) {
                Some(((_, name, _), level)) => {
                    let mut found = state.user_json(name);
                    found["access_level"] = (*level).into();
                    ok(found)
                }
                None => Some(not_found("Member")),
            }
        }
        ("GET", ["merge_requests"]) => {
            let project = state.project(key);
            let found = project
                .mrs
                .iter()
                .filter(|mr| query("state") != "opened" || !mr.closed)
                .map(|mr| state.mr_json(project, mr, false))
                .collect();
            Some(paged(state, request, found))
        }
        ("GET", ["merge_requests", iid, rest @ ..]) => {
            let iid = number(iid);
            if !state.project(key).mrs.iter().any(|mr| mr.iid == iid) {
                return Some(not_found("Merge Request"));
            }
            merge_request_call(state, request, key, iid, rest)
        }
        ("POST", ["statuses", sha]) => Some(set_status(state, request, key, sha)),
        ("POST", ["pipeline"]) => {
            let body = request.json();
            let branch = body["ref"].as_str().unwrap_or_default();
            let Some(sha) = commit(&bare, &format!("refs/heads/{branch}")) else {
                return Some(message(400, "Reference not found"));
            };
            let id = state.new_pipeline(key, branch, &sha, "api");
            let pipeline = state.pipelines.last_mut().expect("just added");
            for variable in body["variables"].as_array().into_iter().flatten() {
                pipeline.info.variables.insert(
                    variable["key"].as_str().unwrap_or_default().into(),
                    variable["value"].as_str().unwrap_or_default().into(),
                );
            }
            state.pipeline_hook(id);
            let made = state.pipeline_json(state.pipelines.last().expect("just added"));
            Some(Reply::json(201, made))
        }
        ("GET", ["pipelines"]) => {
            let project = &state.project(key).path;
            let found = state
                .pipelines
                .iter()
                .rev()
                .filter(|p| p.project == *project && p.info.sha == query("sha"))
                .map(|p| state.pipeline_json(p))
                .collect();
            Some(paged(state, request, found))
        }
        ("GET", ["pipelines", id, rest @ ..]) => {
            let project = &state.project(key).path;
            let wanted = |p: &&Pipeline| p.project == *project && p.info.id == number(id);
            let Some(pipeline) = state.pipelines.iter().find(wanted) else {
                return Some(not_found("Pipeline"));
            };
            match rest {
                [] => ok(state.pipeline_json(pipeline)),
                ["jobs"] => Some(paged(state, request, pipeline.jobs.clone())),
                _ => None,
            }
        }
        _ => None,
    }
}

fn merge_request_call(
    state: &State,
    request: &Request,
    key: &str,
    iid: u64,
    rest: &[&str],
) -> Option<Reply> {
    let (project, mr) = (state.project(key), state.mr(key, iid));
    let ok = |body: Value| Some(Reply::json(200, body));
    match rest {
        [] => ok(state.mr_json(project, mr, true)),
        ["versions"] => {
            // Newest first.
            let found = mr.versions.iter().rev().map(|version| {
                json!({"id": version.id, "head_commit_sha": version.head,
                       "created_at": iso(version.at), "state": "collected"})
            });
            Some(paged(state, request, found.collect()))
        }
        ["approvals"] => {
            let by = mr
                .approvals
                .iter()
                .map(|(user, at)| json!({"user": state.user_json(user), "approved_at": iso(*at)}));
            ok(json!({"approved": !mr.approvals.is_empty(), "approved_by": by.collect::<Vec<_>>()}))
        }
        ["reviewers"] => {
            let found = mr
                .reviewers
                .iter()
                .map(|(user, shown)| json!({"user": state.user_json(user), "state": shown}));
            Some(paged(state, request, found.collect()))
        }
        ["resource_label_events"] => {
            let found = mr.label_events.iter().map(|(user, action, label, at)| {
                json!({"user": state.user_json(user), "created_at": iso(*at),
                       "resource_type": "MergeRequest", "label": {"name": label},
                       "action": action})
            });
            Some(paged(state, request, found.collect()))
        }
        _ => None,
    }
}

fn status_json(state: &State, status: &StubStatus) -> Value {
    json!({"id": status.id, "sha": status.sha, "name": status.name, "status": status.state,
           "description": status.description, "target_url": status.target_url,
           "author": state.user_json(&status.author), "allow_failure": false})
}

/// Finds the pipeline that a status goes to, or makes one, then moves the status on.
fn set_status(state: &mut State, request: &Request, key: &str, sha: &str) -> Reply {
    let body = request.json();
    let text = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    let bare = state.project(key).bare.clone();
    if commit(&bare, sha).as_deref() != Some(sha) {
        return not_found("Commit");
    }
    let (new, name) = (text("state"), text("name"));
    for field in ["description", "target_url", "ref"] {
        if text(field).chars().count() > 255 {
            return message(
                400,
                &format!("{field} is too long (maximum is 255 characters)"),
            );
        }
    }
    let wanted = body["pipeline_id"].as_u64();
    let branch = text("ref");
    let path = state.project(key).path.clone();
    let found = state
        .pipelines
        .iter()
        .filter(|p| p.project == path && p.info.sha == sha)
        .filter(|p| branch.is_empty() || p.info.r#ref == branch)
        .filter(|p| wanted.is_none_or(|id| id == p.info.id))
        .map(|p| p.info.id)
        .max();
    let pipeline = match (found, wanted) {
        (Some(id), _) => id,
        (None, Some(_)) => return not_found("Pipeline for pipeline_id, sha and ref"),
        (None, None) => {
            let on = tips(&bare).into_iter().find(|(_, tip)| tip == sha);
            let Some(branch) = Some(branch).filter(|b| !b.is_empty()).or(on.map(|on| on.0)) else {
                return not_found("References for commit");
            };
            state.new_pipeline(key, &branch, sha, "external")
        }
    };
    // Only a waiting or running status of the same person is updated. Anything else is a new one.
    let open = state.statuses.iter().rposition(|s| {
        s.pipeline == pipeline
            && s.name == name
            && s.author == BOT
            && matches!(s.state.as_str(), "pending" | "running")
    });
    if new == "running" && open.is_some_and(|at| state.statuses[at].state == "running") {
        let why = "Cannot transition status via :run from :running (Reason(s): Status cannot \
                   transition via \"run\")";
        return message(400, why);
    }
    let id = match open {
        Some(at) => state.statuses[at].id,
        None => state.id(),
    };
    let status = StubStatus {
        id,
        pipeline,
        sha: sha.into(),
        name,
        state: new,
        description: text("description"),
        target_url: text("target_url"),
        author: BOT.into(),
    };
    let reply = Reply::json(201, status_json(state, &status));
    match open {
        Some(at) => state.statuses[at] = status,
        None => state.statuses.push(status),
    }
    state.pipeline_hook(pipeline);
    reply
}
