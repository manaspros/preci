//! The GitHub App: calls to the API, incoming webhooks, and registering the App.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use preci_server::github::{
    self, CheckRun, CheckState, Credentials, Github, GithubError, verify_signature,
};
use preci_server::jobs::{Job, Jobs};
use preci_server::testutil::{START, admin_cookie, advance, setup_token, test_app};
use preci_server::{App, router, settings, vals};
use preci_stubs::StubGithub;
use serde_json::{Value, json};
use tower::ServiceExt;

const REPO: &str = "acme/app";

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

const WORKFLOW: &str = "on:\n  workflow_dispatch:\n    inputs:\n      preci_legs: {type: string}\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps: [{run: npm test}]\n";

/// A repo on the stub GitHub with `main` and a branch `feat/x` one commit ahead, and a server whose
/// App is registered and installed there. Both clocks stand at `START`.
struct World {
    app: App,
    gh: StubGithub,
    work: PathBuf,
    main: String,
    head: String,
    _dir: tempfile::TempDir,
}

fn credentials(gh: &StubGithub) -> Credentials {
    Credentials {
        app_id: gh.app_id(),
        client_id: gh.client_id().into(),
        slug: "preci-stub".into(),
        private_key: gh.private_key_pem().into(),
        webhook_secret: gh.webhook_secret().into(),
    }
}

/// `app.git` and `work`, made once per test process and copied for each test: running git a dozen
/// times per test is slow on Windows.
struct Template {
    dir: tempfile::TempDir,
    main: String,
    head: String,
}

fn template() -> &'static Template {
    static TEMPLATE: OnceLock<Template> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join(".github/workflows")).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join(".github/workflows/ci.yml"), WORKFLOW).unwrap();
        std::fs::write(work.join(".preci.yml"), "version: 1\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", "one"]);
        let main = git(&work, &["rev-parse", "HEAD"]);
        git(dir.path(), &["clone", "-q", "--bare", "work", "app.git"]);
        // Relative, so that a copy pushes to its own `app.git`.
        git(&work, &["remote", "add", "origin", "../app.git"]);
        git(&work, &["checkout", "-qb", "feat/x"]);
        let head = commit(&work, "a.txt", "two");
        Template { dir, main, head }
    })
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

fn world() -> World {
    let template = template();
    let (main, head) = (template.main.clone(), template.head.clone());
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template.dir.path(), dir.path());
    let (bare, work) = (dir.path().join("app.git"), dir.path().join("work"));

    let gh = StubGithub::start();
    gh.set_time(START);
    gh.add_repo(REPO, &bare);
    let mut app = test_app();
    app.urls.github_api = gh.url();
    app.urls.github = gh.url();
    credentials(&gh).save(app.store.as_ref()).unwrap();
    World {
        app,
        gh,
        work,
        main,
        head,
        _dir: dir,
    }
}

/// Commits one file on the current branch and pushes it.
fn commit(work: &Path, file: &str, text: &str) -> String {
    std::fs::write(work.join(file), text).unwrap();
    git(work, &["add", "."]);
    git(work, &["commit", "-qm", "change"]);
    git(work, &["push", "-q", "origin", "HEAD"]);
    git(work, &["rev-parse", "HEAD"])
}

impl World {
    fn github(&self) -> Github {
        Github::for_repo(&self.app, REPO).unwrap()
    }

    fn pass_time(&self, seconds: i64) {
        advance(&self.app, seconds);
        self.gh.set_time(self.app.clock.now());
    }

    fn calls(&self, path_part: &str) -> usize {
        self.gh
            .requests()
            .iter()
            .filter(|r| r.path.contains(path_part))
            .count()
    }
}

// ---- webhooks ----

fn sign(secret: &str, body: &str) -> String {
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn delivery(id: &str, event: &str, body: &str, signature: Option<&str>) -> Request<Body> {
    let mut request = Request::post("/webhooks/github")
        .header("x-github-event", event)
        .header("x-github-delivery", id)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(signature) = signature {
        request = request.header("x-hub-signature-256", signature);
    }
    request.body(Body::from(body.to_string())).unwrap()
}

/// Status, `Location` header and body.
fn send(app: &App, request: Request<Body>) -> (StatusCode, String, Value) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let response = router(app.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let location = response
            .headers()
            .get(header::LOCATION)
            .map(|value| value.to_str().unwrap().to_string())
            .unwrap_or_default();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&body).unwrap_or_default();
        (status, location, body)
    })
}

fn count(app: &App, table: &str) -> i64 {
    app.store
        .query(&format!("SELECT COUNT(*) AS n FROM {table}"), &[])
        .unwrap()[0]
        .int("n")
        .unwrap()
}

