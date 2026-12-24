//! The Bitbucket client and its webhooks, against [`StubBitbucket`].

mod forge_contract;

use std::path::{Path, PathBuf};
use std::process::Command;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use forge_contract::{Dispatched, Fixture, ForgeWorld, Posted, forge_contract};
use hmac::{Hmac, KeyInit, Mac};
use preci_core::repo_name::RepoName;
use preci_server::forge::bitbucket::{self, Connect};
use preci_server::forge::bitbucket::{Bitbucket, CHECK_KEY, MAX_KEY, verify_signature};
use preci_server::forge::{Forge, ForgeError};
use preci_server::github::{CheckRun, CheckState};
use preci_server::jobs::Job;
use preci_server::testutil::{START, admin_cookie, outcome, test_app};
use preci_server::{App, router, settings};
use preci_stubs::bitbucket::StubBitbucket;
use serde_json::{Value, json};
use tower::ServiceExt;

const SLUG: &str = "acme/app";
const BRANCH: &str = "feat/x";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=dev",
            "-c",
            "user.email=dev@acme.test",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `main` and a branch `feat/x` one commit ahead, which renames a file and adds one. A server with
/// Bitbucket connected to the stub.
struct World {
    app: App,
    bb: StubBitbucket,
    work: PathBuf,
    main: String,
    head: String,
    _dir: tempfile::TempDir,
}

/// A server whose Bitbucket workspace `acme` holds `bare` as `acme/app`.
fn connected(bare: &Path) -> (App, StubBitbucket) {
    let bb = StubBitbucket::start();
    bb.add_repo(SLUG, bare);
    let app = test_app();
    let store = app.store.as_ref();
    settings::set(store, "bitbucket_api_url", &bb.api_url()).unwrap();
    settings::set(store, "bitbucket_workspace", "acme").unwrap();
    settings::set(store, "bitbucket_token", bb.token()).unwrap();
    settings::set(store, "bitbucket_webhook_secret", bb.webhook_secret()).unwrap();
    (app, bb)
}

