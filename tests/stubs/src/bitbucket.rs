//! The parts of Bitbucket Cloud's REST API 2.0 that preci touches, backed by bare repositories on
//! disk. Response shapes follow <https://api.bitbucket.org/swagger.json>.
//!
//! Like Bitbucket, it gives abbreviated commit ids in pull requests and activity, keeps an approval
//! when the branch moves, has no tree hash, no labels and no groups. Pushing to a bare repo tells
//! nobody: call [`StubBitbucket::sync`] so that the PR notices the new commit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::{Reply, Request, Server, decode, random_hex};

/// Where the clock starts, as `preci_server::testutil::START`.
const START: i64 = 1_800_000_000;
/// As long as the hashes in pull requests are on Bitbucket.
const SHORT: usize = 12;

/// A build status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubStatus {
    pub key: String,
    pub state: String,
    pub name: String,
    pub description: String,
    pub url: String,
}

/// A pipeline started through the API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubPipeline {
    pub build_number: u64,
    pub uuid: String,
    pub slug: String,
    pub ref_name: String,
    pub commit: String,
    pub selector_type: String,
    pub selector_pattern: String,
    pub variables: BTreeMap<String, String>,
    pub completed: bool,
    /// Step name and result, such as `SUCCESSFUL` or `STOPPED`.
    pub steps: Vec<(String, String)>,
    pub started: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubBitbucketRequest {
    pub method: String,
    pub path: String,
    pub authorization: String,
}

struct Pr {
    id: u64,
    slug: String,
    branch: String,
    author: String,
    fork: bool,
    head: String,
    /// `(time, abbreviated source commit)`, oldest first.
    updates: Vec<(i64, String)>,
    approvals: Vec<(i64, String)>,
    /// `login` -> `approved` or `changes_requested`.
    participants: BTreeMap<String, String>,
}

struct State {
    now: i64,
    repos: BTreeMap<String, PathBuf>,
    prs: Vec<Pr>,
    /// PRs from forks name no repo.
    forks_deleted: bool,
    statuses: BTreeMap<(String, String), Vec<StubStatus>>,
    pipelines: Vec<StubPipeline>,
    permissions: BTreeMap<String, String>,
    requests: Vec<StubBitbucketRequest>,
    faults: Vec<(String, u16, String)>,
    next_origin: Option<String>,
    page_size: usize,
}

struct Shared {
    token: String,
    webhook_secret: String,
    state: Mutex<State>,
}

pub struct StubBitbucket {
    shared: Arc<Shared>,
    server: Server,
}

impl StubBitbucket {
    pub fn start() -> Self {
        let shared = Arc::new(Shared {
            token: format!("bbtoken-{}", random_hex(16)),
            webhook_secret: random_hex(24),
            state: Mutex::new(State {
                now: START,
                repos: BTreeMap::new(),
                prs: Vec::new(),
                forks_deleted: false,
                statuses: BTreeMap::new(),
                pipelines: Vec::new(),
                permissions: BTreeMap::new(),
                requests: Vec::new(),
                faults: Vec::new(),
                next_origin: None,
                page_size: 100,
            }),
        });
        let origin = Arc::new(std::sync::OnceLock::<String>::new());
        let (handled, at) = (shared.clone(), origin.clone());
        let server = Server::start(move |request| {
            handle(&handled, at.get().map_or("", String::as_str), &request)
        });
        origin.set(server.url()).expect("set once");
        Self { shared, server }
    }

    /// The API's address, with `/2.0`.
    pub fn api_url(&self) -> String {
        format!("{}/2.0", self.server.url())
    }

    /// A workspace access token that the stub accepts.
    pub fn token(&self) -> &str {
        &self.shared.token
    }