/// (job, state, not_before, attempts) in the order they were queued.
fn queued(app: &App) -> Vec<(Job, String, i64, i64)> {
    app.store
        .query(
            "SELECT job, state, not_before, attempts FROM jobs ORDER BY id",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| {
            (
                serde_json::from_str(row.text("job").unwrap()).unwrap(),
                row.text("state").unwrap().to_string(),
                row.int("not_before").unwrap(),
                row.int("attempts").unwrap(),
            )
        })
        .collect()
}

fn refused_webhook(app: &App, request: Request<Body>) {
    let (status, _, body) = send(app, request);
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body["next"].as_str().is_some_and(|next| !next.is_empty()));
    assert_eq!(count(app, "deliveries"), 0);
    assert_eq!(count(app, "jobs"), 0);
}

const PING: &str = r#"{"zen":"Keep it logically awesome."}"#;

#[test]
fn signature_matches_github_vector() {
    // https://docs.github.com/en/webhooks/using-webhooks/validating-webhook-deliveries
    let secret = "It's a Secret to Everybody";
    let digest = "757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
    assert!(verify_signature(
        secret,
        b"Hello, World!",
        &format!("sha256={digest}")
    ));
    assert!(!verify_signature(
        secret,
        b"Hello, World?",
        &format!("sha256={digest}")
    ));
    // The prefix is part of the format, and a shortened digest proves nothing.
    assert!(!verify_signature(secret, b"Hello, World!", digest));
    assert!(!verify_signature(
        secret,
        b"Hello, World!",
        &format!("sha256={}", &digest[..32])
    ));
    assert!(!verify_signature(secret, b"Hello, World!", "sha256="));
}

#[test]
fn bad_signature_rejected() {
    let w = world();
    let wrong_key = sign("another secret", PING);
    refused_webhook(&w.app, delivery("d1", "ping", PING, Some(&wrong_key)));
    refused_webhook(&w.app, delivery("d1", "ping", PING, Some("sha256=zz")));
}

#[test]
fn missing_signature_rejected() {
    let w = world();
    refused_webhook(&w.app, delivery("d1", "ping", PING, None));
}

#[test]
fn sha1_signature_rejected() {
    let w = world();
    let sha1 = "sha1=7d38cdd689735b008b3c702edd92eea23791c5f6";
    refused_webhook(&w.app, delivery("d1", "ping", PING, Some(sha1)));
    let mut request = delivery("d1", "ping", PING, None);
    request
        .headers_mut()
        .insert("x-hub-signature", sha1.parse().unwrap());
    refused_webhook(&w.app, request);
}

#[test]
fn webhook_without_a_registered_app_is_rejected() {
    // An empty secret must not become a valid key.
    let app = test_app();
    refused_webhook(&app, delivery("d1", "ping", PING, Some(&sign("", PING))));
}

#[test]
fn signature_checked_on_raw_bytes() {
    let w = world();
    let signature = sign(w.gh.webhook_secret(), PING);
    let spaced = PING.replace(':', ": ");
    refused_webhook(&w.app, delivery("d1", "ping", &spaced, Some(&signature)));
    let (status, _, _) = send(&w.app, delivery("d1", "ping", PING, Some(&signature)));
    assert_eq!(status, StatusCode::ACCEPTED);
}

/// A server on a real port that the stub sends webhooks to.
struct Live {
    _runtime: tokio::runtime::Runtime,
}

fn listen(w: &World) -> Live {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let address = listener.local_addr().unwrap();
    let router = router(w.app.clone());
    runtime.spawn(async move { axum::serve(listener, router).await });
    w.gh.webhook_target(
        &format!("http://{address}/webhooks/github"),
        w.gh.webhook_secret(),
    );
    Live { _runtime: runtime }
}

/// Counts how often a webhook job runs. The first `failures` runs fail; the others do the real work.
fn count_webhook_jobs(app: &mut App, failures: usize) -> Arc<AtomicUsize> {
    let runs = Arc::new(AtomicUsize::new(0));
    let counter = runs.clone();
    app.jobs = Jobs::with_handler(app.clock.clone(), move |app, job| {
        let Job::Webhook { delivery } = job else {
            return Ok(());
        };
        if counter.fetch_add(1, Ordering::SeqCst) < failures {
            anyhow::bail!("not this time");
        }
        github::handle_delivery(app, delivery)
    });
    runs
}

