//! GitHub Enterprise Server: its address, its API versions, and workflow starts that don't say which
//! run they started.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use preci_server::github::{CheckRun, CheckState, Credentials, Github, GithubError};
use preci_server::testutil::{START, advance, setup_token, test_app};
use preci_server::{App, router, vals};
use preci_stubs::StubGithub;
use serde_json::{Value, json};
use tower::ServiceExt;

const REPO: &str = "acme/app";
/// The login of the stub's App.
const BOT: &str = "preci-stub[bot]";
const OLD: &str = "2022-11-28";
const NEW: &str = "2026-03-10";
const WORKFLOW: &str = "on:\n  workflow_dispatch:\n    inputs:\n      preci_legs: {type: string}\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps: [{run: npm test}]\n";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=dev", "-c", "user.email=dev@acme.test"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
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

/// A server whose App is installed on a repo with the branches `main` and `feat/x`.
struct World {
    app: App,
    gh: StubGithub,
    /// The newest commit of `feat/x`.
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

fn world(gh: StubGithub) -> World {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(work.join(".github/workflows")).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    for name in ["ci.yml", "other.yml"] {
        std::fs::write(work.join(".github/workflows").join(name), WORKFLOW).unwrap();
    }
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "one"]);
    git(&work, &["checkout", "-qb", "feat/x"]);
    git(&work, &["commit", "-qm", "two", "--allow-empty"]);
    let head = git(&work, &["rev-parse", "HEAD"]);
    git(dir.path(), &["clone", "-q", "--bare", "work", "app.git"]);
    let bare = dir.path().join("app.git");
    git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    gh.set_time(START);
    gh.add_repo(REPO, &bare);
    let mut app = test_app();
    app.urls.github_api = gh.api_url();
    app.urls.github = gh.url();
    credentials(&gh).save(app.store.as_ref()).unwrap();
    World {
        app,
        gh,
        head,
        _dir: dir,
    }
}

fn ghes(release: &str) -> World {
    world(StubGithub::start_enterprise(release))
}

impl World {
    fn github(&self) -> Github {
        Github::for_repo(&self.app, REPO).unwrap()
    }

    fn dispatch(&self) -> Result<u64, GithubError> {
        self.github()
            .dispatch("ci.yml", "feat/x", &json!({"test": []}))
    }

    fn count(&self, path_end: &str) -> usize {
        let requests = self.gh.requests();
        requests
            .iter()
            .filter(|r| r.path.ends_with(path_end))
            .count()
    }

    /// A row of `hosted_runs` for the newest commit of `feat/x`.
    fn row(&self, key: &str, workflow: &str, sha: &str, run_id: Option<u64>) {
        let sql = "INSERT INTO hosted_runs (dispatch_key, repo, sha, workflow, legs, why, run_id, created_at) \
                   VALUES ($1, $2, $3, $4, '[]', 'uncovered', $5, $6)";
        let run_id = run_id.map(|id| i64::try_from(id).unwrap());
        self.app
            .store
            .exec(sql, &vals![key, REPO, sha, workflow, run_id, START])
            .unwrap();
    }

    /// Dispatches while new runs stay hidden, calls `meanwhile` once GitHub has the request, and then
    /// shows them all.
    fn dispatch_slowly(&self, meanwhile: impl FnOnce()) -> Result<u64, GithubError> {
        self.gh.hide_new_runs(true);
        std::thread::scope(|scope| {
            let call = scope.spawn(|| self.dispatch());
            while self.count("/dispatches") == 0 && !call.is_finished() {
                std::thread::sleep(Duration::from_millis(5));
            }
            meanwhile();
            self.gh.hide_new_runs(false);
            call.join().unwrap()
        })
    }
}

// ---- API versions ----

/// The `X-GitHub-Api-Version` of every request except `GET /versions`.
fn versions_sent(gh: &StubGithub) -> Vec<Option<String>> {
    let mut sent: Vec<_> = gh
        .requests()
        .into_iter()
        .filter(|r| !r.path.ends_with("/versions"))
        .map(|r| r.api_version)
        .collect();
    sent.dedup();
    sent
}