    pub fn webhook_secret(&self) -> &str {
        &self.shared.webhook_secret
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.shared)
    }

    /// `slug` is `workspace/repo`.
    pub fn add_repo(&self, slug: &str, bare: &Path) {
        self.state().repos.insert(slug.into(), bare.into());
    }

    /// The UUID that the stub gives `login`, with braces as Bitbucket writes it.
    pub fn uuid(login: &str) -> String {
        format!("{{{login}}}")
    }

    /// Opens a PR from `branch` into `main` and returns its id.
    pub fn open_pr(&self, slug: &str, branch: &str, author: &str, fork: bool) -> u64 {
        let mut state = self.state();
        let bare = state.repos[slug].clone();
        let head = rev_parse(&bare, branch).expect("the branch is there");
        if fork {
            state.repos.insert(fork_slug(slug), bare);
        }
        let (id, now) = (
            state.prs.iter().map(|pr| pr.id).max().unwrap_or(0) + 1,
            state.now,
        );
        state.prs.push(Pr {
            id,
            slug: slug.into(),
            branch: branch.into(),
            author: author.into(),
            fork,
            updates: vec![(now, head[..SHORT].into())],
            head,
            approvals: Vec::new(),
            participants: BTreeMap::new(),
        });
        id
    }

    /// The forks of `slug` can't be read any more, or (`deleted`) are gone.
    pub fn hide_forks(&self, slug: &str, deleted: bool) {
        let mut state = self.state();
        state.repos.remove(&fork_slug(slug));
        state.forks_deleted = deleted;
    }

    /// Makes PRs notice new commits.
    pub fn sync(&self, slug: &str) {
        let mut state = self.state();
        let (now, bare) = (state.now, state.repos[slug].clone());
        for pr in state.prs.iter_mut().filter(|pr| pr.slug == slug) {
            let head = rev_parse(&bare, &pr.branch).expect("the branch is there");
            if head != pr.head {
                pr.updates.push((now, head[..SHORT].into()));
                pr.head = head;
            }
        }
    }

    /// `login` approves the PR, or requests changes. Either stays when the branch moves.
    pub fn review(&self, slug: &str, pr: u64, login: &str, approve: bool) {
        let mut state = self.state();
        let now = state.now;
        let pr = find_pr(&mut state, slug, pr);
        if approve {
            pr.approvals.push((now, login.into()));
        } else {
            pr.approvals.retain(|(_, who)| who != login);
        }
        let answer = if approve {
            "approved"
        } else {
            "changes_requested"
        };
        pr.participants.insert(login.into(), answer.into());
    }

    /// `read`, `write` or `admin`.
    pub fn set_permission(&self, login: &str, level: &str) {
        self.state().permissions.insert(login.into(), level.into());
    }

    pub fn advance(&self, seconds: i64) {
        self.state().now += seconds;
    }

    pub fn statuses(&self, slug: &str, sha: &str) -> Vec<StubStatus> {
        let state = self.state();
        let found = state.statuses.get(&(slug.into(), sha.into()));
        found.cloned().unwrap_or_default()
    }

    /// Someone else posts a status with this key.
    pub fn set_status(&self, slug: &str, sha: &str, key: &str, word: &str) {
        let mut state = self.state();
        let list = state.statuses.get_mut(&(slug.into(), sha.into()));
        let status = list.and_then(|list| list.iter_mut().find(|status| status.key == key));
        status.expect("a status with this key").state = word.into();
    }

    pub fn close_pr(&self, slug: &str, id: u64) {
        let mut state = self.state();
        state.prs.retain(|pr| pr.slug != slug || pr.id != id);
    }

    pub fn pipelines(&self) -> Vec<StubPipeline> {
        self.state().pipelines.clone()
    }

    /// Ends a pipeline with these steps and results.
    pub fn finish_pipeline(&self, build_number: u64, steps: &[(&str, &str)]) {
        let mut state = self.state();
        let pipeline = state
            .pipelines
            .iter_mut()
            .find(|p| p.build_number == build_number)
            .expect("a pipeline");
        pipeline.completed = true;
        pipeline.steps = steps
            .iter()
            .map(|(name, result)| (name.to_string(), result.to_string()))
            .collect();
    }

    /// The next request whose path contains `part` gets `status` and `message`.
    pub fn fail_next(&self, part: &str, status: u16, message: &str) {
        self.state()
            .faults
            .push((part.into(), status, message.into()));
    }

    /// Lists answer with `size` items a page.
    pub fn set_page_size(&self, size: usize) {
        self.state().page_size = size;
    }

    /// `next` links point at `origin` from now on.
    pub fn set_next_origin(&self, origin: &str) {
        self.state().next_origin = Some(origin.into());
    }

    pub fn requests(&self) -> Vec<StubBitbucketRequest> {
        self.state().requests.clone()
    }
}

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.state.lock().unwrap_or_else(|e| e.into_inner())
}