#[test]
fn duplicate_delivery_runs_once() {
    let mut w = world();
    let runs = count_webhook_jobs(&mut w.app, 0);
    let _live = listen(&w);
    w.gh.open_pr(REPO, "feat/x", "dev", false);
    let id = w.gh.deliveries()[0].id.clone();
    w.gh.redeliver(&id);
    w.app.jobs.run_due(&w.app).unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    w.gh.redeliver(&id);
    w.app.jobs.run_due(&w.app).unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(w.gh.deliveries().iter().all(|d| d.status == 202));
    assert_eq!(count(&w.app, "deliveries"), 1);
}

#[test]
fn redelivery_after_failure_runs_again() {
    let mut w = world();
    let runs = count_webhook_jobs(&mut w.app, 5);
    let _live = listen(&w);
    w.gh.open_pr(REPO, "feat/x", "dev", false);
    for _ in 0..5 {
        w.app.jobs.run_due(&w.app).unwrap();
        w.pass_time(3600);
    }
    assert_eq!(w.app.jobs.failed(w.app.store.as_ref()).unwrap().len(), 1);

    w.gh.redeliver(&w.gh.deliveries()[0].id);
    w.app.jobs.run_due(&w.app).unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 6);
    assert!(w.app.jobs.failed(w.app.store.as_ref()).unwrap().is_empty());
}

#[test]
fn webhook_answers_before_work() {
    let mut w = world();
    w.app.jobs = Jobs::with_handler(w.app.clock.clone(), |app, _| {
        Github::for_repo(app, REPO)?.default_branch()?;
        Ok(())
    });
    let _live = listen(&w);
    let blocked = w.gh.hold();
    let workers = w.app.jobs.start(&w.app);
    w.gh.open_pr(REPO, "feat/x", "dev", false);
    assert_eq!(w.gh.deliveries()[0].status, 202);
    let webhook = queued(&w.app)
        .into_iter()
        .find(|(job, ..)| matches!(job, Job::Webhook { .. }));
    assert!(webhook.is_some(), "the work isn't done yet");
    drop(blocked);
    workers.stop();
}

/// The commits that the queued jobs will evaluate.
fn to_evaluate(app: &App) -> Vec<(String, String)> {
    queued(app)
        .into_iter()
        .filter_map(|(job, ..)| match job {
            Job::Evaluate { repo, sha } => Some((repo, sha)),
            _ => None,
        })
        .collect()
}

#[test]
fn each_event_evaluates_its_commit() {
    let mut w = world();
    count_webhook_jobs(&mut w.app, 0);
    // GitHub keeps the case of a repo's name; the database has one spelling.
    w.gh.add_repo("Acme/Mixed", &w.work.join("../app.git"));
    let _live = listen(&w);
    let handled = |what: &str| {
        for (job, ..) in queued(&w.app) {
            if let Job::Webhook { delivery } = job {
                github::handle_delivery(&w.app, &delivery).unwrap();
            }
        }
        let found = to_evaluate(&w.app);
        w.app.store.exec("DELETE FROM jobs", &[]).unwrap();
        assert!(w.gh.deliveries().iter().all(|d| d.status == 202), "{what}");
        found
    };
    // The full name, as submissions have it.
    let head = |sha: &str| vec![("github.com/acme/app".to_string(), sha.to_string())];

    let pr = w.gh.open_pr(REPO, "feat/x", "dev", false);
    assert_eq!(handled("opened"), head(&w.head));
    w.gh.review(REPO, pr, "owner", "approved");
    assert_eq!(handled("review"), head(&w.head));
    let next = commit(&w.work, "a.txt", "three");
    w.gh.sync(REPO);
    assert_eq!(handled("push and synchronize"), head(&next));
    let run = w.gh.start_run(REPO, "ci.yml", "feat/x", "dev", "push");
    w.gh.finish_run(run, &[("test", "success", 60)]);
    assert_eq!(handled("workflow_run"), head(&next));

    w.gh.open_pr("Acme/Mixed", "feat/x", "dev", false);
    assert_eq!(handled("mixed case")[0].0, "github.com/acme/mixed");

    git(&w.work, &["push", "-q", "origin", "HEAD:gone"]);
    w.gh.sync(REPO);
    handled("new branch");
    git(&w.work, &["push", "-q", "origin", ":gone"]);
    w.gh.sync(REPO);
    assert_eq!(handled("deleted branch"), []);
}