#[test]
fn github_com_uses_the_newest_version() {
    let w = world(StubGithub::start());
    w.github().default_branch().unwrap();
    assert_eq!(versions_sent(&w.gh), [Some(NEW.to_string())]);
    assert_eq!(w.count("/versions"), 0);
}

#[test]
fn older_api_version_is_used() {
    let w = ghes("3.19");
    w.github().default_branch().unwrap();
    w.github().open_prs().unwrap();
    assert_eq!(versions_sent(&w.gh), [Some(OLD.to_string())]);
    assert_eq!(w.count("/api/v3/versions"), 1);
}

#[test]
fn newer_enterprise_server_uses_the_newest_version() {
    let w = ghes("3.22");
    w.dispatch().unwrap();
    assert_eq!(versions_sent(&w.gh), [Some(NEW.to_string())]);
}

#[test]
fn version_is_asked_again_after_an_upgrade() {
    let w = ghes("3.19");
    w.github().default_branch().unwrap();
    w.gh.set_api_versions(&[NEW]);
    advance(&w.app, 3600);
    w.gh.set_time(w.app.clock.now());
    w.github().default_branch().unwrap();
    assert_eq!(w.count("/api/v3/versions"), 2);
}

/// Another server may talk to another GitHub at the same address: in tests, a new stub that got the
/// port of a dropped one.
#[test]
fn a_server_uses_only_the_version_it_asked_for() {
    let w = ghes("3.19");
    w.github().default_branch().unwrap();
    let mut other = test_app();
    other.urls.github_api = w.gh.api_url();
    credentials(&w.gh).save(other.store.as_ref()).unwrap();
    Github::for_repo(&other, REPO).unwrap();
    assert_eq!(w.count("/api/v3/versions"), 2);
}

/// GitHub's docs list `GET /versions` for github.com only, and private mode wants a login for it.
#[test]
fn hidden_version_list_means_the_oldest_version() {
    for status in [401, 404] {
        let w = ghes("3.22");
        w.gh.fail_next("/versions", status);
        w.github().default_branch().unwrap();
        assert_eq!(versions_sent(&w.gh), [Some(OLD.to_string())], "{status}");
    }
}

#[test]
fn unreachable_version_list_is_asked_again() {
    let w = ghes("3.22");
    w.gh.fail_next("/versions", 502);
    let error = Github::for_repo(&w.app, REPO).err().unwrap();
    assert_eq!(error, GithubError::Unavailable);
    w.github().default_branch().unwrap();
    assert_eq!(versions_sent(&w.gh), [Some(NEW.to_string())]);
}

#[test]
fn no_shared_version_says_what_to_do() {
    let w = ghes("3.22");
    w.gh.set_api_versions(&["2031-01-01"]);
    let error = Github::for_repo(&w.app, REPO).err().unwrap();
    assert!(matches!(error, GithubError::Other(_)), "{error:?}");
    let text = error.to_string();
    for part in ["2031-01-01", NEW, OLD, "PRECI_GITHUB_API_URL"] {
        assert!(text.contains(part), "no {part}: {text}");
    }
}

// ---- addresses ----

