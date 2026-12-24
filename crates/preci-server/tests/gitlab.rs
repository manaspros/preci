//! GitLab: the API client, incoming webhooks, and connecting a server.

mod forge_contract;

use std::io::Write;
use std::process::{Command, Stdio};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use forge_contract::{
    BRANCH, Dispatched, Fixture, ForgeWorld, LABEL, Posted, approved, check, forge_contract,
};
use hmac::{Hmac, KeyInit, Mac};
use preci_core::git::Repo;
use preci_core::repo_name::RepoName;
use preci_server::forge::gitlab::{self, ConnectBody};
use preci_server::forge::gitlab::{Gitlab, verify_signature};
use preci_server::forge::{Forge, ForgeError};
use preci_server::github::{CHECK_NAME, CheckState, GithubError};
use preci_server::jobs::Job;
use preci_server::testutil::{START, admin_cookie, advance, outcome, test_app};
use preci_server::{App, router, vals};
use preci_stubs::gitlab::StubGitlab;
use serde_json::{Value, json};
use tower::ServiceExt;

/// In a subgroup, with capitals, as people write it.
const PATH: &str = "Acme/Tools/App";

struct World {
    app: App,
    gl: StubGitlab,
    repo: Fixture,
}

/// What `preci-server admin gitlab` does with what it read.
fn put(app: &App, body: &Value) -> (StatusCode, Value) {
    match serde_json::from_value::<ConnectBody>(body.clone()) {
        Ok(body) => outcome(gitlab::connect(app, body)),
        Err(_) => (StatusCode::BAD_REQUEST, Value::Null),
    }
}

fn settings_of(gl: &StubGitlab) -> Value {
    json!({"url": gl.url(), "token": gl.token(), "signing_token": gl.signing_token()})
}

fn world() -> World {
    let repo = Fixture::new();
    let gl = StubGitlab::start();
    gl.set_time(START);
    gl.add_repo(PATH, &repo.bare);
    let app = test_app();
    let (status, body) = put(&app, &settings_of(&gl));
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    World { app, gl, repo }
}

fn send(app: &App, request: Request<Body>) -> (StatusCode, Value) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let response = router(app.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    })
}

impl World {
    fn name(&self) -> RepoName {
        RepoName::parse(&format!("{}/{PATH}", self.gl.url())).unwrap()
    }

    fn client(&self) -> Gitlab {
        Gitlab::for_repo(&self.app, &self.name()).unwrap()
    }

    /// The last state of `preci/verified` on a commit.
    fn state(&self, sha: &str) -> Option<String> {
        let mut all = self.gl.statuses(sha, CHECK_NAME);
        all.pop().map(|status| status.state)
    }

    fn calls(&self, method: &str, part: &str) -> usize {
        self.gl
            .requests()
            .iter()
            .filter(|call| call.method == method && call.path.contains(part))
            .count()
    }
}

impl ForgeWorld for World {
    fn fixture(&self) -> &Fixture {
        &self.repo
    }

    fn workflow(&self) -> &str {
        ".gitlab-ci.yml"
    }

    fn open_pr(&self, branch: &str, author: &str, from_fork: bool) -> u64 {
        self.gl.require_pipelines(PATH, true);
        self.gl.open_pr(PATH, branch, author, from_fork)
    }

    fn pushed(&self) {
        self.gl.sync(PATH);
    }

    fn review(&self, pr: u64, login: &str, approve: bool) {
        let state = if approve {
            "APPROVED"
        } else {
            "CHANGES_REQUESTED"
        };
        self.gl.review(PATH, pr, login, state);
    }

    fn label(&self, pr: u64, login: &str, label: &str) {
        self.gl.label(PATH, pr, login, label);
    }

    fn unlabel(&self, pr: u64, login: &str, label: &str) {
        self.gl.unlabel(PATH, pr, login, label);
    }

    fn add_writer(&self, login: &str) {
        self.gl.add_developer(PATH, login);
    }

    fn add_reader(&self, login: &str) {
        self.gl.add_reporter(PATH, login);
    }

    fn add_to_team(&self, org: &str, team: &str, login: &str) {
        self.gl.add_group_member(&format!("{org}/{team}"), login);
    }

    fn pass_time(&self, seconds: i64) {
        advance(&self.app, seconds);
        self.gl.set_time(self.app.clock.now());
    }

    fn posted(&self, sha: &str) -> Option<Posted> {
        self.state(sha).map(|state| match state.as_str() {
            "running" => Posted::Running,
            "success" => Posted::Passed,
            "failed" => Posted::Failed,
            other => panic!("`{other}` is never posted"),
        })
    }

    fn mergeable(&self, pr: u64) -> Option<bool> {
        Some(self.gl.mergeable(PATH, pr).is_ok())
    }

    fn dispatched(&self) -> Vec<Dispatched> {
        self.gl
            .dispatched(PATH)
            .into_iter()
            .map(|pipeline| Dispatched {
                id: pipeline.id,
                branch: pipeline.r#ref,
                legs: serde_json::from_str(&pipeline.variables["PRECI_LEGS"]).unwrap(),
            })
            .collect()
    }

    fn finish_run(&self, id: u64, jobs: &[(&str, bool)]) {
        let jobs: Vec<(&str, &str, u32)> = jobs
            .iter()
            .map(|(name, passed)| (*name, if *passed { "success" } else { "failed" }, 30))
            .collect();
        self.gl.finish_run(id, &jobs);
    }
}