#[test]
fn label_event_records_who_and_on_which_head() {
    let mut w = world();
    count_webhook_jobs(&mut w.app, 0);
    let _live = listen(&w);
    let pr = w.gh.open_pr(REPO, "feat/x", "dev", false);
    w.gh.label(REPO, pr, "Owner", "preci-override");
    w.app.jobs.run_due(&w.app).unwrap();
    // Taking a label off doesn't count as applying it.
    w.gh.unlabel(REPO, pr, "someone", "preci-override");
    w.app.jobs.run_due(&w.app).unwrap();

    let rows = w
        .app
        .store
        .query(
            "SELECT repo, pr, head_sha, login, label FROM overrides",
            &[],
        )
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text("repo").unwrap(), "github.com/acme/app");
    assert_eq!(rows[0].int("pr").unwrap(), pr as i64);
    assert_eq!(rows[0].text("head_sha").unwrap(), w.head);
    assert_eq!(rows[0].text("login").unwrap(), "Owner");
    assert_eq!(rows[0].text("label").unwrap(), "preci-override");
}

#[test]
fn handled_payloads_are_not_kept() {
    let mut w = world();
    count_webhook_jobs(&mut w.app, 0);
    let _live = listen(&w);
    w.gh.open_pr(REPO, "feat/x", "dev", false);
    w.app.jobs.run_due(&w.app).unwrap();
    let rows = w
        .app
        .store
        .query("SELECT payload, handled_at FROM deliveries", &[])
        .unwrap();
    assert_eq!(rows[0].text("payload").unwrap(), "");
    assert_eq!(rows[0].opt_int("handled_at").unwrap(), Some(START));
}