fn fork_slug(slug: &str) -> String {
    let (_, name) = slug.split_once('/').expect("workspace/repo");
    format!("forker/{name}")
}

fn find_pr<'a>(state: &'a mut State, slug: &str, id: u64) -> &'a mut Pr {
    state
        .prs
        .iter_mut()
        .find(|pr| pr.slug == slug && pr.id == id)
        .expect("a PR")
}

fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    out.status.success().then_some(out.stdout)
}

fn line(dir: &Path, args: &[&str]) -> Option<String> {
    Some(String::from_utf8_lossy(&git(dir, args)?).trim().to_string())
}

fn rev_parse(dir: &Path, rev: &str) -> Option<String> {
    if rev.starts_with('-') {
        return None;
    }
    line(
        dir,
        &["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")],
    )
}

fn date(seconds: i64) -> String {
    OffsetDateTime::from_unix_timestamp(seconds)
        .ok()
        .and_then(|t| t.format(&Rfc3339).ok())
        .expect("a date")
}

fn error(status: u16, message: &str) -> Reply {
    Reply::json(
        status,
        json!({"type": "error", "error": {"message": message}}),
    )
}

fn not_found() -> Reply {
    error(404, "Resource not found")
}

fn user(login: &str) -> Value {
    json!({"type": "user", "uuid": StubBitbucket::uuid(login), "display_name": login,
           "nickname": login})
}

fn handle(shared: &Shared, origin: &str, request: &Request) -> Reply {
    let mut state = lock(shared);
    let authorization = request.header("authorization").unwrap_or_default();
    state.requests.push(StubBitbucketRequest {
        method: request.method.to_string(),
        path: request.path.clone(),
        authorization: authorization.into(),
    });
    if authorization != format!("Bearer {}", shared.token) {
        return error(401, "Token is invalid or expired");
    }
    if let Some(at) = state
        .faults
        .iter()
        .position(|(part, ..)| request.path.contains(part.as_str()))
    {
        let (_, status, message) = state.faults.remove(at);
        return error(status, &message);
    }
    let parts: Vec<String> = request.path.split('/').map(|p| decode(p, false)).collect();
    let parts: Vec<&str> = parts.iter().map(String::as_str).skip(1).collect();
    let reply = match parts[..] {
        [
            "2.0",
            "workspaces",
            workspace,
            "permissions",
            "repositories",
            repo,
        ] => Some(permissions(
            &state,
            origin,
            request,
            &format!("{workspace}/{repo}"),
        )),
        ["2.0", "repositories", workspace, repo, ref rest @ ..] => {
            let slug = format!("{workspace}/{repo}");
            state
                .repos
                .get(&slug)
                .cloned()
                .map(|bare| repository(&mut state, origin, request, &slug, &bare, rest))
        }
        _ => {
            return error(501, "the stub doesn't know this address");
        }
    };
    reply.unwrap_or_else(not_found)
}