#[test]
fn base_path_is_kept() {
    let w = ghes("3.19");
    let github = w.github();
    // More than a page, so that the second is read from the `Link` header.
    for _ in 0..130 {
        w.gh.start_run(REPO, "ci.yml", "feat/x", "dev", "push");
    }
    assert_eq!(github.runs_at(&w.head).unwrap().len(), 130);
    let requests = w.gh.requests();
    let outside: Vec<&str> = requests
        .iter()
        .map(|r| r.path.as_str())
        .filter(|path| !path.starts_with("/api/v3/"))
        .collect();
    assert!(outside.is_empty(), "{outside:?}");
    assert_eq!(w.count("/api/v3/repos/acme/app/actions/runs"), 2);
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

#[test]
fn manifest_goes_to_the_enterprise_host() {
    let gh = StubGithub::start_enterprise("3.19");
    gh.set_time(START);
    let mut app = test_app();
    app.urls.github = gh.url();
    app.urls.github_api = gh.api_url();
    let request = Request::get("/api/v1/setup/github-app?org=acme")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", setup_token(&app)),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&app, request);
    assert_eq!(status, StatusCode::OK, "{body}");
    let register = body["register_url"].as_str().unwrap();
    assert_eq!(
        register,
        format!("{}/organizations/acme/settings/apps/new", gh.url())
    );

    // The browser posts the manifest there and comes back with a code.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .max_redirects_will_error(false)
        .build()
        .into();
    let state = body["state"].as_str().unwrap();
    let response = agent
        .post(format!("{register}?state={state}"))
        .header("user-agent", "browser")
        .send_form([("manifest", body["manifest"].to_string().as_str())])
        .unwrap();
    let location = response.headers()["location"].to_str().unwrap();
    let back = location.strip_prefix(app.urls.public.as_str()).unwrap();
    let (status, body) = send(&app, Request::get(back).body(Body::empty()).unwrap());
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let exchanged = gh
        .requests()
        .iter()
        .filter(|r| r.path.starts_with("/api/v3/app-manifests/"))
        .count();
    assert_eq!(exchanged, 1);
    let saved = Credentials::load(app.store.as_ref()).unwrap().unwrap();
    assert_eq!(saved.webhook_secret, gh.webhook_secret());
}

#[test]
fn check_run_flow_works_on_both() {
    for release in ["3.19", "3.22"] {
        let w = ghes(release);
        let github = w.github();
        let mut run = CheckRun {
            sha: w.head.clone(),
            state: CheckState::InProgress,
            title: "Waiting".into(),
            summary: "Waiting for a result.".into(),
            details_url: "https://preci.acme.test/x".into(),
        };
        let id = github.put_check_run(None, &run).unwrap();
        run.state = CheckState::Success;
        assert_eq!(github.put_check_run(Some(id), &run).unwrap(), id);
        let posted = w.gh.check_runs(REPO, &w.head);
        assert_eq!(posted.len(), 1, "{release}");
        assert_eq!(posted[0].conclusion.as_deref(), Some("success"));
    }
}

// ---- starting a workflow ----

#[test]
fn dispatch_without_run_id_is_matched() {
    let w = ghes("3.19");
    // Each of these differs from our run in one way.
    w.gh.start_run(REPO, "ci.yml", "feat/x", BOT, "workflow_dispatch");
    let id = w
        .dispatch_slowly(|| {
            w.gh.start_run(REPO, "other.yml", "feat/x", BOT, "workflow_dispatch");
            w.gh.start_run(REPO, "ci.yml", "main", BOT, "workflow_dispatch");
            w.gh.start_run(REPO, "ci.yml", "feat/x", BOT, "push");
            w.gh.start_run(REPO, "ci.yml", "feat/x", "dev", "workflow_dispatch");
        })
        .unwrap();
    let started = w.gh.dispatched(REPO);
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].id, id);
    assert_eq!(w.github().run(id).unwrap().head_sha, w.head);
}

#[test]
fn two_dispatches_are_not_mixed_up() {
    let w = ghes("3.19");
    let first = w.dispatch().unwrap();
    let second = w.dispatch().unwrap();
    let ids: Vec<u64> = w.gh.dispatched(REPO).iter().map(|run| run.id).collect();
    assert_eq!(ids, [first, second]);
}

#[test]
fn of_two_fitting_runs_neither_is_taken() {
    let w = ghes("3.19");
    let error = w
        .dispatch_slowly(|| {
            w.gh.start_run(REPO, "ci.yml", "feat/x", BOT, "workflow_dispatch");
        })
        .unwrap_err();
    assert!(
        matches!(error, GithubError::Unrecognised { .. }),
        "{error:?}"
    );
}

#[test]
fn run_of_another_row_is_left_out() {
    let w = ghes("3.19");
    let id = w
        .dispatch_slowly(|| {
            let other =
                w.gh.start_run(REPO, "ci.yml", "feat/x", BOT, "workflow_dispatch");
            w.row("other", "ci.yml", &w.head, Some(other));
        })
        .unwrap();
    assert_eq!(w.gh.dispatched(REPO)[0].id, id);
}