#[test]
fn unknown_events_are_accepted_and_ignored() {
    let w = world();
    for (id, event) in [("d1", "ping"), ("d2", "installation"), ("d3", "issues")] {
        let signature = sign(w.gh.webhook_secret(), PING);
        let (status, _, _) = send(&w.app, delivery(id, event, PING, Some(&signature)));
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    w.app.jobs.run_due(&w.app).unwrap();
    assert!(queued(&w.app).is_empty());
}

// ---- authentication ----

#[test]
fn jwt_claims_are_in_range() {
    let w = world();
    w.github();
    let requests = w.gh.requests();
    let jwt = requests[0].authorization.as_deref().unwrap();
    let jwt = jwt.strip_prefix("Bearer ").unwrap();
    let parts: Vec<Value> = jwt
        .split('.')
        .take(2)
        .map(|part| serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap())
        .collect();
    assert_eq!(parts[0]["alg"], "RS256");
    let claims = &parts[1];
    assert_eq!(claims["iat"], START - 60);
    let exp = claims["exp"].as_i64().unwrap();
    assert!(exp > START && exp <= START + 600, "{exp}");
    assert_eq!(claims["iss"], w.gh.client_id());
}

#[test]
fn installation_token_is_narrowed() {
    let w = world();
    let other = w.work.join("../app.git");
    w.gh.add_repo("acme/other", &other);
    w.github().default_branch().unwrap();
    let requests = w.gh.requests();
    let asked = requests
        .iter()
        .find(|r| r.path.ends_with("/access_tokens"))
        .unwrap();
    assert_eq!(asked.body["repositories"], json!(["app"]));
}

#[test]
fn installation_token_is_reused_until_five_minutes_before_expiry() {
    let w = world();
    w.github();
    w.pass_time(3600 - 300 - 1);
    w.github().default_branch().unwrap();
    assert_eq!(w.calls("/access_tokens"), 1);
    w.pass_time(1);
    w.github().default_branch().unwrap();
    assert_eq!(w.calls("/access_tokens"), 2);
}

#[test]
fn revoked_token_is_replaced_once() {
    let w = world();
    let github = w.github();
    w.gh.revoke_tokens();
    assert_eq!(github.default_branch().unwrap().sha, w.main);
    assert_eq!(w.calls("/access_tokens"), 2);
}

#[test]
fn a_clock_ends_only_the_tokens_of_its_own_server() {
    let (w, ahead) = (world(), world());
    let github = w.github();
    ahead.pass_time(3600);
    ahead.github();
    github.default_branch().unwrap();
    assert_eq!(w.calls("/access_tokens"), 1);
}

#[test]
fn a_server_uses_only_the_tokens_it_asked_for() {
    // Another server at the same address: here a second one, in tests also a new stub that got the
    // port of a dropped one.
    let w = world();
    w.github();
    let mut other = test_app();
    other.urls.github_api = w.gh.url();
    credentials(&w.gh).save(other.store.as_ref()).unwrap();
    Github::for_repo(&other, REPO).unwrap();
    assert_eq!(w.calls("/access_tokens"), 2);
}

#[test]
fn missing_app_and_missing_installation_are_told_apart() {
    let w = world();
    let error = Github::for_repo(&w.app, "acme/elsewhere").err().unwrap();
    assert_eq!(error, GithubError::NotInstalled);
    let error = Github::for_repo(&test_app(), REPO).err().unwrap();
    assert_eq!(error, GithubError::NotRegistered);
}

#[test]
fn api_base_url_is_configurable() {
    let w = world();
    w.github().default_branch().unwrap();
    assert!(w.calls("/repos/acme/app") > 0, "calls go to the given host");
    // GitHub Enterprise Server has its API under a path.
    let mut app = w.app.clone();
    app.urls.github_api = format!("{}/api/v3", w.gh.url());
    let _ = Github::for_repo(&app, REPO);
    assert_eq!(w.calls("/api/v3/repos/acme/app/installation"), 1);
}

#[test]
fn rate_limited_is_retried_later() {
    for status in [403, 429] {
        let mut w = world();
        w.app.jobs = Jobs::with_handler(w.app.clock.clone(), |app, _| {
            Github::for_repo(app, REPO)?.default_branch()?;
            Ok(())
        });
        let job = Job::Evaluate {
            repo: "github.com/acme/app".into(),
            sha: w.head.clone(),
        };
        w.app
            .jobs
            .push(w.app.store.as_ref(), job.clone(), START)
            .unwrap();
        w.gh.fail_next("/branches/", status);
        w.app.jobs.run_due(&w.app).unwrap();
        assert_eq!(
            queued(&w.app),
            [(job, "pending".to_string(), START + 60, 0)],
            "{status}"
        );
        w.pass_time(60);
        w.app.jobs.run_due(&w.app).unwrap();
        assert!(queued(&w.app).is_empty());
    }
}

#[test]
fn a_plain_refusal_is_not_a_rate_limit() {
    let w = world();
    w.gh.set_app_permission("checks", None);
    let error = w.github().put_check_run(None, &check(&w.head)).unwrap_err();
    assert!(
        matches!(&error, GithubError::Refused { status: 403, message } if message.contains("not accessible")),
        "{error}"
    );
}

#[test]
fn github_down_is_unavailable() {
    let w = world();
    let github = w.github();
    w.gh.fail_next("/branches/", 502);
    assert_eq!(github.default_branch(), Err(GithubError::Unavailable));
    let mut app = test_app();
    credentials(&w.gh).save(app.store.as_ref()).unwrap();
    app.urls.github_api = "http://127.0.0.1:1".into();
    assert_eq!(
        Github::for_repo(&app, REPO).err(),
        Some(GithubError::Unavailable)
    );
}

// ---- reads ----

#[test]
fn reads_commits_and_files() {
    let w = world();
    let github = w.github();
    let branch = github.default_branch().unwrap();
    assert_eq!((branch.name.as_str(), &branch.sha), ("main", &w.main));
    let tree = git(&w.work, &["rev-parse", "HEAD^{tree}"]);
    assert_eq!(github.commit_tree(&w.head).unwrap(), tree);
    assert_eq!(github.merge_base("main", &w.head).unwrap(), w.main);
    assert_eq!(github.merge_base("feat/x", &w.main).unwrap(), w.main);
    assert_eq!(
        github.file(".preci.yml", &w.head).unwrap().as_deref(),
        Some("version: 1\n")
    );
    assert_eq!(github.file("a.txt", &w.main).unwrap(), None);
    assert_eq!(github.file(".github", &w.main).unwrap(), None);
    let blob = git(&w.work, &["rev-parse", "HEAD:.github/workflows/ci.yml"]);
    let path = ".github/workflows/ci.yml";
    assert_eq!(github.blob_sha(path, &w.head).unwrap(), Some(blob));
    assert_eq!(github.blob_sha("nope.yml", &w.head).unwrap(), None);
}

#[test]
fn a_missing_commit_is_not_a_missing_file() {
    // Both are 404 on GitHub. Taking the first for the second would hide a changed workflow.
    let w = world();
    let github = w.github();
    let unknown = "1234567890123456789012345678901234567890";
    assert_eq!(
        github.file(".preci.yml", unknown),
        Err(GithubError::NotFound)
    );
    assert_eq!(
        github.blob_sha(".preci.yml", unknown),
        Err(GithubError::NotFound)
    );
    assert_eq!(github.commit_tree(unknown), Err(GithubError::NotFound));
    assert_eq!(
        github.merge_base("main", unknown),
        Err(GithubError::NotFound)
    );
}

#[test]
fn a_file_too_large_to_read_is_an_error() {
    let w = world();
    let head = commit(&w.work, "big.yml", &"x".repeat(1024 * 1024 + 1));
    let error = w.github().file("big.yml", &head).unwrap_err();
    assert!(error.to_string().contains("big.yml"), "{error}");
    assert!(w.github().blob_sha("big.yml", &head).unwrap().is_some());
}

#[test]
fn open_prs_are_those_with_this_head() {
    let w = world();
    let own = w.gh.open_pr(REPO, "feat/x", "dev", false);
    let old = w.head.clone();
    let head = commit(&w.work, "a.txt", "three");
    git(&w.work, &["push", "-q", "origin", "HEAD:theirs"]);
    let fork = w.gh.open_pr(REPO, "theirs", "guest", true);
    // An older commit of a PR isn't its head.
    assert_eq!(w.github().open_prs_for(&old).unwrap(), []);
    let mut found = w.github().open_prs_for(&head).unwrap();
    found.sort_by_key(|pr| pr.number);
    assert_eq!(found.len(), 2);
    assert_eq!((found[0].number, found[0].from_fork), (own, false));
    assert_eq!(found[0].author, "dev");
    assert_eq!(found[0].head_ref, "feat/x");
    assert_eq!(found[0].base_ref, "main");
    assert_eq!(found[0].head_sha, head);
    assert_eq!((found[1].number, found[1].from_fork), (fork, true));
    w.gh.merge(REPO, own).unwrap();
    let left = w.github().open_prs_for(&head).unwrap();
    assert!(left.iter().all(|pr| pr.number != own));
}

#[test]
fn reads_reviews_labels_teams_and_permissions() {
    let w = world();
    let pr = w.gh.open_pr(REPO, "feat/x", "dev", false);
    w.gh.review(REPO, pr, "owner", "approved");
    let github = w.github();
    let reviews = github.reviews(pr).unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].login, "owner");
    assert_eq!(reviews[0].state, "APPROVED");
    assert_eq!(reviews[0].commit_id, w.head);

    assert!(!github.has_label(pr, "preci-override").unwrap());
    for n in 0..110 {
        w.gh.label(REPO, pr, "owner", &format!("l{n}"));
    }
    w.gh.label(REPO, pr, "owner", "preci-override");
    assert!(github.has_label(pr, "preci-override").unwrap());

    w.gh.add_team_member("acme", "web", "owner");
    w.gh.invite_team_member("acme", "web", "invited");
    assert!(github.in_team("acme", "web", "owner").unwrap());
    assert!(!github.in_team("acme", "web", "invited").unwrap());
    assert!(!github.in_team("acme", "web", "guest").unwrap());

    for (level, can) in [
        ("admin", true),
        ("maintain", true),
        ("write", true),
        ("triage", false),
        ("read", false),
        ("none", false),
    ] {
        w.gh.set_permission(REPO, "owner", level);
        assert_eq!(github.can_write("owner").unwrap(), can, "{level}");
    }
}