#[test]
fn forge_contract_gitlab() {
    let w = world();
    forge_contract(&w.client(), &w);
    assert_eq!(w.gl.unknown_requests(), [""; 0]);
}

// ---- names ----

fn name(text: &str) -> Option<String> {
    RepoName::parse(text).map(|name| name.to_string())
}

#[test]
fn nested_group_names_parse() {
    let full = "gitlab.example.com/group/sub/app";
    for text in [
        full,
        "https://gitlab.example.com/Group/Sub/App.git",
        "https://oauth2:secret@gitlab.example.com:443/group/sub/app/",
        "git@gitlab.example.com:group/sub/app.git",
        "ssh://git@gitlab.example.com:2222/group/sub/app.git",
    ] {
        assert_eq!(name(text).as_deref(), Some(full), "{text}");
    }
    let deep = RepoName::parse("https://gitlab.com/a/b/c/d/e").unwrap();
    assert_eq!((deep.host(), deep.slug()), ("gitlab.com", "a/b/c/d/e"));
    // GitLab's SSH on port 443 is the same GitLab.
    assert_eq!(
        name("ssh://git@altssh.gitlab.com:443/group/sub/app.git").as_deref(),
        Some("gitlab.com/group/sub/app")
    );
    // A page of a project isn't a project, and a path without its host is no name at all.
    for text in [
        "https://gitlab.com/group/app/-/merge_requests/3",
        "https://gitlab.com/group//app",
        "https://gitlab.com/group/../app",
        "https://gitlab.com/group",
        "group/sub/app",
        "group/sub/deeper/app",
    ] {
        assert_eq!(name(text), None, "{text}");
    }
}

#[test]
fn github_names_still_have_two_parts() {
    assert_eq!(name("acme/app").as_deref(), Some("github.com/acme/app"));
    for host in ["github.com", "www.github.com", "bitbucket.org"] {
        assert!(name(&format!("https://{host}/acme/app")).is_some());
        for more in ["acme/app/pull", "acme/app/pull/3", "acme/sub/app.git"] {
            assert_eq!(name(&format!("https://{host}/{more}")), None);
            assert_eq!(name(&format!("{host}/{more}")), None);
        }
    }
    assert_eq!(
        name("ssh://git@altssh.bitbucket.org:443/acme/app.git").as_deref(),
        Some("bitbucket.org/acme/app")
    );
}

#[test]
fn a_repo_of_another_host_is_not_this_one() {
    let w = world();
    for other in [
        "github.com/acme/app",
        "gitlab.com/acme/tools/app",
        "bitbucket.org/acme/app",
    ] {
        let other = RepoName::parse(other).unwrap();
        let error = Gitlab::for_repo(&w.app, &other).err().expect("refused");
        assert!(error.to_string().contains(&other.to_string()), "{error}");
    }
    assert_eq!(w.calls("GET", "/projects/"), 0);
}

// ---- the commit's tree ----