/// One page of `values`, with a `next` link while more follow.
fn page(state: &State, origin: &str, request: &Request, values: Vec<Value>) -> Reply {
    let number: usize = request
        .query("page")
        .and_then(|p| p.parse().ok())
        .unwrap_or(1);
    let size = request
        .query("pagelen")
        .and_then(|p| p.parse().ok())
        .unwrap_or(10)
        .min(state.page_size);
    let from = (number - 1) * size;
    let more = from + size < values.len();
    let mut body = json!({"pagelen": size,
        "values": values.into_iter().skip(from).take(size).collect::<Vec<_>>()});
    if more {
        let origin = state.next_origin.as_deref().unwrap_or(origin);
        let query: Vec<String> = request
            .query
            .iter()
            .filter(|(k, _)| k != "page")
            .map(|(k, v)| format!("{k}={}", crate::encode(v)))
            .chain([format!("page={}", number + 1)])
            .collect();
        body["next"] = format!("{origin}{}?{}", request.path, query.join("&")).into();
    }
    Reply::json(200, body)
}

fn permissions(state: &State, origin: &str, request: &Request, slug: &str) -> Reply {
    if !state.repos.contains_key(slug) {
        return not_found();
    }
    let wanted = request
        .query("q")
        .and_then(|q| q.strip_prefix("user.uuid=\""))
        .and_then(|q| q.strip_suffix('"'));
    let values = state
        .permissions
        .iter()
        .filter(|(login, _)| wanted.is_none_or(|uuid| StubBitbucket::uuid(login) == uuid))
        .map(|(login, level)| {
            json!({"type": "repository_permission", "permission": level, "user": user(login)})
        })
        .collect();
    page(state, origin, request, values)
}

fn pull_request(state: &State, slug: &str, pr: &Pr, full: bool) -> Value {
    let source = if pr.fork {
        fork_slug(slug)
    } else {
        slug.into()
    };
    let mut body = json!({
        "type": "pullrequest",
        "id": pr.id,
        "state": "OPEN",
        "author": user(&pr.author),
        "source": {"branch": {"name": pr.branch}, "commit": {"hash": &pr.head[..SHORT]},
                   "repository": {"full_name": source}},
        "destination": {"branch": {"name": "main"}, "repository": {"full_name": slug}},
    });
    if pr.fork && state.forks_deleted {
        body["source"]["repository"] = Value::Null;
    }
    // Bitbucket leaves the participants out of lists.
    if full {
        let participants: Vec<Value> = pr
            .participants
            .iter()
            .map(|(login, answer)| {
                json!({"type": "participant", "user": user(login), "role": "REVIEWER",
                       "approved": answer == "approved", "state": answer})
            })
            .chain([json!({"type": "participant", "user": user(&pr.author),
                           "role": "PARTICIPANT", "approved": false, "state": null})])
            .collect();
        body["participants"] = participants.into();
    }
    body
}

/// Newest first, as Bitbucket lists it.
fn activity(pr: &Pr) -> Vec<Value> {
    let updates = pr.updates.iter().map(|(at, hash)| {
        (
            *at,
            json!({"update": {"date": date(*at), "state": "OPEN",
                   "source": {"commit": {"hash": hash}}}}),
        )
    });
    let approvals = pr.approvals.iter().map(|(at, login)| {
        (
            *at,
            json!({"approval": {"date": date(*at), "user": user(login)}}),
        )
    });
    let mut all: Vec<(i64, Value)> = updates.chain(approvals).collect();
    all.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    all.into_iter().map(|(_, value)| value).collect()
}