// ---- writes ----

fn check(sha: &str) -> CheckRun {
    CheckRun {
        sha: sha.into(),
        state: CheckState::InProgress,
        title: "Waiting for a local run".into(),
        summary: "Run `preci verify`.".into(),
        details_url: "http://127.0.0.1:8787/runs/1".into(),
    }
}

#[test]
fn check_run_neutral_is_unrepresentable() {
    let w = world();
    let github = w.github();
    let states = [
        (CheckState::InProgress, "in_progress", None),
        (CheckState::Success, "completed", Some("success")),
        (CheckState::Failure, "completed", Some("failure")),
        (
            CheckState::ActionRequired,
            "completed",
            Some("action_required"),
        ),
    ];
    for (state, status, conclusion) in states {
        // Every state is in the list above; a new one doesn't compile here.
        match state {
            CheckState::InProgress
            | CheckState::Success
            | CheckState::Failure
            | CheckState::ActionRequired => {}
        }
        let run = CheckRun {
            state,
            ..check(&w.head)
        };
        let id = github.put_check_run(None, &run).unwrap();
        let posted = w.gh.check_runs(REPO, &w.head);
        let posted = posted.iter().find(|c| c.id == id).unwrap();
        assert_eq!(posted.name, "preci/verified");
        assert_eq!(posted.status, status);
        assert_eq!(posted.conclusion.as_deref(), conclusion);
        assert_eq!(posted.title, run.title);
        assert_eq!(posted.summary, run.summary);
        assert_eq!(posted.details_url, run.details_url);
    }
}