/// `git` in the fixture's bare repo, with something on its input.
fn git_with_input(repo: &Fixture, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(&repo.bare)
        .args(["-c", "user.name=dev", "-c", "user.email=dev@acme.test"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A commit whose root folder has every kind of entry, on more than two pages of a list.
fn odd_commit(repo: &Fixture) -> String {
    let blob = git_with_input(repo, &["hash-object", "-w", "--stdin"], b"text");
    let inner = format!("100644 blob {blob}\tfile\0");
    let folder = git_with_input(repo, &["mktree", "-z"], inner.as_bytes());
    let submodule = "1234567890abcdef1234567890abcdef12345678";
    let mut entries = vec![
        // In git's order `foo` comes after `foo-bar` and `foo.c`, because it counts as `foo/`.
        ("040000 tree", folder.as_str(), "foo"),
        ("100644 blob", &blob, "foo-bar"),
        ("100644 blob", &blob, "foo.c"),
        ("100644 blob", &blob, "foo0"),
        ("100755 blob", &blob, "run.sh"),
        ("120000 blob", &blob, "link"),
        ("160000 commit", submodule, "vendored"),
        ("100644 blob", &blob, "with space"),
        ("100644 blob", &blob, "Größe.txt"),
        ("040000 tree", &folder, "日本語"),
        ("100644 blob", &blob, "🦀"),
        ("100644 blob", &blob, "tab\there \"quoted\""),
    ];
    let many: Vec<String> = (0..230).map(|n| format!("n{n}")).collect();
    entries.extend(
        many.iter()
            .map(|name| ("100644 blob", blob.as_str(), name.as_str())),
    );
    let list: String = entries
        .iter()
        .map(|(kind, id, name)| format!("{kind} {id}\t{name}\0"))
        .collect();
    let tree = git_with_input(repo, &["mktree", "-z", "--missing"], list.as_bytes());
    git_with_input(repo, &["commit-tree", &tree, "-m", "odd"], b"")
}

#[test]
fn tree_hash_is_the_one_git_has() {
    let w = world();
    let sha = odd_commit(&w.repo);
    let repo = Repo::discover(&w.repo.work).unwrap().unwrap();
    w.repo.git(&["fetch", "-q", "../app.git", &w.repo.main]);
    let bare = git_with_input(&w.repo, &["rev-parse", &format!("{sha}^{{tree}}")], b"");
    assert_eq!(w.client().commit_tree(&sha).unwrap(), Some(bare));
    assert_eq!(
        w.client().commit_tree(&w.repo.head).unwrap(),
        repo.tree_of(&w.repo.head).unwrap()
    );
    let calls = w.gl.requests();
    let pages: Vec<_> = calls
        .iter()
        .filter(|call| call.path.ends_with("/repository/tree"))
        .collect();
    assert!(pages.len() >= 4, "three pages and one");
    for page in pages {
        let at = page.query.iter().find(|(name, _)| name == "ref").unwrap();
        assert!(at.1 == sha || at.1 == w.repo.head, "only commit ids");
    }
}

#[test]
fn tree_hash_that_is_not_certain_is_an_error() {
    let w = world();
    let sha = odd_commit(&w.repo);
    let gone = "1".repeat(40);
    assert_eq!(w.client().commit_tree(&gone), Err(ForgeError::NotFound));
    // A branch could move between two pages.
    for not_an_id in ["main", "HEAD", &sha[..12], ""] {
        assert!(w.client().commit_tree(not_an_id).is_err(), "{not_an_id}");
    }
    let empty = git_with_input(&w.repo, &["mktree"], b"");
    let empty = git_with_input(&w.repo, &["commit-tree", &empty, "-m", "empty"], b"");
    assert!(w.client().commit_tree(&empty).is_err(), "an empty answer");

    w.gl.hide_page_links();
    let error = w.client().commit_tree(&sha).unwrap_err();
    assert!(error.to_string().contains("page"), "{error}");
}

// ---- preci/verified ----

#[test]
fn status_is_never_skipped_or_canceled() {
    let w = world();
    w.gl.open_pr(PATH, BRANCH, "alice", false);
    for (state, shown) in [
        (CheckState::InProgress, "running"),
        (CheckState::Success, "success"),
        (CheckState::Failure, "failed"),
        (CheckState::ActionRequired, "failed"),
    ] {
        w.client()
            .put_check(None, &check(&w.repo.head, state))
            .unwrap();
        assert_eq!(w.state(&w.repo.head).as_deref(), Some(shown), "{state:?}");
    }
    let sent = w.gl.requests();
    for call in sent.iter().filter(|call| call.method == "POST") {
        assert_eq!(call.body["name"], CHECK_NAME);
        let state = call.body["state"].as_str().unwrap();
        assert!(["running", "success", "failed"].contains(&state), "{state}");
    }
}

#[test]
fn long_texts_are_cut_to_what_gitlab_takes() {
    let w = world();
    let mut run = check(&w.repo.head, CheckState::Failure);
    run.title = "ü".repeat(400);
    run.details_url = format!("https://preci.test/{}", "x".repeat(400));
    w.client().put_check(None, &run).unwrap();
    let posted = w.gl.statuses(&w.repo.head, CHECK_NAME).remove(0);
    assert_eq!(posted.description.chars().count(), 255);
    assert_eq!(posted.target_url, "", "half an address leads nowhere");
}

#[test]
fn status_conflict_409_is_retried() {
    let w = world();
    let run = check(&w.repo.head, CheckState::Success);
    w.gl.fail_next("/statuses/", 409);
    w.client().put_check(None, &run).unwrap();
    assert_eq!(w.state(&w.repo.head).as_deref(), Some("success"));
    assert_eq!(w.calls("POST", "/statuses/"), 2);

    // Not for ever: the job is tried again later.
    for _ in 0..20 {
        w.gl.fail_next("/statuses/", 409);
    }
    let error = w
        .client()
        .put_check(None, &check(&w.repo.head, CheckState::Failure));
    assert!(matches!(
        error,
        Err(GithubError::Refused { status: 409, .. })
    ));
    assert!(w.calls("POST", "/statuses/") < 12);
}

#[test]
fn unchanged_status_is_not_posted_again() {
    // Each post sends a pipeline webhook, which leads to the next evaluation.
    let w = world();
    w.gl.open_pr(PATH, BRANCH, "alice", false);
    let run = check(&w.repo.head, CheckState::Failure);
    let first = w.client().put_check(None, &run).unwrap();
    assert_eq!(w.client().put_check(Some(first), &run).unwrap(), first);
    assert_eq!(w.calls("POST", "/statuses/"), 1);
    // Someone else's green status under our name doesn't stay.
    let pipeline = w.gl.pipelines(PATH)[0].id;
    w.gl.post_status(pipeline, CHECK_NAME, "success", "mallory");
    w.client().put_check(Some(first), &run).unwrap();
    assert_eq!(w.state(&w.repo.head).as_deref(), Some("failed"));
}

#[test]
fn an_equal_status_of_someone_else_is_replaced() {
    let w = world();
    w.gl.open_pr(PATH, BRANCH, "alice", false);
    let pipeline = w.gl.start_run(PATH, BRANCH, "push");
    w.gl.post_status(pipeline, CHECK_NAME, "success", "mallory");
    w.client()
        .put_check(None, &check(&w.repo.head, CheckState::Success))
        .unwrap();
    let all = w.gl.statuses(&w.repo.head, CHECK_NAME);
    assert_eq!(all.last().unwrap().author, "preci-bot");
}

#[test]
fn status_goes_to_the_pipeline_that_blocks_the_merge() {
    let w = world();
    w.gl.require_pipelines(PATH, true);
    let mr = w.gl.open_pr(PATH, BRANCH, "alice", false);
    let failure = check(&w.repo.head, CheckState::Failure);
    let green = |id: u64| w.gl.finish_run(id, &[("test", "success", 9)]);

    let first = w.gl.start_run(PATH, BRANCH, "push");
    green(first);
    assert!(w.gl.mergeable(PATH, mr).is_ok());
    w.client().put_check(None, &failure).unwrap();
    assert!(w.gl.mergeable(PATH, mr).is_err());

    // A newer pipeline of the same commit is what counts from then on.
    green(w.gl.start_run(PATH, BRANCH, "web"));
    assert!(w.gl.mergeable(PATH, mr).is_ok());
    w.client().put_check(None, &failure).unwrap();
    assert!(w.gl.mergeable(PATH, mr).is_err());

    // Merge request pipelines go before branch pipelines, even older ones.
    green(w.gl.start_mr_run(PATH, mr, false));
    green(w.gl.start_run(PATH, BRANCH, "push"));
    assert!(w.gl.mergeable(PATH, mr).is_ok());
    w.client().put_check(None, &failure).unwrap();
    assert!(w.gl.mergeable(PATH, mr).is_err());

    // One on a temporary merge with the target has another commit id.
    green(w.gl.start_mr_run(PATH, mr, true));
    assert!(w.gl.mergeable(PATH, mr).is_ok());
    w.client().put_check(None, &failure).unwrap();
    assert!(w.gl.mergeable(PATH, mr).is_err());
}

#[test]
fn a_pipeline_of_an_older_head_gets_no_status() {
    let w = world();
    w.gl.require_pipelines(PATH, true);
    let mr = w.gl.open_pr(PATH, BRANCH, "alice", false);
    let old = w.gl.start_mr_run(PATH, mr, true);
    let new = w.repo.commit("b.txt", "three");
    w.gl.sync(PATH);
    w.client()
        .put_check(None, &check(&new, CheckState::Success))
        .unwrap();
    let posted = w.gl.statuses(&new, CHECK_NAME);
    assert_eq!(posted.len(), 1);
    assert_ne!(posted[0].pipeline, old);
}

#[test]
fn status_of_a_fork_says_what_to_do() {
    let w = world();
    w.gl.open_pr(PATH, BRANCH, "mallory", true);
    let error = w
        .client()
        .put_check(None, &check(&w.repo.head, CheckState::Success))
        .unwrap_err();
    assert!(error.to_string().contains("fork"), "{error}");
    assert_eq!(w.calls("POST", "/statuses/"), 0);
}

// ---- merge requests ----

#[test]
fn label_before_the_head_was_pushed_is_ignored() {
    let w = world();
    let mr = w.gl.open_pr(PATH, BRANCH, "alice", false);
    let by = |head: &str| w.client().label_appliers(mr, LABEL, head).unwrap();
    // In the same second as the push: it can't be told which came first.
    w.label(mr, "early", LABEL);
    assert_eq!(by(&w.repo.head), [""; 0]);
    w.pass_time(10);
    w.label(mr, "olga", LABEL);
    assert_eq!(by(&w.repo.head), ["olga"]);

    w.pass_time(10);
    let new = w.repo.commit("b.txt", "three");
    w.gl.sync(PATH);
    assert_eq!(by(&new), [""; 0]);
    assert_eq!(by(&w.repo.head), [""; 0], "no longer the head");
    // A label that was taken off counts for nobody. Only who put it back does.
    w.pass_time(10);
    w.unlabel(mr, "olga", LABEL);
    w.label(mr, "peter", "PRECI-OVERRIDE");
    assert_eq!(by(&new), ["peter"]);
    w.pass_time(10);
    w.unlabel(mr, "olga", LABEL);
    assert_eq!(by(&new), [""; 0]);

    // The old commit is the head again: what was said about it earlier is over.
    w.pass_time(10);
    w.repo.git(&[
        "push",
        "-qf",
        "origin",
        &format!("{}:{BRANCH}", w.repo.head),
    ]);
    w.gl.sync(PATH);
    assert_eq!(by(&w.repo.head), [""; 0]);
}

#[test]
fn approval_before_the_last_push_is_ignored() {
    let w = world();
    let mr = w.gl.open_pr(PATH, BRANCH, "alice", false);
    w.pass_time(10);
    w.gl.review(PATH, mr, "olga", "APPROVED");
    assert!(approved(&w.client(), mr, "olga", &w.repo.head));
    w.pass_time(10);
    let new = w.repo.commit("b.txt", "three");
    w.gl.sync(PATH);
    // GitLab still lists the approval, unless the project resets them.
    let reviews = w.client().reviews(mr).unwrap();
    assert_eq!(reviews.len(), 1);
    assert_ne!(reviews[0].commit_id, new);
    w.pass_time(10);
    w.gl.review(PATH, mr, "olga", "APPROVED");
    assert!(approved(&w.client(), mr, "olga", &new));
    // And still lists it when the same person then asks for changes.
    w.gl.review(PATH, mr, "olga", "CHANGES_REQUESTED");
    assert!(!approved(&w.client(), mr, "olga", &new));
}

#[test]
fn fork_merge_request_is_marked() {
    let w = world();
    let own = w.gl.open_pr(PATH, BRANCH, "alice", false);
    let forked = w.gl.open_pr(PATH, BRANCH, "mallory", true);
    let closed = w.gl.open_pr(PATH, BRANCH, "bob", false);
    w.gl.close_pr(PATH, closed);
    let mut found: Vec<(u64, bool)> = w
        .client()
        .open_prs_for(&w.repo.head)
        .unwrap()
        .iter()
        .map(|pr| (pr.number, pr.from_fork))
        .collect();
    found.sort();
    assert_eq!(found, [(own, false), (forked, true)]);
}

#[test]
fn every_page_of_open_merge_requests_is_read() {
    let w = world();
    for _ in 0..101 {
        w.gl.open_pr(PATH, BRANCH, "alice", false);
    }
    let forked = w.gl.open_pr(PATH, BRANCH, "mallory", true);
    w.gl.close_pr(PATH, 1);
    let found = w.client().open_prs().unwrap();
    let mut numbers: Vec<u64> = found.iter().map(|pr| pr.number).collect();
    numbers.sort();
    assert_eq!(numbers, (2..=forked).collect::<Vec<_>>());
    assert!(found.iter().all(|pr| pr.from_fork == (pr.number == forked)));
    // Half a list would look as if the other merge requests were closed.
    w.gl.hide_page_links();
    assert!(w.client().open_prs().is_err());
}

#[test]
fn roles_and_groups_that_are_not_understood_grant_nothing() {
    let w = world();
    w.gl.add_developer(PATH, "wendy");
    w.gl.add_group_member("acme", "wendy");
    w.gl.add_group_member("acme/platform/core", "wendy");
    let f = w.client();
    assert!(f.in_team("acme", "platform/core", "wendy").unwrap());
    assert!(f.in_team("acme", "", "wendy").unwrap(), "`@acme` alone");
    // Members of a parent group aren't owners, and roles aren't groups.
    assert!(!f.in_team("acme", "platform", "wendy").unwrap());
    for (org, team) in [
        ("", ""),
        ("@developer", ""),
        ("@maintainers", ""),
        ("..", "acme"),
    ] {
        assert!(!f.in_team(org, team, "wendy").unwrap(), "{org}/{team}");
    }
    assert!(!f.can_write("").unwrap());
    w.gl.block_user("wendy");
    assert!(!f.can_write("wendy").unwrap());
    assert!(!f.in_team("acme", "", "wendy").unwrap());
    // Guest 10, Planner 15, Reporter 20 and Security Manager 25 can't push.
    for (level, may) in [
        (10, false),
        (15, false),
        (20, false),
        (25, false),
        (30, true),
        (50, true),
    ] {
        w.gl.set_access(PATH, "vera", level);
        assert_eq!(f.can_write("vera").unwrap(), may, "{level}");
    }
}

#[test]
fn a_change_that_gitlab_lists_only_in_part_is_unknown() {
    let w = world();
    w.gl.set_compare_timeout(true);
    let files = w.client().changed_files(&w.repo.main, &w.repo.head);
    assert_eq!(files.unwrap(), None);
    w.gl.set_compare_timeout(false);
    let many = |count: usize| {
        for n in 0..count {
            std::fs::write(w.repo.work.join(format!("m{n}")), "x").unwrap();
        }
        let sha = w.repo.commit("last", "x");
        w.client().changed_files(&w.repo.main, &sha).unwrap()
    };
    // Three from the fixture and `last` are there too, one of them under two names.
    assert_eq!(many(297).map(|files| files.len()), Some(301));
    assert_eq!(many(299), None);
}

// ---- pipelines ----

#[test]
fn manual_or_skipped_job_is_not_a_pass() {
    let w = world();
    let jobs = [
        ("test", "success", 5),
        ("deploy", "manual", 0),
        ("docs", "skipped", 0),
        ("lint", "canceled", 1),
        ("late", "created", 0),
    ];
    let id = w.gl.start_run(PATH, BRANCH, "push");
    w.gl.finish_run(id, &jobs);
    // It waits for a person, so it would never end by itself.
    assert_eq!(w.client().run(id).unwrap().status, "completed");
    let passed: Vec<String> = w
        .client()
        .run_jobs(id)
        .unwrap()
        .into_iter()
        .filter(|job| job.conclusion.as_deref() == Some("success"))
        .map(|job| job.name)
        .collect();
    assert_eq!(passed, ["test"]);
    let of = |name: &str| {
        let jobs = w.client().run_jobs(id).unwrap();
        jobs.into_iter()
            .find(|job| job.name == name)
            .unwrap()
            .conclusion
    };
    assert_eq!(of("deploy").as_deref(), Some("action_required"));
    assert_eq!(of("late"), None);
}

#[test]
fn our_own_status_is_not_a_run() {
    let w = world();
    w.gl.open_pr(PATH, BRANCH, "alice", false);
    w.client()
        .put_check(None, &check(&w.repo.head, CheckState::Success))
        .unwrap();
    assert_eq!(w.gl.pipelines(PATH)[0].source, "external");
    assert_eq!(w.client().runs_at(&w.repo.head).unwrap(), []);
}

#[test]
fn only_the_projects_own_pipeline_can_be_started() {
    let w = world();
    let error = w.client().dispatch("ci.yml", BRANCH, &json!([]));
    assert!(error.unwrap_err().to_string().contains(".gitlab-ci.yml"));
    assert_eq!(w.calls("POST", "/pipeline"), 0);
}

// ---- failures ----

#[test]
fn token_never_in_errors() {
    let w = world();
    let secrets = [w.gl.token().to_string(), w.gl.signing_token().to_string()];
    let clean = |text: &str| {
        for secret in &secrets {
            assert!(!text.contains(secret.as_str()), "{text}");
        }
    };
    // The stub's messages repeat the token that was sent.
    for status in [302, 400, 401, 403, 404, 409, 422, 429, 500, 503] {
        w.gl.fail_next("/branches/", status);
        let error = w.client().default_branch().unwrap_err();
        clean(&format!("{error} {error:?}"));
    }
    let (status, body) = put(
        &w.app,
        &json!({"url": 5, "token": w.gl.token(), "signing_token": w.gl.signing_token()}),
    );
    assert_eq!(status, StatusCode::BAD_REQUEST);
    clean(&body.to_string());
    w.gl.fail_next("/version", 403);
    let (status, body) = put(&w.app, &settings_of(&w.gl));
    assert_eq!(status, StatusCode::BAD_REQUEST);
    clean(&body.to_string());
    // Nor in what is kept about webhooks.
    let rows = w.app.store.query("SELECT payload FROM deliveries", &[]);
    assert!(rows.unwrap().is_empty());
}

#[test]
fn failures_are_sorted_for_the_job_queue() {
    let w = world();
    let f = w.client();
    let after = |status: u16, headers: &[(&'static str, &str)]| {
        w.gl.fail_next_with("/branches/", status, headers);
        f.default_branch().unwrap_err()
    };
    let limited = |until| GithubError::RateLimited { until };
    assert_eq!(after(429, &[("retry-after", "30")]), limited(START + 30));
    let reset = (START + 90).to_string();
    assert_eq!(
        after(429, &[("ratelimit-reset", &reset)]),
        limited(START + 90)
    );
    assert_eq!(after(429, &[]), limited(START + 60));
    assert_eq!(after(502, &[]), GithubError::Unavailable);
    assert_eq!(after(404, &[]), GithubError::NotFound);
    assert!(matches!(
        after(403, &[]),
        GithubError::Refused { status: 403, .. }
    ));
}

#[test]
fn next_page_on_another_host_is_refused() {
    let w = world();
    let elsewhere = StubGitlab::start();
    let sha = odd_commit(&w.repo);
    w.gl.link_pages_to(&elsewhere.url());
    let error = w.client().commit_tree(&sha).unwrap_err();
    assert!(error.to_string().contains("another"), "{error}");
    assert!(elsewhere.requests().is_empty(), "the token stays here");
}

#[test]
fn redirect_is_not_followed() {
    let w = world();
    let elsewhere = StubGitlab::start();
    w.gl.fail_next_with("/projects/", 302, &[("location", &elsewhere.url())]);
    assert!(w.client().default_branch().is_err());
    assert!(elsewhere.requests().is_empty(), "the token stays here");
}

// ---- webhooks ----

fn sign(token: &str, id: &str, timestamp: &str, body: &str) -> String {
    let key = STANDARD.decode(token.trim_start_matches("whsec_")).unwrap();
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&key).unwrap();
    mac.update(format!("{id}.{timestamp}.{body}").as_bytes());
    format!("v1,{}", STANDARD.encode(mac.finalize().into_bytes()))
}

fn webhook(id: &str, timestamp: i64, signature: Option<&str>, body: &str) -> Request<Body> {
    let mut request = Request::post("/webhooks/gitlab")
        .header("x-gitlab-event", "Push Hook")
        .header("webhook-id", id)
        .header("webhook-timestamp", timestamp.to_string());
    if let Some(signature) = signature {
        request = request.header("webhook-signature", signature);
    }
    request.body(Body::from(body.to_string())).unwrap()
}

fn push(sha: &str) -> String {
    json!({
        "object_kind": "push", "ref": "refs/heads/feat/x", "after": sha,
        "project": {"path_with_namespace": PATH, "web_url": format!("https://github.com/{PATH}")},
    })
    .to_string()
}

fn queued(app: &App) -> Vec<Job> {
    app.store
        .query("SELECT job FROM jobs ORDER BY id", &[])
        .unwrap()
        .iter()
        .map(|row| serde_json::from_str(row.text("job").unwrap()).unwrap())
        .collect()
}

fn refused(w: &World, request: Request<Body>) {
    let (status, body) = send(&w.app, request);
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body["next"].as_str().is_some_and(|next| !next.is_empty()));
    assert_eq!(queued(&w.app), []);
}

#[test]
fn signature_matches_documented_scheme() {
    // Computed with the Python example of
    // https://docs.gitlab.com/user/project/integrations/webhooks/#verify-the-signature
    let token = "whsec_MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";
    let id = "f5e5f430-f57b-4e6e-9fac-d9128cd7232f";
    let good = "v1,VaPg1gaFuyo9k5QpbVzYWTl8Ul41pb9iSDhkz/OM9Bc=";
    let ok = |header: &str| verify_signature(token, id, "1744578123", br#"{"a":1}"#, header);
    assert!(ok(good));
    // The list may have others, such as one by the key before the last change.
    assert!(ok(&format!("v1,AAAA {good}")));
    assert!(ok(&format!("{good} v2,AAAA")));
    for bad in ["", "v1,", "v1,AAAA", &good[3..], &good[..20], "v1,!!!"] {
        assert!(!ok(bad), "{bad}");
    }
    assert!(!ok(&good.replace("v1,", "v2,")));
    // Each part is covered.
    let other = |id: &str, time: &str, body: &[u8]| verify_signature(token, id, time, body, good);
    assert!(!other("other", "1744578123", br#"{"a":1}"#));
    assert!(!other(id, "1744578124", br#"{"a":1}"#));
    assert!(!other(id, "1744578123", br#"{"a": 1}"#));
    // The key is what the text after `whsec_` decodes to, and an empty one is no key.
    let as_text = verify_signature("whsec_", id, "1744578123", br#"{"a":1}"#, good);
    assert!(!as_text);
    let empty = sign("", id, "1744578123", "{}");
    assert!(!verify_signature("whsec_", id, "1744578123", b"{}", &empty));
}

#[test]
fn old_timestamp_rejected() {
    let w = world();
    let body = push(&w.repo.head);
    let at = |time: i64| {
        let signature = sign(w.gl.signing_token(), "m1", &time.to_string(), &body);
        webhook("m1", time, Some(&signature), &body)
    };
    refused(&w, at(START - 301));
    refused(&w, at(START + 301));
    refused(&w, at(i64::MIN));
    let (status, _) = send(&w.app, at(START - 299));
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[test]
fn plain_token_header_is_not_enough() {
    let w = world();
    let body = push(&w.repo.head);
    for value in [w.gl.signing_token(), w.gl.token()] {
        let mut request = webhook("m1", START, None, &body);
        let headers = request.headers_mut();
        headers.insert("x-gitlab-token", value.parse().unwrap());
        refused(&w, request);
    }
    let wrong = sign("whsec_b3RoZXI=", "m1", &START.to_string(), &body);
    refused(&w, webhook("m1", START, Some(&wrong), &body));

    // Without a connected GitLab nothing is accepted.
    let app = test_app();
    let empty = sign("", "m1", &START.to_string(), &body);
    let (status, _) = send(&app, webhook("m1", START, Some(&empty), &body));
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

fn signed(w: &World, id: &str, body: &str) -> StatusCode {
    let signature = sign(w.gl.signing_token(), id, &START.to_string(), body);
    send(&w.app, webhook(id, START, Some(&signature), body)).0
}

#[test]
fn duplicate_webhook_id_runs_once() {
    let w = world();
    let body = push(&w.repo.head);
    assert_eq!(signed(&w, "m1", &body), StatusCode::ACCEPTED);
    assert_eq!(queued(&w.app).len(), 1);
    // As if the job had run.
    w.app.store.exec("DELETE FROM jobs", &[]).unwrap();
    assert_eq!(signed(&w, "m1", &body), StatusCode::ACCEPTED);
    assert_eq!(queued(&w.app), []);
    assert_eq!(signed(&w, "m2", &body), StatusCode::ACCEPTED);
    assert_eq!(queued(&w.app).len(), 1);
    // GitHub's delivery ids are another list.
    let rows = w
        .app
        .store
        .query("SELECT id FROM deliveries WHERE id = $1", &vals!["m1"]);
    assert!(rows.unwrap().is_empty());
}

#[test]
fn webhook_repo_is_on_the_connected_server() {
    // The payload's address says github.com, and it must not count.
    let w = world();
    assert_eq!(signed(&w, "m1", &push(&w.repo.head)), StatusCode::ACCEPTED);
    let job = Job::Evaluate {
        repo: "127.0.0.1/acme/tools/app".into(),
        sha: w.repo.head.clone(),
    };
    assert_eq!(queued(&w.app), [job]);
}

#[test]
fn events_name_the_commit_to_look_at() {
    let w = world();
    let sha = w.repo.head.as_str();
    let project = json!({"path_with_namespace": PATH});
    let zero = "0".repeat(40);
    let events = [
        (
            json!({"object_kind": "merge_request", "object_attributes":
            {"action": "update", "last_commit": {"id": sha}}}),
            true,
        ),
        (
            json!({"object_kind": "pipeline", "object_attributes":
            {"sha": sha, "status": "running"}}),
            true,
        ),
        (
            json!({"object_kind": "push", "ref": "refs/heads/main", "after": sha}),
            true,
        ),
        (
            json!({"object_kind": "push", "ref": "refs/heads/main", "after": zero}),
            false,
        ),
        (
            json!({"object_kind": "tag_push", "ref": "refs/tags/v1", "after": sha}),
            false,
        ),
        (json!({"object_kind": "note"}), false),
        (json!({}), false),
    ];
    for (n, (mut event, counts)) in events.into_iter().enumerate() {
        event["project"] = project.clone();
        w.app.store.exec("DELETE FROM jobs", &[]).unwrap();
        let status = signed(&w, &format!("m{n}"), &event.to_string());
        assert_eq!(status, StatusCode::ACCEPTED, "{event}");
        assert_eq!(queued(&w.app).len(), usize::from(counts), "{event}");
    }
    w.app.store.exec("DELETE FROM jobs", &[]).unwrap();
    for (n, body) in ["not json", &push("main"), &push(sha).replace(PATH, "app")]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            signed(&w, &format!("bad{n}"), body),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(queued(&w.app), []);
}

#[test]
fn pipeline_of_a_merge_request_leads_to_its_head() {
    // It ran on a temporary merge, a commit that no merge request has as its head.
    let w = world();
    let mr = w.gl.open_pr(PATH, BRANCH, "alice", false);
    let event = json!({
        "object_kind": "pipeline",
        "object_attributes": {"sha": "2".repeat(40), "source": "merge_request_event"},
        "merge_request": {"iid": mr},
        "project": {"path_with_namespace": PATH},
    })
    .to_string();
    // A webhook that couldn't be handled isn't remembered as done.
    w.gl.fail_next("/merge_requests/", 500);
    assert_eq!(signed(&w, "m1", &event), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(queued(&w.app), []);
    assert_eq!(signed(&w, "m1", &event), StatusCode::ACCEPTED);
    let jobs = queued(&w.app);
    assert!(
        matches!(&jobs[..], [Job::Evaluate { sha, .. }] if *sha == w.repo.head),
        "{jobs:?}"
    );
}

#[test]
fn webhooks_of_the_stub_are_accepted() {
    let w = world();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let address = listener.local_addr().unwrap();
    let router = router(w.app.clone());
    runtime.spawn(async move { axum::serve(listener, router).await });
    let url = format!("http://{address}/webhooks/gitlab");
    w.gl.webhook_target(&url, w.gl.signing_token());

    let mr = w.gl.open_pr(PATH, BRANCH, "alice", false);
    w.gl.label(PATH, mr, "olga", LABEL);
    w.gl.review(PATH, mr, "olga", "APPROVED");
    let new = w.repo.commit("b.txt", "three");
    w.gl.sync(PATH);
    let run = w.gl.start_run(PATH, BRANCH, "push");
    w.gl.finish_run(run, &[("test", "success", 5)]);
    let sent = w.gl.deliveries();
    w.gl.redeliver(&sent[0].id);
    assert_eq!(sent.len(), 7);
    assert!(sent.iter().all(|hook| hook.status == 202), "{sent:?}");
    let shas: Vec<String> = queued(&w.app)
        .into_iter()
        .map(|job| match job {
            Job::Evaluate { sha, .. } => sha,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(shas, [w.repo.head.clone(), new]);
}

// ---- connecting ----

#[test]
fn nothing_over_the_network_connects_a_gitlab() {
    let gl = StubGitlab::start();
    let app = test_app();
    let request = Request::put("/api/v1/forges/gitlab")
        .header(header::ORIGIN, app.urls.origin())
        .header(header::COOKIE, admin_cookie(&app))
        .body(Body::from(settings_of(&gl).to_string()))
        .unwrap();
    assert_eq!(send(&app, request).0, StatusCode::NOT_FOUND);
    assert!(gl.requests().is_empty());
    let name = RepoName::parse("127.0.0.1/acme/app").unwrap();
    let error = Gitlab::for_repo(&app, &name).err().unwrap();
    assert!(error.to_string().contains("no GitLab"), "{error}");
}

#[test]
fn settings_that_cannot_work_are_refused() {
    let gl = StubGitlab::start();
    let app = test_app();
    let refused = |field: &str, value: &str| {
        let mut body = settings_of(&gl);
        body[field] = value.into();
        let (status, answer) = put(&app, &body);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field} {value}");
        assert!(answer["next"].as_str().is_some_and(|next| !next.is_empty()));
    };
    // The names of repos there would be taken for repos on that other forge.
    for url in [
        "https://github.com",
        "https://www.github.com",
        "https://bitbucket.org",
        "",
        "gitlab.example.com",
        "ftp://gitlab.example.com",
        "https://user:pw@gitlab.example.com",
        // Clone addresses over SSH don't have this folder, so names wouldn't match.
        "https://example.com/gitlab",
        "https://gitlab.example.com/?x=1",
        "https://gitlab",
    ] {
        refused("url", url);
    }
    let mut body = settings_of(&gl);
    body["url"] = "https://gitlab.example.com:8443".into();
    let (status, answer) = put(&app, &body);
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let said = answer["message"].as_str().unwrap();
    assert!(said.contains("port 8443"), "{said}");
    for token in ["", "glpat-\nx: y", "with space"] {
        refused("token", token);
    }
    refused("token", "glpat-wrong");
    for token in ["", "secret", "whsec_", "whsec_!!", "whsec_c2hvcnQ="] {
        refused("signing_token", token);
    }
    // Signing tokens came with GitLab 19.0.
    gl.set_version("18.11.2-ee");
    refused("url", &gl.url());
    gl.set_version("19.0.0");
    assert_eq!(put(&app, &settings_of(&gl)).0, StatusCode::NO_CONTENT);
}

#[test]
fn same_slug_on_two_forges_is_two_names() {
    let on_gitlab = RepoName::parse("https://gitlab.test/acme/app").unwrap();
    let on_github = RepoName::parse("acme/app").unwrap();
    assert_eq!(on_gitlab.slug(), on_github.slug());
    assert_ne!(on_gitlab, on_github);
    assert_ne!(on_gitlab.to_string(), on_github.to_string());
}