fn repository(
    state: &mut State,
    origin: &str,
    request: &Request,
    slug: &str,
    bare: &Path,
    rest: &[&str],
) -> Reply {
    let method = request.method.as_str();
    match (method, rest) {
        ("GET", []) => Reply::json(
            200,
            json!({"type": "repository", "full_name": slug,
                   "mainbranch": {"type": "branch", "name": "main"}}),
        ),
        ("GET", ["refs", "branches", name]) => {
            match rev_parse(bare, &format!("refs/heads/{name}")) {
                Some(hash) => Reply::json(200, json!({"name": name, "target": {"hash": hash}})),
                None => not_found(),
            }
        }
        ("GET", ["commit", rev]) => match rev_parse(bare, rev) {
            Some(hash) => Reply::json(200, json!({"type": "commit", "hash": hash})),
            None => not_found(),
        },
        ("GET", ["merge-base", spec]) => {
            let found = spec.split_once("..").and_then(|(a, b)| {
                line(
                    bare,
                    &["merge-base", &rev_parse(bare, a)?, &rev_parse(bare, b)?],
                )
            });
            match found {
                Some(hash) => Reply::json(200, json!({"type": "commit", "hash": hash})),
                None => not_found(),
            }
        }
        ("GET", ["diffstat", spec]) => diffstat(state, origin, request, bare, spec),
        ("GET", ["src", commit, path @ ..]) => source(request, bare, commit, &path.join("/")),
        ("GET", ["pullrequests"]) => {
            let values = state
                .prs
                .iter()
                .filter(|pr| pr.slug == slug)
                .map(|pr| pull_request(state, slug, pr, false))
                .collect();
            page(state, origin, request, values)
        }
        ("GET", ["pullrequests", id, rest @ ..]) => {
            let found = state
                .prs
                .iter()
                .find(|pr| pr.slug == slug && pr.id.to_string() == *id);
            match (found, rest) {
                (Some(pr), []) => Reply::json(200, pull_request(state, slug, pr, true)),
                (Some(pr), ["activity"]) => page(state, origin, request, activity(pr)),
                _ => not_found(),
            }
        }
        ("GET", ["commit", sha, "statuses", "build", key]) => {
            let list = state.statuses.get(&(slug.to_string(), sha.to_string()));
            match list.and_then(|list| list.iter().find(|status| status.key == *key)) {
                Some(status) => Reply::json(200, json!({"key": status.key, "state": status.state})),
                None => not_found(),
            }
        }
        ("POST", ["commit", sha, "statuses", "build"]) => {
            post_status(state, request, slug, bare, sha)
        }
        ("POST", ["pipelines"]) => start_pipeline(state, request, slug, bare),
        ("GET", ["pipelines"]) => {
            let commit = request.query("target.commit.hash");
            let values = state
                .pipelines
                .iter()
                .rev()
                .filter(|p| p.slug == slug && commit.is_none_or(|sha| p.commit == sha))
                .map(pipeline)
                .collect();
            page(state, origin, request, values)
        }
        ("GET", ["pipelines", uuid, "steps"]) => {
            let found = state
                .pipelines
                .iter()
                .find(|p| p.slug == slug && p.uuid == *uuid);
            match found {
                Some(p) => {
                    let values = steps(p);
                    page(state, origin, request, values)
                }
                None => not_found(),
            }
        }
        _ => error(501, "the stub doesn't know this address"),
    }
}

fn diffstat(state: &State, origin: &str, request: &Request, bare: &Path, spec: &str) -> Reply {
    // The first commit holds the changes, the second is what they are compared to: the opposite of
    // `git diff`.
    let found = spec.split_once("..").and_then(|(head, base)| {
        let (head, base) = (rev_parse(bare, head)?, rev_parse(bare, base)?);
        let range = if request.query("topic") == Some("true") {
            format!("{base}...{head}")
        } else {
            format!("{base}..{head}")
        };
        git(bare, &["diff", "--name-status", "-z", "-M", &range])
    });
    let Some(out) = found else {
        return not_found();
    };
    let out = String::from_utf8_lossy(&out);
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    let mut values = Vec::new();
    while let Some(status) = fields.next() {
        let file = |path: Option<&str>| {
            path.map_or(
                Value::Null,
                |path| json!({"type": "commit_file", "path": path}),
            )
        };
        let (word, old, new) = match status.as_bytes()[0] {
            b'A' => ("added", None, fields.next()),
            b'D' => ("removed", fields.next(), None),
            b'R' => ("renamed", fields.next(), fields.next()),
            _ => {
                let path = fields.next();
                ("modified", path, path)
            }
        };
        values
            .push(json!({"type": "diffstat", "status": word, "old": file(old), "new": file(new)}));
    }
    page(state, origin, request, values)
}