#[test]
fn check_run_is_updated_in_place() {
    let w = world();
    let github = w.github();
    let mut run = check(&w.head);
    let id = github.put_check_run(None, &run).unwrap();
    run.state = CheckState::Success;
    assert_eq!(github.put_check_run(Some(id), &run).unwrap(), id);
    // A pass that no longer holds must not stay on GitHub.
    run.state = CheckState::InProgress;
    assert_eq!(github.put_check_run(Some(id), &run).unwrap(), id);
    let posted = w.gh.check_runs(REPO, &w.head);
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].conclusion, None);
    // GitHub deletes old check runs.
    let new = github.put_check_run(Some(999_999), &run).unwrap();
    assert_ne!(new, id);
}

#[test]
fn long_summary_is_cut_to_githubs_limit() {
    let w = world();
    let run = CheckRun {
        summary: "é".repeat(70_000),
        ..check(&w.head)
    };
    w.github().put_check_run(None, &run).unwrap();
    let posted = &w.gh.check_runs(REPO, &w.head)[0];
    assert!(posted.summary.len() <= 65_535 && posted.summary.len() > 60_000);
}

#[test]
fn dispatch_starts_a_run_and_reads_it_back() {
    let w = world();
    let github = w.github();
    let legs = json!({"test": [null]});
    let id = github.dispatch("ci.yml", "feat/x", &legs).unwrap();
    let started = &w.gh.dispatched(REPO)[0];
    assert_eq!(started.id, id);
    assert_eq!(started.r#ref, "feat/x");
    let sent: Value = serde_json::from_str(&started.inputs["preci_legs"]).unwrap();
    assert_eq!(sent, legs);

    let run = github.run(id).unwrap();
    assert_eq!((run.id, &run.head_sha), (id, &w.head));
    assert_eq!(run.status, "queued");
    assert_eq!(run.path, ".github/workflows/ci.yml");
    assert_eq!(github.runs_at(&w.head).unwrap(), [run]);
    assert_eq!(github.runs_at(&w.main).unwrap(), []);

    let error = github.dispatch("ci.yml", &w.head, &legs).unwrap_err();
    assert!(matches!(error, GithubError::Refused { status: 422, .. }));
}

#[test]
fn jobs_are_read_across_pages() {
    let w = world();
    let github = w.github();
    let id = github.dispatch("ci.yml", "feat/x", &json!({})).unwrap();
    let names: Vec<String> = (0..130).map(|n| format!("job {n}")).collect();
    let jobs: Vec<(&str, &str, u32)> = names
        .iter()
        .map(|name| (name.as_str(), "success", 61))
        .collect();
    w.gh.finish_run(id, &jobs);
    let read = github.run_jobs(id).unwrap();
    let read_names: Vec<&str> = read.iter().map(|job| job.name.as_str()).collect();
    assert_eq!(read_names, names);
    assert_eq!(read[129].conclusion.as_deref(), Some("success"));
    assert_eq!(read[129].started_at, Some(START - 61));
    assert_eq!(read[129].completed_at, Some(START));
}

// ---- registering the App ----

fn manifest(app: &App) -> Value {
    let request = Request::get("/api/v1/setup/github-app")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", setup_token(app)),
        )
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(app, request);
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn callback(app: &App, code: &str, state: &str) -> (StatusCode, String, Value) {
    let uri = format!("/setup/github-app/callback?code={code}&state={state}");
    send(app, Request::get(uri).body(Body::empty()).unwrap())
}

/// A server whose App isn't registered yet.
fn new_server(gh: &StubGithub) -> App {
    let mut app = test_app();
    app.urls.github = gh.url();
    app.urls.github_api = gh.url();
    gh.set_time(START);
    app
}

/// Submits the manifest as the person's browser would. Returns GitHub's `code`.
fn register(body: &Value) -> String {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .build()
        .into();
    let url = format!(
        "{}?state={}",
        body["register_url"].as_str().unwrap(),
        body["state"].as_str().unwrap()
    );
    let response = agent
        .post(&url)
        .header("user-agent", "browser")
        .send_form([("manifest", body["manifest"].to_string().as_str())])
        .unwrap();
    assert_eq!(response.status().as_u16(), 302);
    let location = response.headers()["location"].to_str().unwrap();
    let code = location.split("code=").nth(1).unwrap();
    code.split('&').next().unwrap().to_string()
}

#[test]
fn manifest_asks_for_exact_permissions() {
    let app = test_app();
    let request = Request::get("/api/v1/setup/github-app")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, request).0, StatusCode::UNAUTHORIZED);

    let body = manifest(&app);
    let manifest = &body["manifest"];
    assert_eq!(
        manifest["default_permissions"],
        json!({"checks": "write", "statuses": "write", "actions": "write", "contents": "read",
               "pull_requests": "read", "metadata": "read", "members": "read"})
    );
    assert_eq!(
        manifest["default_events"],
        json!([
            "pull_request",
            "pull_request_review",
            "push",
            "workflow_run"
        ])
    );
    assert_eq!(manifest["public"], false);
    assert_eq!(
        manifest["hook_attributes"],
        json!({"url": "http://127.0.0.1:8787/webhooks/github", "active": true})
    );
    assert_eq!(
        manifest["redirect_url"],
        "http://127.0.0.1:8787/setup/github-app/callback"
    );
    assert!(manifest["name"].as_str().unwrap().chars().count() <= 34);
    assert_eq!(body["register_url"], "https://github.com/settings/apps/new");
}