/// A run made before the call, by GitHub's clock, but listed only later.
#[test]
fn older_run_is_left_out() {
    let w = ghes("3.19");
    w.gh.hide_new_runs(true);
    w.gh.set_time(START - 10);
    w.gh.start_run(REPO, "ci.yml", "feat/x", BOT, "workflow_dispatch");
    w.gh.set_time(START);
    let id = w.dispatch_slowly(|| {}).unwrap();
    assert_eq!(w.gh.dispatched(REPO)[0].id, id);
}

/// The run of an earlier start may still appear, and nothing would tell it from the new one.
#[test]
fn nothing_starts_while_another_start_is_unanswered() {
    let w = ghes("3.19");
    w.row("ours", "ci.yml", &w.head, None);
    w.row("other workflow", "other.yml", &w.head, None);
    w.row("other commit", "ci.yml", &"0".repeat(40), None);
    w.dispatch().unwrap();
    w.row("unanswered", "ci.yml", &w.head, None);
    let error = w.dispatch().unwrap_err();
    assert!(
        matches!(error, GithubError::NotStartedYet { until, .. } if until == START + 60),
        "{error:?}"
    );
    assert_eq!(w.count("/dispatches"), 1);
}

#[test]
fn persons_run_is_never_matched() {
    let w = ghes("3.19");
    let error = w
        .dispatch_slowly(|| {
            // Ours moved to another commit, so only the person's run is left at this one.
            let ours = w.gh.dispatched(REPO)[0].id;
            w.gh.set_run_head(ours, &"0".repeat(40));
            w.gh.start_run(REPO, "ci.yml", "feat/x", "dev", "workflow_dispatch");
            advance(&w.app, 60);
        })
        .unwrap_err();
    let text = error.to_string();
    let GithubError::Unrecognised { actors, .. } = error else {
        panic!("{error:?}");
    };
    // Named, so that an admin can see a wrong login. The server logs the text.
    assert_eq!(actors, ["dev"]);
    assert!(
        text.contains("started by dev, and only those of preci-stub[bot] count"),
        "{text}"
    );
}

#[test]
fn run_that_never_appears_is_an_error() {
    let w = ghes("3.19");
    w.gh.hide_new_runs(true);
    let error = std::thread::scope(|scope| {
        let call = scope.spawn(|| w.dispatch());
        while w.count("/dispatches") == 0 && !call.is_finished() {
            std::thread::sleep(Duration::from_millis(5));
        }
        // One failed look doesn't end the wait, and never reads as "nothing was started".
        w.gh.fail_next("/actions/runs", 502);
        advance(&w.app, 59);
        std::thread::sleep(Duration::from_secs(5));
        assert!(!call.is_finished(), "gave up before a minute had passed");
        advance(&w.app, 1);
        call.join().unwrap()
    })
    .unwrap_err();
    assert!(
        matches!(error, GithubError::Unrecognised { .. }),
        "{error:?}"
    );
    assert_eq!(w.count("/dispatches"), 1);
}

/// These three would make the caller start the workflow a second time.
#[test]
fn failure_after_the_start_never_reads_as_not_started() {
    for status in [403, 404, 429] {
        let w = ghes("3.19");
        let error = w
            .dispatch_slowly(|| w.gh.fail_next("/actions/runs", status))
            .unwrap_err();
        assert!(
            matches!(error, GithubError::Unrecognised { .. }),
            "{status}: {error:?}"
        );
    }
}

#[test]
fn missing_branch_is_refused_like_on_github_com() {
    for w in [ghes("3.19"), ghes("3.22")] {
        let error = w
            .github()
            .dispatch("ci.yml", "gone", &json!({}))
            .unwrap_err();
        assert!(
            matches!(error, GithubError::Refused { status: 422, .. }),
            "{error:?}"
        );
    }
}

#[path = "review_e/ghes.rs"]
mod review_e;