fn client(app: &App) -> Bitbucket {
    let repo = RepoName::parse("bitbucket.org/acme/app").unwrap();
    Bitbucket::for_repo(app, &repo).unwrap()
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join("docs")).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join(".preci.yml"), "version: 1\n").unwrap();
        std::fs::write(work.join("docs/old name.md"), "one\ntwo\nthree\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", "one"]);
        let main = git(&work, &["rev-parse", "HEAD"]);
        git(dir.path(), &["clone", "-q", "--bare", "work", "app.git"]);
        git(&work, &["remote", "add", "origin", "../app.git"]);
        git(&work, &["checkout", "-qb", BRANCH]);
        git(&work, &["mv", "docs/old name.md", "docs/new name.md"]);
        std::fs::write(work.join("a.txt"), "two").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", "two"]);
        git(&work, &["push", "-q", "origin", "HEAD"]);
        let head = git(&work, &["rev-parse", "HEAD"]);

        let (app, bb) = connected(&dir.path().join("app.git"));
        Self {
            app,
            bb,
            work,
            main,
            head,
            _dir: dir,
        }
    }

    fn client(&self) -> Bitbucket {
        client(&self.app)
    }

    fn commit(&self, file: &str, text: &str) -> String {
        std::fs::write(self.work.join(file), text).unwrap();
        git(&self.work, &["add", "."]);
        git(&self.work, &["commit", "-qm", "change"]);
        git(&self.work, &["push", "-q", "origin", "HEAD"]);
        git(&self.work, &["rev-parse", "HEAD"])
    }

    fn open_pr(&self) -> u64 {
        self.bb.open_pr(SLUG, BRANCH, "alice", false)
    }

    /// Moves the clocks of the stub and the server.
    fn pass_time(&self, seconds: i64) {
        self.bb.advance(seconds);
        preci_server::testutil::advance(&self.app, seconds);
    }

    fn jobs(&self) -> Vec<String> {
        let rows = self.app.store.query("SELECT job FROM jobs", &[]).unwrap();
        rows.iter()
            .map(|row| row.text("job").unwrap().to_string())
            .collect()
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, String) {
        let response = router(self.app.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn webhook(&self, event: &str, payload: &Value, signature: Option<&str>) -> StatusCode {
        let body = payload.to_string();
        let mut request = Request::post("/webhooks/bitbucket")
            .header("x-event-key", event)
            .header("content-type", "application/json");
        if let Some(signature) = signature {
            request = request.header("x-hub-signature", signature);
        }
        self.send(request.body(Body::from(body)).unwrap()).await.0
    }

    fn sign(&self, payload: &Value) -> String {
        sign(self.bb.webhook_secret(), payload.to_string().as_bytes())
    }
}

fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn check(sha: &str, state: CheckState) -> CheckRun {
    CheckRun {
        sha: sha.into(),
        state,
        title: "2 checks ran on a laptop".into(),
        summary: "All of them passed.".into(),
        details_url: "https://preci.test/runs/1".into(),
    }
}

fn evaluate(sha: &str) -> String {
    serde_json::to_string(&Job::Evaluate {
        repo: "bitbucket.org/acme/app".into(),
        sha: sha.into(),
    })
    .unwrap()
}

// ---- the contract that every forge client meets ----

struct Contract {
    repo: Fixture,
    app: App,
    bb: StubBitbucket,
}

impl ForgeWorld for Contract {
    fn fixture(&self) -> &Fixture {
        &self.repo
    }

    fn has_tree_hash(&self) -> bool {
        false
    }

    fn has_labels(&self) -> bool {
        false
    }

    fn has_teams(&self) -> bool {
        false
    }

    fn workflow(&self) -> &str {
        "bitbucket-pipelines.yml"
    }

    fn open_pr(&self, branch: &str, author: &str, from_fork: bool) -> u64 {
        self.bb.open_pr(SLUG, branch, author, from_fork)
    }

    fn pushed(&self) {
        self.bb.sync(SLUG);
    }

    fn review(&self, pr: u64, login: &str, approve: bool) {
        self.bb.review(SLUG, pr, login, approve);
    }

    fn add_writer(&self, login: &str) {
        self.bb.set_permission(login, "write");
    }

    fn add_reader(&self, login: &str) {
        self.bb.set_permission(login, "read");
    }

    /// Bitbucket Cloud's API has no members of groups to add to.
    fn add_to_team(&self, _org: &str, _team: &str, _login: &str) {}

    fn pass_time(&self, seconds: i64) {
        self.bb.advance(seconds);
        preci_server::testutil::advance(&self.app, seconds);
    }

    fn posted(&self, sha: &str) -> Option<Posted> {
        let status = self.bb.statuses(SLUG, sha).pop()?;
        Some(match status.state.as_str() {
            "INPROGRESS" => Posted::Running,
            "SUCCESSFUL" => Posted::Passed,
            "FAILED" => Posted::Failed,
            other => panic!("a state we never post: {other}"),
        })
    }

    /// Bitbucket blocks a merge only with Premium, which the stub doesn't have.
    fn mergeable(&self, _pr: u64) -> Option<bool> {
        None
    }

    fn dispatched(&self) -> Vec<Dispatched> {
        let pipelines = self.bb.pipelines().into_iter();
        pipelines
            .map(|p| Dispatched {
                id: p.build_number,
                branch: p.ref_name,
                legs: serde_json::from_str(&p.variables["PRECI_LEGS"]).unwrap(),
            })
            .collect()
    }

    fn finish_run(&self, id: u64, jobs: &[(&str, bool)]) {
        let steps: Vec<(&str, &str)> = jobs
            .iter()
            .map(|(name, passed)| (*name, if *passed { "SUCCESSFUL" } else { "FAILED" }))
            .collect();
        self.bb.finish_pipeline(id, &steps);
    }
}

#[test]
fn forge_contract_bitbucket() {
    let repo = Fixture::new();
    let (app, bb) = connected(&repo.bare);
    let forge = client(&app);
    forge_contract(&forge, &Contract { repo, app, bb });
}

// ---- signatures and webhooks ----

/// <https://support.atlassian.com/bitbucket-cloud/docs/manage-webhooks/#Testing-the-webhook-payload-validation>
#[test]
fn signature_matches_documented_vector() {
    let secret = "It's a Secret to Everybody";
    let header = "sha256=a4771c39fbe90f317c7824e83ddef3caae9cb3d976c214ace1f2937e133263c9";
    assert!(verify_signature(secret, b"Hello World!", header));
    assert!(!verify_signature(secret, b"Hello World?", header));
    assert!(!verify_signature("another secret", b"Hello World!", header));
    assert!(!verify_signature(secret, b"Hello World!", &header[7..]));
}

fn push_payload(sha: &str) -> Value {
    json!({"repository": {"full_name": "acme/app"},
           "push": {"changes": [{"new": {"type": "branch", "name": BRANCH,
                                         "target": {"hash": sha}}}]}})
}

#[tokio::test]
async fn missing_signature_rejected() {
    let w = World::new();
    let payload = push_payload(&w.head);
    let good = w.sign(&payload);
    for signature in [None, Some(""), Some("sha256=00"), Some(&good[7..])] {
        assert_eq!(
            w.webhook("repo:push", &payload, signature).await,
            StatusCode::UNAUTHORIZED,
            "{signature:?}"
        );
    }
    let wrong = sign("not the secret", payload.to_string().as_bytes());
    assert_eq!(
        w.webhook("repo:push", &payload, Some(&wrong)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(w.jobs(), [""; 0]);
    assert_eq!(
        w.webhook("repo:push", &payload, Some(&good)).await,
        StatusCode::ACCEPTED
    );
    assert_eq!(w.jobs(), [evaluate(&w.head)]);
}

#[tokio::test]
async fn webhooks_are_refused_until_bitbucket_is_connected() {
    let w = World::new();
    settings::remove(w.app.store.as_ref(), "bitbucket_webhook_secret").unwrap();
    let payload = push_payload(&w.head);
    // Signed with an empty secret, which must not count as a match.
    let signature = sign("", payload.to_string().as_bytes());
    assert_eq!(
        w.webhook("repo:push", &payload, Some(&signature)).await,
        StatusCode::UNAUTHORIZED
    );
}

/// Pull request events give only the first 12 characters of the commit.
#[tokio::test]
async fn a_pull_request_event_queues_the_whole_commit_id() {
    let w = World::new();
    let pr = json!({"repository": {"full_name": "acme/app"},
                    "pullrequest": {"id": 1, "source": {
                        "commit": {"hash": &w.head[..12]},
                        "repository": {"full_name": "acme/app"}}}});
    for event in ["pullrequest:created", "pullrequest:approved"] {
        let status = w.webhook(event, &pr, Some(&w.sign(&pr))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    assert_eq!(w.jobs(), [evaluate(&w.head)]);
}

#[tokio::test]
async fn an_event_from_a_fork_that_cannot_be_read_queues_the_commit() {
    let w = World::new();
    for repository in [json!({"full_name": "mallory/secret"}), Value::Null] {
        let pr = json!({"repository": {"full_name": "acme/app"},
                        "pullrequest": {"id": 1, "source": {
                            "commit": {"hash": &w.head[..12]}, "repository": repository}}});
        let status = w
            .webhook("pullrequest:created", &pr, Some(&w.sign(&pr)))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(w.jobs(), [evaluate(&w.head)]);
        w.app.store.exec("DELETE FROM jobs", &[]).unwrap();
    }
    // Bitbucket doesn't have this one in the repo either, so nothing can be posted.
    let pr = json!({"repository": {"full_name": "acme/app"},
                    "pullrequest": {"id": 1, "source": {
                        "commit": {"hash": "0123456789ab"}, "repository": null}}});
    let status = w
        .webhook("pullrequest:created", &pr, Some(&w.sign(&pr)))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(w.jobs(), [""; 0]);
}

#[tokio::test]
async fn events_about_our_own_status_or_other_workspaces_do_nothing() {
    let w = World::new();
    let status = |key: &str| {
        json!({"repository": {"full_name": "acme/app"},
               "commit_status": {"key": key, "links": {"commit": {"href":
                   format!("https://api.bitbucket.org/2.0/repositories/acme/app/commit/{}", w.head)}}}})
    };
    let mut other = push_payload(&w.head);
    other["repository"]["full_name"] = "mallory/app".into();
    let deleted = json!({"repository": {"full_name": "acme/app"},
                         "push": {"changes": [{"new": null}]}});
    for (event, payload) in [
        ("repo:commit_status_created", status(CHECK_KEY)),
        ("repo:push", other),
        ("repo:push", deleted),
        (
            "repo:fork",
            json!({"repository": {"full_name": "acme/app"}}),
        ),
    ] {
        let got = w.webhook(event, &payload, Some(&w.sign(&payload))).await;
        assert_eq!(got, StatusCode::ACCEPTED, "{event}");
    }
    assert_eq!(w.jobs(), [""; 0]);

    let pipeline = status("some-pipeline");
    w.webhook(
        "repo:commit_status_updated",
        &pipeline,
        Some(&w.sign(&pipeline)),
    )
    .await;
    assert_eq!(w.jobs(), [evaluate(&w.head)]);
}

fn connect(cookie: &str, body: &Value) -> Request<Body> {
    Request::put("/api/v1/forges/bitbucket")
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, "http://127.0.0.1:8787")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn only_values_that_can_work_connect_a_workspace() {
    let w = World::new();
    let store = w.app.store.as_ref();
    let of = |workspace: &str, token: &str, webhook_secret: &str| {
        let request = Connect {
            workspace: workspace.into(),
            token: token.into(),
            webhook_secret: webhook_secret.into(),
        };
        outcome(bitbucket::connect(&w.app, request)).0
    };
    // Nothing over the network does it.
    let body = json!({"workspace": "Other", "token": "secret-token", "webhook_secret": "hush"});
    let (status, answer) = w.send(connect(&admin_cookie(&w.app), &body)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!answer.contains("secret-token"));

    for (workspace, token, hook) in [
        ("a/b", "t", "s"),
        ("acme", "", "s"),
        ("acme", "t", ""),
        ("acme", "a\nb", "s"),
    ] {
        assert_eq!(of(workspace, token, hook), StatusCode::BAD_REQUEST);
    }
    assert_eq!(of("Other", "secret-token", "hush"), StatusCode::NO_CONTENT);
    let stored = |key: &str| settings::get(store, key).unwrap().unwrap();
    assert_eq!(stored("bitbucket_workspace"), "other");
    assert_eq!(stored("bitbucket_token"), "secret-token");
    assert_eq!(stored("bitbucket_webhook_secret"), "hush");
}

#[test]
fn another_workspace_or_no_connection_has_no_client() {
    let w = World::new();
    let of = |name: &str| Bitbucket::for_repo(&w.app, &RepoName::parse(name).unwrap()).err();
    assert_eq!(
        of("bitbucket.org/mallory/app"),
        Some(ForgeError::NotInstalled)
    );
    // The same owner and name on another forge is another repo.
    assert!(matches!(
        of("github.com/acme/app"),
        Some(ForgeError::Other(_))
    ));
    settings::remove(w.app.store.as_ref(), "bitbucket_token").unwrap();
    assert_eq!(
        of("bitbucket.org/acme/app"),
        Some(ForgeError::NotRegistered)
    );
}

// ---- reading ----

#[test]
fn renamed_files_list_both_paths() {
    let w = World::new();
    w.bb.set_page_size(1);
    let mut files = w.client().changed_files(&w.main, &w.head).unwrap().unwrap();
    files.sort();
    assert_eq!(files, ["a.txt", "docs/new name.md", "docs/old name.md"]);
}

/// Only what the branch changed counts, not what `main` gained since.
#[test]
fn changes_on_the_base_branch_are_not_listed() {
    let w = World::new();
    git(&w.work, &["checkout", "-q", "main"]);
    let newer = w.commit("later.txt", "x");
    let mut files = w.client().changed_files(&newer, &w.head).unwrap().unwrap();
    files.sort();
    assert_eq!(files, ["a.txt", "docs/new name.md", "docs/old name.md"]);
    assert_eq!(w.client().merge_base("main", &w.head).unwrap(), w.main);
}

#[test]
fn paged_diffstat_over_300_is_none() {
    let w = World::new();
    for n in 0..297 {
        std::fs::write(w.work.join(format!("f{n}")), "x").unwrap();
    }
    // With the two changes that the branch already has: exactly 300 entries.
    let head = w.commit("f297", "x");
    let listed = w.client().changed_files(&w.main, &head).unwrap();
    // A rename is one entry with two paths.
    assert_eq!(listed.map(|files| files.len()), Some(301));
    let head = w.commit("one-more", "x");
    assert_eq!(w.client().changed_files(&w.main, &head).unwrap(), None);
}

#[test]
fn files_are_read_and_hashed_as_git_does() {
    let w = World::new();
    let long = "x".repeat(200);
    let head = w.commit("long.txt", &long);
    let client = w.client();
    assert_eq!(client.file("long.txt", &head).unwrap(), Some(long));
    for path in ["long.txt", "a.txt", "docs/new name.md"] {
        assert_eq!(
            client.blob_sha(path, &head).unwrap(),
            Some(git(&w.work, &["rev-parse", &format!("{head}:{path}")])),
            "{path}"
        );
    }
    assert_eq!(client.file("docs", &head).unwrap(), None, "a folder");
    assert_eq!(client.file("nope", &head).unwrap(), None);
    let gone = "1".repeat(40);
    assert_eq!(client.file("a.txt", &gone), Err(ForgeError::NotFound));
    assert_eq!(client.blob_sha("a.txt", &gone), Err(ForgeError::NotFound));
    assert!(matches!(
        client.file("../secret", &head),
        Err(ForgeError::Other(_))
    ));
}

#[test]
fn the_tree_hash_is_unknown_but_the_commit_is_checked() {
    let w = World::new();
    assert_eq!(w.client().commit_tree(&w.head), Ok(None));
    assert_eq!(
        w.client().commit_tree(&"1".repeat(40)),
        Err(ForgeError::NotFound)
    );
    w.bb.fail_next("/commit/", 500, "boom");
    assert_eq!(
        w.client().commit_tree(&w.head),
        Err(ForgeError::Unavailable)
    );
}

#[test]
fn open_pull_requests_are_found_by_their_whole_head() {
    let w = World::new();
    let client = w.client();
    w.bb.set_page_size(1);
    let number = w.open_pr();
    let forked = w.bb.open_pr(SLUG, BRANCH, "mallory", true);
    let found = client.open_prs_for(&w.head).unwrap();
    let seen: Vec<_> = found
        .iter()
        .map(|pr| (pr.number, pr.author.as_str(), pr.from_fork))
        .collect();
    assert_eq!(seen, [(number, "alice", false), (forked, "mallory", true)]);
    let pr = &found[0];
    assert_eq!(pr.head_sha, w.head);
    assert_eq!(
        (pr.head_ref.as_str(), pr.base_ref.as_str()),
        (BRANCH, "main")
    );
    // The same first 12 characters are not enough.
    let lookalike = format!("{}{}", &w.head[..12], "0".repeat(28));
    assert_eq!(client.open_prs_for(&lookalike).unwrap(), []);
    assert_eq!(client.open_prs_for(&w.main).unwrap(), []);
}

/// The sweep closes every head that isn't listed, so the list is whole or an error.
#[test]
fn every_open_pull_request_is_listed() {
    let w = World::new();
    w.bb.set_page_size(1);
    let first = w.open_pr();
    git(&w.work, &["checkout", "-qb", "feat/y"]);
    let other = w.commit("c.txt", "four");
    let second = w.bb.open_pr(SLUG, "feat/y", "bob", false);
    let forked = w.bb.open_pr(SLUG, BRANCH, "mallory", true);
    let listed: Vec<_> = w
        .client()
        .open_prs()
        .unwrap()
        .into_iter()
        .map(|pr| (pr.number, pr.head_sha, pr.from_fork))
        .collect();
    assert_eq!(
        listed,
        [
            (first, w.head.clone(), false),
            (second, other, false),
            (forked, w.head.clone(), true)
        ]
    );
    w.bb.fail_next("/commit/", 500, "boom");
    assert_eq!(w.client().open_prs(), Err(ForgeError::Unavailable));
}

// ---- reviews, people, labels ----

fn answer_of(client: &Bitbucket, pr: u64, login: &str) -> Option<(String, String)> {
    client
        .reviews(pr)
        .unwrap()
        .into_iter()
        .rfind(|review| review.login == login)
        .map(|review| (review.state, review.commit_id))
}

#[test]
fn changed_request_is_not_an_approval() {
    let w = World::new();
    let pr = w.open_pr();
    assert_eq!(w.client().reviews(pr).unwrap(), []);
    w.pass_time(60);
    w.bb.review(SLUG, pr, "wendy", true);
    assert_eq!(
        answer_of(&w.client(), pr, "wendy"),
        Some(("APPROVED".into(), w.head.clone()))
    );
    w.pass_time(60);
    w.bb.review(SLUG, pr, "wendy", false);
    let (state, _) = answer_of(&w.client(), pr, "wendy").unwrap();
    assert_eq!(state, "CHANGES_REQUESTED");
}

/// Bitbucket keeps an approval when the branch moves, and doesn't say which commit it was for.
#[test]
fn approval_before_the_last_push_is_ignored() {
    let w = World::new();
    w.bb.set_page_size(1);
    let pr = w.open_pr();
    w.pass_time(60);
    w.bb.review(SLUG, pr, "wendy", true);
    w.pass_time(60);
    let new = w.commit("b.txt", "three");
    w.bb.sync(SLUG);
    assert_eq!(
        answer_of(&w.client(), pr, "wendy"),
        Some(("APPROVED".into(), w.head.clone()))
    );
    w.pass_time(60);
    w.bb.review(SLUG, pr, "wendy", true);
    assert_eq!(
        answer_of(&w.client(), pr, "wendy"),
        Some(("APPROVED".into(), new))
    );
}

/// An approval at the very moment of a push could have been for either commit.
#[test]
fn approval_as_old_as_the_push_counts_for_neither() {
    let w = World::new();
    let pr = w.open_pr();
    w.bb.review(SLUG, pr, "wendy", true);
    assert_eq!(
        answer_of(&w.client(), pr, "wendy"),
        Some(("APPROVED".into(), String::new()))
    );
}

#[test]
fn writers_are_asked_for_and_nobody_is_in_a_team() {
    let w = World::new();
    w.bb.set_permission("wendy", "write");
    w.bb.set_permission("ada", "admin");
    w.bb.set_permission("rita", "read");
    let client = w.client();
    assert!(client.can_write("wendy").unwrap());
    assert!(client.can_write("ada").unwrap());
    assert!(!client.can_write("rita").unwrap());
    assert!(!client.can_write("nobody").unwrap());
    // Nothing that could change the query.
    assert!(!client.can_write("x\" OR permission=\"admin").unwrap());
    // Bitbucket Cloud's API doesn't say who is in a group, so a group grants nothing.
    assert!(!client.in_team("acme", "platform", "wendy").unwrap());
}

#[test]
fn there_are_no_labels() {
    let w = World::new();
    let pr = w.open_pr();
    let client = w.client();
    let found = client
        .label_appliers(pr, "preci-override", &w.head)
        .unwrap();
    assert_eq!(found, [""; 0]);
}

// ---- the check and hosted runs ----

#[test]
fn the_check_is_one_build_status() {
    let w = World::new();
    let client = w.client();
    for (state, word) in [
        (CheckState::InProgress, "INPROGRESS"),
        (CheckState::Failure, "FAILED"),
        (CheckState::ActionRequired, "FAILED"),
        (CheckState::Success, "SUCCESSFUL"),
    ] {
        assert_eq!(client.put_check(Some(7), &check(&w.head, state)), Ok(0));
        let posted = w.bb.statuses(SLUG, &w.head);
        let [status] = &posted[..] else {
            panic!("one status, not {posted:?}");
        };
        assert_eq!(
            (
                status.key.as_str(),
                status.state.as_str(),
                status.name.as_str()
            ),
            (CHECK_KEY, word, "preci/verified")
        );
        assert_eq!(status.url, "https://preci.test/runs/1");
        assert_eq!(status.description, "2 checks ran on a laptop");
    }
}

/// Bitbucket Cloud refuses longer keys:
/// <https://docs.cloudbees.com/docs/cloudbees-ci-kb/latest/troubleshooting-guides/bitbucket-cloud-build-status-key-length-error>
#[test]
fn key_fits_the_length_limit() {
    assert_eq!(MAX_KEY, 40);
    assert!(CHECK_KEY.len() <= MAX_KEY);
}

#[test]
fn a_dispatch_starts_the_custom_pipeline_at_the_branchs_head() {
    let w = World::new();
    let client = w.client();
    let legs = json!([{"id": "bitbucket-pipelines.yml/test", "name": "test"}]);
    let id = client
        .dispatch("bitbucket-pipelines.yml", BRANCH, &legs)
        .unwrap();
    let [started] = &w.bb.pipelines()[..] else {
        panic!("one pipeline");
    };
    assert_eq!(started.build_number, id);
    assert_eq!(
        (started.ref_name.as_str(), &started.commit),
        (BRANCH, &w.head)
    );
    assert_eq!(
        (
            started.selector_type.as_str(),
            started.selector_pattern.as_str()
        ),
        ("custom", "preci")
    );
    let sent: Value = serde_json::from_str(&started.variables["PRECI_LEGS"]).unwrap();
    assert_eq!(sent, legs);
}

#[test]
fn an_older_run_is_found_past_the_first_page() {
    let w = World::new();
    let client = w.client();
    w.bb.set_page_size(1);
    let ids: Vec<u64> = (0..3)
        .map(|_| client.dispatch("", BRANCH, &json!([])).unwrap())
        .collect();
    assert_eq!(client.run(ids[0]).unwrap().id, ids[0]);
    assert_eq!(client.run(999), Err(ForgeError::NotFound));
    let mut at: Vec<u64> = client
        .runs_at(&w.head)
        .unwrap()
        .iter()
        .map(|run| run.id)
        .collect();
    at.sort_unstable();
    assert_eq!(at, ids);
    assert_eq!(client.runs_at(&w.main).unwrap(), []);
}

#[test]
fn stopped_build_is_not_a_pass() {
    let w = World::new();
    let client = w.client();
    let id = client.dispatch("", BRANCH, &json!([])).unwrap();
    let run = client.run(id).unwrap();
    assert_eq!(run.status, "in_progress");
    assert_eq!(run.path, "bitbucket-pipelines.yml");
    assert_eq!(run.head_sha, w.head);
    let results = [
        "SUCCESSFUL",
        "STOPPED",
        "FAILED",
        "ERROR",
        "NOT_RUN",
        "EXPIRED",
        "NEW",
    ];
    let steps: Vec<(&str, &str)> = results.iter().map(|r| (*r, *r)).collect();
    w.bb.finish_pipeline(id, &steps);
    assert_eq!(client.run(id).unwrap().status, "completed");
    let jobs = client.run_jobs(id).unwrap();
    for job in &jobs {
        let passed = job.conclusion.as_deref() == Some("success");
        assert_eq!(passed, job.name == "SUCCESSFUL", "{job:?}");
        // Only a real failure may count against a device in a spot check.
        let failed = job.conclusion.as_deref() == Some("failure");
        assert_eq!(failed, job.name == "FAILED", "{job:?}");
        assert_eq!(job.started_at, Some(START));
        assert_eq!(job.completed_at, Some(START + 30));
    }
    assert_eq!(jobs.len(), results.len());
}

// ---- failures ----

#[test]
fn token_never_in_errors() {
    let w = World::new();
    let client = w.client();
    let token = w.bb.token().to_string();
    for status in [401, 403, 400, 429, 500, 404] {
        // A server that repeats what it was sent.
        w.bb.fail_next("/commit/", status, &format!("bad header Bearer {token}"));
        let error = client.commit_tree(&w.head).unwrap_err();
        let said = format!("{error} {error:?}");
        assert!(!said.contains(&token), "{said}");
    }
    let error = client
        .dispatch("", "no-such-branch", &json!([]))
        .unwrap_err();
    assert!(!format!("{error:?}").contains(&token));
    let sent = w.bb.requests();
    assert!(
        sent.iter()
            .all(|r| r.authorization == format!("Bearer {token}"))
    );
}

#[test]
fn a_rate_limit_says_when_to_try_again() {
    let w = World::new();
    w.bb.fail_next(
        "/commit/",
        429,
        "Rate limit for this resource has been exceeded",
    );
    assert_eq!(
        w.client().commit_tree(&w.head),
        Err(ForgeError::RateLimited { until: START + 60 })
    );
}

#[test]
fn next_page_on_another_host_is_refused() {
    let w = World::new();
    let elsewhere = StubBitbucket::start();
    w.bb.set_page_size(1);
    w.bb.set_next_origin(elsewhere.api_url().trim_end_matches("/2.0"));
    let error = w.client().changed_files(&w.main, &w.head).unwrap_err();
    assert!(matches!(error, ForgeError::Other(_)), "{error:?}");
    assert_eq!(elsewhere.requests(), []);
}