#[test]
fn an_org_can_own_the_app() {
    // The App is private, so only its owner can install it.
    let app = test_app();
    let token = setup_token(&app);
    let ask = |org: &str| {
        let request = Request::get(format!("/api/v1/setup/github-app?org={org}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        send(&app, request)
    };
    assert_eq!(
        ask("acme-inc").2["register_url"],
        "https://github.com/organizations/acme-inc/settings/apps/new"
    );
    assert_eq!(ask("a%2F..%2Fb").0, StatusCode::BAD_REQUEST);
}

#[test]
fn manifest_callback_connects_the_app() {
    let w = world();
    let app = new_server(&w.gh);
    let body = manifest(&app);
    let code = register(&body);
    let (status, location, error) = callback(&app, &code, body["state"].as_str().unwrap());
    assert_eq!(status, StatusCode::SEE_OTHER, "{error}");
    assert_eq!(location, "http://127.0.0.1:8787/setup");
    let github = Github::for_repo(&app, REPO).unwrap();
    assert_eq!(github.default_branch().unwrap().sha, w.main);
    let saved = Credentials::load(app.store.as_ref()).unwrap().unwrap();
    assert_eq!(saved.webhook_secret, w.gh.webhook_secret());

    // The state worked once.
    let code = register(&body);
    let (status, ..) = callback(&app, &code, body["state"].as_str().unwrap());
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[test]
fn manifest_callback_wrong_state_rejected() {
    let gh = StubGithub::start();
    let app = new_server(&gh);
    // Before anyone started, and with a state that isn't ours.
    assert_eq!(callback(&app, "c", "").0, StatusCode::BAD_REQUEST);
    let body = manifest(&app);
    let state = body["state"].as_str().unwrap();
    let code = register(&body);
    for wrong in ["", "other", &state[1..]] {
        let (status, _, error) = callback(&app, &code, wrong);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    }
    assert!(Credentials::load(app.store.as_ref()).unwrap().is_none());
    assert!(
        gh.requests()
            .iter()
            .all(|r| !r.path.contains("conversions")),
        "the code isn't used before the state is checked"
    );
    // The state itself isn't readable in the database.
    let rows = app
        .store
        .query(
            "SELECT value FROM settings WHERE value LIKE $1",
            &vals![format!("%{state}%")],
        )
        .unwrap();
    assert!(rows.is_empty());
}

#[test]
fn manifest_callback_expires_and_closes_with_setup() {
    let gh = StubGithub::start();
    let app = new_server(&gh);
    let body = manifest(&app);
    let state = body["state"].as_str().unwrap();
    advance(&app, 3600);
    assert_eq!(callback(&app, "c", state).0, StatusCode::BAD_REQUEST);

    let body = manifest(&app);
    settings::finish_setup(app.store.as_ref()).unwrap();
    let state = body["state"].as_str().unwrap();
    assert_eq!(callback(&app, "c", state).0, StatusCode::BAD_REQUEST);
}

/// The setup link alone started this, and an admin signed in before GitHub came back.
#[test]
fn manifest_callback_of_the_link_alone_ends_when_an_admin_signs_in() {
    let w = world();
    let app = new_server(&w.gh);
    let body = manifest(&app);
    let state = body["state"].as_str().unwrap();
    let code = register(&body);
    admin_cookie(&app);
    let (status, _, error) = callback(&app, &code, state);
    assert_eq!(status, StatusCode::FORBIDDEN, "{error}");
    assert!(Credentials::load(app.store.as_ref()).unwrap().is_none());
}

#[test]
fn refused_code_keeps_the_state_for_another_try() {
    let w = world();
    let app = new_server(&w.gh);
    let body = manifest(&app);
    let state = body["state"].as_str().unwrap();
    assert_eq!(callback(&app, "bogus", state).0, StatusCode::BAD_GATEWAY);
    let code = register(&body);
    assert_eq!(callback(&app, &code, state).0, StatusCode::SEE_OTHER);
}