fn source(request: &Request, bare: &Path, commit: &str, path: &str) -> Reply {
    let found = rev_parse(bare, commit).and_then(|sha| {
        let object = format!("{sha}:{path}");
        let kind = line(bare, &["cat-file", "-t", &object])?;
        Some((object, kind))
    });
    let Some((object, kind)) = found else {
        return not_found();
    };
    if request.query("format") == Some("meta") {
        let kind = if kind == "blob" {
            "commit_file"
        } else {
            "commit_directory"
        };
        return Reply::json(200, json!({"type": kind, "path": path, "attributes": []}));
    }
    if kind != "blob" {
        return Reply::json(200, json!({"values": []}));
    }
    match git(bare, &["cat-file", "blob", &object]) {
        Some(body) => Reply {
            status: 200,
            headers: vec![("content-type", "application/octet-stream".into())],
            body,
        },
        None => not_found(),
    }
}

fn post_status(state: &mut State, request: &Request, slug: &str, bare: &Path, sha: &str) -> Reply {
    if rev_parse(bare, sha).is_none() {
        return not_found();
    }
    let body = request.json();
    let field = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    let status = StubStatus {
        key: field("key"),
        state: field("state"),
        name: field("name"),
        description: field("description"),
        url: field("url"),
    };
    if status.key.is_empty() || status.key.len() > 40 {
        return error(400, "key: Ensure this value has at most 40 characters");
    }
    if !["SUCCESSFUL", "FAILED", "INPROGRESS", "STOPPED"].contains(&status.state.as_str())
        || status.url.is_empty()
    {
        return error(400, "Bad request");
    }
    let list = state.statuses.entry((slug.into(), sha.into())).or_default();
    // The same key overwrites.
    list.retain(|s| s.key != status.key);
    list.push(status.clone());
    Reply::json(201, json!({"key": status.key, "state": status.state}))
}

fn start_pipeline(state: &mut State, request: &Request, slug: &str, bare: &Path) -> Reply {
    let body = request.json();
    let target = &body["target"];
    let text = |at: &str| {
        target
            .pointer(at)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let commit = rev_parse(bare, &text("/commit/hash"));
    let (Some(commit), "pipeline_ref_target", "branch") =
        (commit, text("/type").as_str(), text("/ref_type").as_str())
    else {
        return error(400, "Invalid target");
    };
    let variables = body["variables"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| {
            let word = |name: &str| v[name].as_str().unwrap_or_default().to_string();
            (word("key"), word("value"))
        })
        .collect();
    let number = state.pipelines.len() as u64 + 1;
    let started = StubPipeline {
        build_number: number,
        uuid: format!("{{pipeline-{number}}}"),
        slug: slug.into(),
        ref_name: text("/ref_name"),
        commit,
        selector_type: text("/selector/type"),
        selector_pattern: text("/selector/pattern"),
        variables,
        completed: false,
        steps: Vec::new(),
        started: state.now,
    };
    let reply = Reply::json(201, pipeline(&started));
    state.pipelines.push(started);
    reply
}

fn pipeline(p: &StubPipeline) -> Value {
    let state = if p.completed {
        json!({"name": "COMPLETED", "result": {"name": "SUCCESSFUL"}})
    } else {
        json!({"name": "IN_PROGRESS"})
    };
    json!({"type": "pipeline", "uuid": p.uuid, "build_number": p.build_number, "state": state,
           "target": {"ref_name": p.ref_name, "commit": {"hash": p.commit}},
           "created_on": date(p.started)})
}

fn steps(p: &StubPipeline) -> Vec<Value> {
    p.steps
        .iter()
        .enumerate()
        .map(|(n, (name, result))| {
            json!({"type": "pipeline_step", "uuid": format!("{{step-{n}}}"), "name": name,
                   "state": {"name": "COMPLETED", "result": {"name": result}},
                   "started_on": date(p.started), "completed_on": date(p.started + 30)})
        })
        .collect()
}
