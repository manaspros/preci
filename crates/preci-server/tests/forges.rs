//! The same decisions on GitHub, GitLab and Bitbucket, and no result that crosses from one to
//! another.

mod forge_contract;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use forge_contract::{BRANCH, Dispatched, Fixture, ForgeWorld, Posted, forge_contract, git};
use hmac::{Hmac, KeyInit, Mac};
use preci_attest::bundle::{BUNDLE_SCHEMA, BundlePayload, sign_bundle};
use preci_attest::keys::SecretKey;
use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, Platform, RunPredicate, RunResult, sign_run,
};
use preci_core::config::{Os, parse_config};
use preci_core::policy::{PolicySet, effective};
use preci_core::repo_name::RepoName;
use preci_core::report::{Compliance, GuardFlag, GuardRule};
use preci_server::app::PullRequest;
use preci_server::evaluate::{evaluate, sweep};
use preci_server::forge::{self, ForgeError, Kind, gitlab};
use preci_server::github::{self, Credentials};
use preci_server::jobs::{Job, Jobs};
use preci_server::overrides::{self, Answer, OverrideSource};
use preci_server::testutil::{START, advance, device_session, test_app};
use preci_server::{App, router, settings, vals};
use preci_stubs::StubGithub;
use preci_stubs::bitbucket::StubBitbucket;
use preci_stubs::gitlab::StubGitlab;
use serde_json::{Value, json};
use sha2::Sha256;
use tower::ServiceExt;

/// The same on every forge, on purpose.
const SLUG: &str = "acme/app";
const LABEL: &str = "preci-override";
const DAY: i64 = 24 * 3600;
const KINDS: [Kind; 3] = [Kind::Github, Kind::Gitlab, Kind::Bitbucket];

const ACTIONS: &str = "on:\n  workflow_dispatch:\n    inputs:\n      preci_legs: {type: string}\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps: [{run: npm test}]\n";
const PIPELINE: &str = "test:\n  script: [npm test]\n";
const PIPELINES: &str =
    "pipelines:\n  custom:\n    preci:\n      - step: { name: test, script: [npm test] }\n";

// ---- the world ----

/// The CI file of a forge, as in a hosted id.
fn ci_file(kind: Kind) -> &'static str {
    match kind {
        Kind::Github => "ci.yml",
        Kind::Gitlab => ".gitlab-ci.yml",
        Kind::Bitbucket => "bitbucket-pipelines.yml",
    }
}

fn ci_path(kind: Kind) -> &'static str {
    match kind {
        Kind::Github => ".github/workflows/ci.yml",
        other => ci_file(other),
    }
}

/// `test` stands in for the one hosted job.
fn org_yml(kind: Kind) -> String {
    format!(
        "name: acme\nstage: enforce\nspot_check_percent: 0\nallow: [[npm]]\nchecks:\n  test: {{ run: [npm, test], replaces: [{0}/test] }}\nhosted:\n  - {{ id: {0}/test, name: test, os: linux }}\n",
        ci_file(kind)
    )
}

struct Template {
    dir: tempfile::TempDir,
    key: SecretKey,
    preci_yml: String,
    main: String,
    head: String,
}

/// One repo that works on every forge. Made once, because git is slow on Windows.
fn template() -> &'static Template {
    static TEMPLATE: OnceLock<Template> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let key = SecretKey::generate();
        let preci_yml = format!(
            "version: 1\norg: {{ server: \"https://preci.acme.test\", bundle_keys: [\"{}\"] }}\n",
            key.public()
        );
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        for (path, text) in [
            (".preci.yml", preci_yml.as_str()),
            (ci_path(Kind::Github), ACTIONS),
            (ci_path(Kind::Gitlab), PIPELINE),
            (ci_path(Kind::Bitbucket), PIPELINES),
            ("CODEOWNERS", "* @owner\n"),
            (".bitbucket/CODEOWNERS", "* @owner\n"),
        ] {
            write(&work, path, text);
        }
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", "one"]);
        let main = git(&work, &["rev-parse", "HEAD"]);
        git(dir.path(), &["clone", "-q", "--bare", "work", "app.git"]);
        git(&work, &["remote", "add", "origin", "../app.git"]);
        git(&work, &["checkout", "-qb", BRANCH]);
        write(&work, "a.txt", "two");
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", "two"]);
        git(&work, &["push", "-q", "origin", "HEAD"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        Template {
            dir,
            key,
            preci_yml,
            main,
            head,
        }
    })
}

fn write(work: &Path, path: &str, text: &str) {
    let path = work.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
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

enum Stub {
    Github(StubGithub),
    Gitlab(StubGitlab),
    Bitbucket(StubBitbucket),
}

/// `acme/app` on one forge.
struct Place {
    kind: Kind,
    stub: Stub,
    /// The full name, with the host.
    repo: String,
}

fn save_app(app: &App, gh: &StubGithub) {
    let credentials = Credentials {
        app_id: gh.app_id(),
        client_id: gh.client_id().into(),
        slug: "preci-stub".into(),
        private_key: gh.private_key_pem().into(),
        webhook_secret: gh.webhook_secret().into(),
    };
    credentials.save(app.store.as_ref()).unwrap();
}

/// Connects a new stub that has the repo in `bare`.
fn connect(app: &mut App, kind: Kind, bare: &Path) -> Place {
    let (stub, repo) = match kind {
        Kind::Github => {
            let gh = StubGithub::start();
            gh.set_time(app.clock.now());
            gh.add_repo(SLUG, bare);
            app.urls.github_api = gh.url();
            app.urls.github = gh.url();
            save_app(app, &gh);
            gh.set_permission(SLUG, "owner", "write");
            gh.set_permission(SLUG, "alice", "write");
            (Stub::Github(gh), format!("github.com/{SLUG}"))
        }
        Kind::Gitlab => {
            let gl = StubGitlab::start();
            gl.set_time(app.clock.now());
            gl.add_repo(SLUG, bare);
            let body = json!({"url": gl.url(), "token": gl.token(),
                              "signing_token": gl.signing_token()});
            gitlab::connect(app, serde_json::from_value(body).unwrap()).unwrap();
            gl.add_developer(SLUG, "owner");
            gl.add_developer(SLUG, "alice");
            (Stub::Gitlab(gl), format!("127.0.0.1/{SLUG}"))
        }
        Kind::Bitbucket => {
            let bb = StubBitbucket::start();
            bb.add_repo(SLUG, bare);
            bb.advance(app.clock.now() - START);
            let store = app.store.as_ref();
            settings::set(store, "bitbucket_api_url", &bb.api_url()).unwrap();
            settings::set(store, "bitbucket_workspace", "acme").unwrap();
            settings::set(store, "bitbucket_token", bb.token()).unwrap();
            settings::set(store, "bitbucket_webhook_secret", bb.webhook_secret()).unwrap();
            bb.set_permission("owner", "write");
            bb.set_permission("alice", "write");
            (Stub::Bitbucket(bb), format!("bitbucket.org/{SLUG}"))
        }
    };
    Place { kind, stub, repo }
}

/// `preci/verified` on a commit.
#[derive(Debug)]
struct Shown {
    state: Posted,
    /// All that people see on the forge.
    text: String,
}

impl Place {
    fn open_pr(&self, author: &str) -> u64 {
        match &self.stub {
            Stub::Github(gh) => gh.open_pr(SLUG, BRANCH, author, false),
            Stub::Gitlab(gl) => gl.open_pr(SLUG, BRANCH, author, false),
            Stub::Bitbucket(bb) => bb.open_pr(SLUG, BRANCH, author, false),
        }
    }

    fn sync(&self) {
        match &self.stub {
            Stub::Github(gh) => gh.sync(SLUG),
            Stub::Gitlab(gl) => gl.sync(SLUG),
            Stub::Bitbucket(bb) => bb.sync(SLUG),
        }
    }

    fn approve(&self, login: &str) {
        match &self.stub {
            Stub::Github(gh) => gh.review(SLUG, 1, login, "APPROVED"),
            Stub::Gitlab(gl) => gl.review(SLUG, 1, login, "APPROVED"),
            Stub::Bitbucket(bb) => bb.review(SLUG, 1, login, true),
        }
    }

    fn shown(&self, sha: &str) -> Option<Shown> {
        match &self.stub {
            Stub::Github(gh) => {
                let run = gh.check_runs(SLUG, sha).pop()?;
                let state = match run.conclusion.as_deref() {
                    None => Posted::Running,
                    Some("success") => Posted::Passed,
                    Some("failure" | "action_required") => Posted::Failed,
                    Some(other) => panic!("a conclusion we never post: {other}"),
                };
                let text = format!("{}\n{}", run.title, run.summary);
                Some(Shown { state, text })
            }
            Stub::Gitlab(gl) => {
                let status = gl.statuses(sha, "preci/verified").pop()?;
                let state = match status.state.as_str() {
                    "running" => Posted::Running,
                    "success" => Posted::Passed,
                    "failed" => Posted::Failed,
                    other => panic!("a state we never post: {other}"),
                };
                let text = status.description;
                Some(Shown { state, text })
            }
            Stub::Bitbucket(bb) => {
                let status = bb.statuses(SLUG, sha).pop()?;
                let state = match status.state.as_str() {
                    "INPROGRESS" => Posted::Running,
                    "SUCCESSFUL" => Posted::Passed,
                    "FAILED" => Posted::Failed,
                    other => panic!("a state we never post: {other}"),
                };
                let text = status.description;
                Some(Shown { state, text })
            }
        }
    }

    /// The ids of the runs that the server started.
    fn dispatched(&self) -> Vec<u64> {
        match &self.stub {
            Stub::Github(gh) => gh.dispatched(SLUG).iter().map(|run| run.id).collect(),
            Stub::Gitlab(gl) => gl.dispatched(SLUG).iter().map(|run| run.id).collect(),
            Stub::Bitbucket(bb) => bb.pipelines().iter().map(|run| run.build_number).collect(),
        }
    }

    /// Ends a run whose job `test` came out as `how`, in GitHub's words.
    fn finish(&self, id: u64, how: &str) {
        let word = |words: [&'static str; 4]| match how {
            "success" => words[0],
            "failure" => words[1],
            "skipped" => words[2],
            "cancelled" => words[3],
            other => panic!("{other}"),
        };
        match &self.stub {
            Stub::Github(gh) => gh.finish_run(id, &[("test", how, 60)]),
            Stub::Gitlab(gl) => {
                let how = word(["success", "failed", "skipped", "canceled"]);
                gl.finish_run(id, &[("test", how, 60)]);
            }
            Stub::Bitbucket(bb) => {
                let how = word(["SUCCESSFUL", "FAILED", "NOT_RUN", "STOPPED"]);
                bb.finish_pipeline(id, &[("test", how)]);
            }
        }
    }

    fn requests(&self) -> usize {
        match &self.stub {
            Stub::Github(gh) => gh.requests().len(),
            Stub::Gitlab(gl) => gl.requests().len(),
            Stub::Bitbucket(bb) => bb.requests().len(),
        }
    }

    fn pass_time(&self, seconds: i64, now: i64) {
        match &self.stub {
            Stub::Github(gh) => gh.set_time(now),
            Stub::Gitlab(gl) => gl.set_time(now),
            Stub::Bitbucket(bb) => bb.advance(seconds),
        }
    }
}

struct World {
    app: App,
    place: Place,
    work: PathBuf,
    head: String,
    device: Device,
    _dir: tempfile::TempDir,
}

struct Device {
    key: SecretKey,
    id: String,
    token: String,
}

fn device(app: &App) -> Device {
    let (key, token) = device_session(app);
    let rows = app.store.query(
        "SELECT id FROM devices WHERE public_key = $1",
        &vals![key.public().to_string()],
    );
    let id = rows.unwrap()[0].text("id").unwrap().to_string();
    Device { key, id, token }
}

/// An enforced policy, and PR 1 by `alice` on `acme/app`.
fn world(kind: Kind) -> World {
    world_with(kind, |_| org_files(&org_yml(kind)))
}

fn org_files(org_yml: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("org.yml".to_string(), org_yml.to_string())])
}

/// `policy` gets the full name of the repo.
fn world_with(kind: Kind, policy: impl FnOnce(&str) -> BTreeMap<String, String>) -> World {
    let template = template();
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template.dir.path(), dir.path());
    let mut app = test_app();
    let place = connect(&mut app, kind, &dir.path().join("app.git"));
    publish(&app, policy(&place.repo));
    let world = World {
        device: device(&app),
        app,
        place,
        work: dir.path().join("work"),
        head: template.head.clone(),
        _dir: dir,
    };
    assert_eq!(world.place.open_pr("alice"), 1);
    world
}

fn publish(app: &App, files: BTreeMap<String, String>) {
    let (now, key) = (app.clock.now(), &template().key);
    let payload = BundlePayload {
        schema: BUNDLE_SCHEMA,
        org: "acme".into(),
        server: None,
        version: 7,
        issued_at: now,
        expires_at: now + 30 * DAY,
        source_commit: "2".repeat(40),
        files,
    };
    let public = key.public().to_string();
    app.store
        .exec(
            "INSERT INTO bundle_keys (public_key, created_at) VALUES ($1, $2)",
            &vals![&public, now],
        )
        .unwrap();
    app.store
        .exec(
            "INSERT INTO bundles (version, envelope, public_key, source_commit, issued_at, \
             expires_at, published_at) VALUES (7, $1, $2, $3, $4, $5, $4)",
            &vals![
                serde_json::to_string(&sign_bundle(&payload, key)).unwrap(),
                &public,
                "2".repeat(40),
                now,
                now + 30 * DAY
            ],
        )
        .unwrap();
}

/// A passing Linux run with this tree.
fn passing(repo: &str, org_yml: &str, device: &Device, tree: String) -> RunPredicate {
    passing_under(&org_files(org_yml), repo, device, tree)
}

fn passing_under(
    files: &BTreeMap<String, String>,
    repo: &str,
    device: &Device,
    tree: String,
) -> RunPredicate {
    let set = PolicySet::from_files(files).unwrap();
    let base = parse_config(&template().preci_yml).unwrap();
    let policy = effective(&set, &RepoName::parse(repo).unwrap(), &base).unwrap();
    RunPredicate {
        nonce: String::new(),
        device_id: device.id.clone(),
        base_commit: template().main.clone(),
        tree,
        config_hash: policy.hash(),
        config_format: CONFIG_FORMAT,
        bundle_version: 7,
        compliance: Compliance::Compliant,
        result: RunResult::Passed,
        checks: vec![CheckOutcome {
            name: "test".into(),
            status: Outcome::Passed,
            required: true,
            duration_ms: 5,
            eval: None,
            quarantined: vec![],
            toolchain: None,
        }],
        guard: vec![],
        platform: Platform {
            os: Os::Linux,
            arch: "x86_64".into(),
            toolchain: BTreeMap::new(),
        },
        agent: None,
        preci_version: "0.2.0".into(),
        started_at: START,
        finished_at: START,
        host_runs: vec![],
    }
}

/// Stores a signed result for `sha` as intake does. `signed` is the commit that the device signed.
fn store_result(app: &App, repo: &str, sha: &str, signed: &str, device: &Device, r: &RunPredicate) {
    let rows = app
        .store
        .query("SELECT COUNT(*) AS n FROM attestations", &[]);
    let run = RunPredicate {
        nonce: format!("{:064x}", rows.unwrap()[0].int("n").unwrap()),
        ..r.clone()
    };
    let envelope = sign_run(repo, signed, &run, &device.key);
    app.store
        .exec(
            "INSERT INTO attestations (repo, sha, device_id, nonce, bundle_version, compliance, \
             result, envelope, digest, received_at) VALUES ($1, $2, $3, $4, 7, 'x', 'x', $5, '', $6)",
            &vals![
                repo,
                sha,
                &device.id,
                &run.nonce,
                serde_json::to_string(&envelope).unwrap(),
                app.clock.now()
            ],
        )
        .unwrap();
}

fn waiting(app: &App) -> Vec<Job> {
    let rows = app.store.query(
        "SELECT job FROM jobs WHERE state = 'pending' ORDER BY id",
        &[],
    );
    rows.unwrap()
        .iter()
        .map(|row| serde_json::from_str(row.text("job").unwrap()).unwrap())
        .collect()
}

impl World {
    fn run(&self) -> RunPredicate {
        let tree = git(
            &self.work,
            &["rev-parse", &format!("{}^{{tree}}", self.head)],
        );
        passing(
            &self.place.repo,
            &org_yml(self.place.kind),
            &self.device,
            tree,
        )
    }

    fn submit(&self, run: &RunPredicate) {
        let (repo, head) = (&self.place.repo, &self.head);
        store_result(&self.app, repo, head, head, &self.device, run);
    }

    fn evaluate(&self) -> Shown {
        evaluate(&self.app, &self.place.repo, &self.head).unwrap();
        self.place.shown(&self.head).expect("a check on the head")
    }

    fn state(&self) -> Posted {
        self.evaluate().state
    }

    fn pass_time(&self, seconds: i64) {
        advance(&self.app, seconds);
        self.place.pass_time(seconds, self.app.clock.now());
    }

    /// Commits these files on `branch` and makes the forge notice.
    fn commit(&mut self, branch: &str, files: &[(&str, &str)]) {
        git(&self.work, &["checkout", "-q", branch]);
        for (path, text) in files {
            write(&self.work, path, text);
        }
        git(&self.work, &["add", "."]);
        git(&self.work, &["commit", "-qm", "change"]);
        git(&self.work, &["push", "-q", "-f", "origin", "HEAD"]);
        self.place.sync();
        self.head = git(&self.work, &["rev-parse", BRANCH]);
    }

    /// Like [`World::commit`] on `main`, with the PR's branch on top of it.
    fn commit_below(&mut self, files: &[(&str, &str)]) {
        self.commit("main", files);
        git(&self.work, &["checkout", "-q", BRANCH]);
        git(&self.work, &["rebase", "-q", "main"]);
        git(&self.work, &["push", "-q", "-f", "origin", "HEAD"]);
        self.place.sync();
        self.head = git(&self.work, &["rev-parse", BRANCH]);
    }

    fn detail(&self) -> String {
        let rows = self.app.store.query(
            "SELECT decision_detail FROM heads WHERE repo = $1 AND sha = $2",
            &vals![&self.place.repo, &self.head],
        );
        rows.unwrap()[0].text("decision_detail").unwrap().into()
    }

    fn pull(&self) -> PullRequest {
        PullRequest {
            number: 1,
            author: "alice".into(),
            head_sha: self.head.clone(),
            head_ref: BRANCH.into(),
            base_ref: "main".into(),
            from_fork: false,
            fork_hidden: false,
        }
    }

    fn check(&self, files: &[&str]) -> Answer {
        let files: Vec<String> = files.iter().map(ToString::to_string).collect();
        overrides::check(&self.app, &self.place.repo, &self.pull(), &files).unwrap()
    }

    fn overridden_by(&self, file: &str) -> Vec<(String, OverrideSource)> {
        match self.check(&[file]) {
            Answer::Active(by) => by.into_iter().map(|one| (one.login, one.source)).collect(),
            Answer::Missing(_) | Answer::NoOwners(_) => Vec::new(),
        }
    }

    fn missing(&self, file: &str) -> String {
        match self.check(&[file]) {
            Answer::Missing(why) | Answer::NoOwners(why) => why,
            Answer::Active(by) => panic!("overridden by {by:?}"),
        }
    }
}

fn send(app: &App, request: Request<Body>) -> (StatusCode, Value) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let response = router(app.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    })
}

fn post(app: &App, device: &Device, path: &str, body: &Value) -> (StatusCode, Value) {
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", device.token))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, request)
}

fn ask_nonce(app: &App, device: &Device, repo: &str) -> (StatusCode, Value) {
    let body = json!({"repo": repo, "commit": "1".repeat(40)});
    post(app, device, "/api/v1/nonces", &body)
}

#[path = "forges/claims.rs"]
mod claims;
#[path = "forges/rules.rs"]
mod rules;

fn guard_flag() -> GuardFlag {
    GuardFlag {
        rule: GuardRule::SkipMarkerAdded,
        file: Some("a.test.ts".into()),
        line: None,
        message: "a skipped test".into(),
    }
}

// ---- the contract, on GitHub ----

struct Github {
    app: App,
    gh: StubGithub,
    repo: Fixture,
    _live: tokio::runtime::Runtime,
}

impl ForgeWorld for Github {
    fn fixture(&self) -> &Fixture {
        &self.repo
    }

    fn workflow(&self) -> &str {
        "ci.yml"
    }

    fn open_pr(&self, branch: &str, author: &str, from_fork: bool) -> u64 {
        self.gh
            .require_check(SLUG, github::CHECK_NAME, self.gh.app_id());
        self.gh.open_pr(SLUG, branch, author, from_fork)
    }

    fn pushed(&self) {
        self.gh.sync(SLUG);
    }

    fn review(&self, pr: u64, login: &str, approve: bool) {
        let state = if approve {
            "APPROVED"
        } else {
            "CHANGES_REQUESTED"
        };
        self.gh.review(SLUG, pr, login, state);
    }

    fn label(&self, pr: u64, login: &str, label: &str) {
        self.gh.label(SLUG, pr, login, label);
        self.app.jobs.run_due(&self.app).unwrap();
    }

    fn unlabel(&self, pr: u64, login: &str, label: &str) {
        self.gh.unlabel(SLUG, pr, login, label);
        self.app.jobs.run_due(&self.app).unwrap();
    }

    fn add_writer(&self, login: &str) {
        self.gh.set_permission(SLUG, login, "write");
    }

    fn add_reader(&self, login: &str) {
        self.gh.set_permission(SLUG, login, "read");
    }

    fn add_to_team(&self, org: &str, team: &str, login: &str) {
        self.gh.add_team_member(org, team, login);
    }

    fn pass_time(&self, seconds: i64) {
        advance(&self.app, seconds);
        self.gh.set_time(self.app.clock.now());
    }

    fn posted(&self, sha: &str) -> Option<Posted> {
        let run = self.gh.check_runs(SLUG, sha).pop()?;
        Some(match run.conclusion.as_deref() {
            None => Posted::Running,
            Some("success") => Posted::Passed,
            Some(_) => Posted::Failed,
        })
    }

    fn mergeable(&self, pr: u64) -> Option<bool> {
        Some(self.gh.mergeable(SLUG, pr).is_ok())
    }

    fn dispatched(&self) -> Vec<Dispatched> {
        let runs = self.gh.dispatched(SLUG).into_iter();
        runs.map(|run| Dispatched {
            id: run.id,
            branch: run.r#ref.trim_start_matches("refs/heads/").into(),
            legs: serde_json::from_str(&run.inputs["preci_legs"]).unwrap(),
        })
        .collect()
    }

    fn finish_run(&self, id: u64, jobs: &[(&str, bool)]) {
        let jobs: Vec<(&str, &str, u32)> = jobs
            .iter()
            .map(|(name, passed)| (*name, if *passed { "success" } else { "failure" }, 5))
            .collect();
        self.gh.finish_run(id, &jobs);
    }
}

/// A server that gets the stub's webhooks, since GitHub tells only those who added a label.
fn github_world() -> Github {
    let mut repo = Fixture::new();
    // The workflow has to be on the default branch before it can be started.
    repo.git(&["checkout", "-q", "main"]);
    write(&repo.work, ci_path(Kind::Github), ACTIONS);
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "ci"]);
    repo.git(&["push", "-q", "origin", "main"]);
    repo.main = repo.git(&["rev-parse", "HEAD"]);
    repo.git(&["checkout", "-q", BRANCH]);
    repo.git(&["rebase", "-q", "main"]);
    repo.git(&["push", "-q", "-f", "origin", "HEAD"]);
    repo.head = repo.git(&["rev-parse", "HEAD"]);

    let gh = StubGithub::start();
    gh.set_time(START);
    gh.add_repo(SLUG, &repo.bare);
    let mut app = test_app();
    app.urls.github_api = gh.url();
    app.urls.github = gh.url();
    save_app(&app, &gh);
    app.jobs = Jobs::with_handler(app.clock.clone(), |app, job| match job {
        Job::Webhook { delivery } => github::handle_delivery(app, delivery),
        _ => Ok(()),
    });
    let live = tokio::runtime::Runtime::new().unwrap();
    let listener = live
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let hook = format!("http://{}/webhooks/github", listener.local_addr().unwrap());
    let routes = router(app.clone());
    live.spawn(async move { axum::serve(listener, routes).await });
    gh.webhook_target(&hook, gh.webhook_secret());
    Github {
        app,
        gh,
        repo,
        _live: live,
    }
}

fn client(app: &App, repo: &str) -> Result<Box<dyn forge::Forge>, ForgeError> {
    forge::for_repo(app, &RepoName::parse(repo).unwrap())
}

#[test]
fn forge_contract_github() {
    let w = github_world();
    let forge = client(&w.app, "github.com/acme/app").unwrap();
    forge_contract(forge.as_ref(), &w);
    assert_eq!(w.gh.unknown_requests(), [""; 0]);
}

#[test]
fn github_never_shortens_the_list_of_changed_files() {
    let mut w = world(Kind::Github);
    // The PR has `a.txt` already.
    let many: Vec<String> = (0..298).map(|n| format!("many/{n}")).collect();
    let files: Vec<(&str, &str)> = many.iter().map(|path| (path.as_str(), "x")).collect();
    w.commit(BRANCH, &files);
    let forge = client(&w.app, &w.place.repo).unwrap();
    let changed = |head: &str| forge.changed_files("main", head).unwrap();
    assert_eq!(changed(&w.head).map(|files| files.len()), Some(299));
    w.commit(BRANCH, &[("one-more", "x")]);
    assert_eq!(changed(&w.head), None, "300 may be only the first 300");
    let gone = forge.changed_files("main", &"9".repeat(40));
    assert_eq!(gone, Err(ForgeError::NotFound));
}

#[test]
fn github_tells_both_names_of_a_renamed_file() {
    let mut w = world(Kind::Github);
    w.commit_below(&[
        ("watched/in", "one\ntwo\nthree\n"),
        ("out", "four\nfive\nsix\n"),
    ]);
    git(&w.work, &["mv", "watched/in", "gone"]);
    git(&w.work, &["mv", "out", "watched/came"]);
    w.commit(BRANCH, &[]);
    let forge = client(&w.app, &w.place.repo).unwrap();
    let mut files = forge.changed_files("main", &w.head).unwrap().unwrap();
    files.sort();
    assert_eq!(
        files,
        ["a.txt", "gone", "out", "watched/came", "watched/in"]
    );
}

#[test]
fn a_label_that_was_removed_has_no_applier() {
    let w = github_world();
    let pr = w.open_pr(BRANCH, "alice", false);
    let forge = client(&w.app, "github.com/acme/app").unwrap();
    let appliers = || forge.label_appliers(pr, LABEL, &w.repo.head).unwrap();
    w.label(pr, "wendy", LABEL);
    assert_eq!(appliers(), ["wendy"]);
    w.unlabel(pr, "wendy", LABEL);
    assert_eq!(appliers(), [""; 0]);
    // The same PR number and commit on another forge is another PR.
    w.label(pr, "wendy", LABEL);
    w.app
        .store
        .exec(
            "UPDATE overrides SET repo = 'gitlab.example.com/acme/app'",
            &[],
        )
        .unwrap();
    assert_eq!(appliers(), [""; 0]);
}

// ---- the same decisions everywhere ----

#[test]
fn verified_pass_goes_green_on_each_forge() {
    for kind in KINDS {
        let w = world(kind);
        w.submit(&w.run());
        let shown = w.evaluate();
        assert_eq!(shown.state, Posted::Passed, "{kind:?}: {}", shown.text);
        assert_eq!(w.place.dispatched(), [0; 0], "{kind:?}");
        // Only Bitbucket can't tell what is in a commit, and only there it has to be said.
        let said = shown.text.contains("couldn't be compared");
        assert_eq!(said, kind == Kind::Bitbucket, "{kind:?}: {}", shown.text);
    }
}

#[test]
fn modified_run_stays_red_on_each_forge() {
    for kind in KINDS {
        let w = world(kind);
        w.submit(&RunPredicate {
            compliance: Compliance::Modified,
            ..w.run()
        });
        assert_eq!(w.state(), Posted::Failed, "{kind:?}");
        // Hosted CI never makes up for it.
        w.pass_time(3600);
        let shown = w.evaluate();
        assert_eq!(shown.state, Posted::Failed, "{kind:?}");
        assert!(shown.text.contains("edited .preci.yml"), "{}", shown.text);
        assert_eq!(w.place.dispatched(), [0; 0], "{kind:?}");
    }
}

/// Everything about a result that has to stop a pass.
#[test]
fn no_forge_lets_a_result_through_that_cannot_count() {
    for kind in KINDS {
        let w = world(kind);
        let good = w.run();
        let mut bad = vec![
            RunPredicate {
                config_hash: "abc".into(),
                ..good.clone()
            },
            RunPredicate {
                compliance: Compliance::Stale,
                ..good.clone()
            },
            RunPredicate {
                compliance: Compliance::Unknown,
                ..good.clone()
            },
            RunPredicate {
                result: RunResult::Failed,
                ..good.clone()
            },
            RunPredicate {
                checks: vec![],
                ..good.clone()
            },
            RunPredicate {
                guard: vec![guard_flag()],
                ..good.clone()
            },
        ];
        for status in [Outcome::Failed, Outcome::TimedOut] {
            let mut run = good.clone();
            run.checks[0].status = status;
            bad.push(run);
        }
        if kind != Kind::Bitbucket {
            for tree in ["4".repeat(40), String::new()] {
                bad.push(RunPredicate {
                    tree,
                    ..good.clone()
                });
            }
        }
        for run in bad {
            w.submit(&run);
            assert_eq!(w.state(), Posted::Failed, "{kind:?}: {run:?}");
        }
        // The signed commit is another one than the row says.
        let (repo, head) = (&w.place.repo, &w.head);
        if kind == Kind::Bitbucket {
            store_result(&w.app, repo, head, &template().main, &w.device, &good);
            assert_eq!(w.state(), Posted::Failed, "{kind:?}: another commit");
        }
        w.submit(&good);
        assert_eq!(w.state(), Posted::Passed, "{kind:?}");
        w.app
            .store
            .exec("UPDATE devices SET revoked_at = $1", &vals![START])
            .unwrap();
        assert_eq!(w.state(), Posted::Failed, "{kind:?}: a revoked device");
    }
}

#[test]
fn fallback_dispatches_on_each_forge() {
    for kind in KINDS {
        for (how, state) in [
            ("success", Posted::Passed),
            ("failure", Posted::Failed),
            ("skipped", Posted::Failed),
            ("cancelled", Posted::Failed),
        ] {
            let w = world(kind);
            assert_eq!(w.state(), Posted::Running, "{kind:?}");
            assert_eq!(w.place.dispatched(), [0; 0], "{kind:?}: there is time left");
            w.pass_time(900);
            assert_eq!(w.state(), Posted::Running, "{kind:?}");
            assert_eq!(w.state(), Posted::Running, "{kind:?}");
            let started = w.place.dispatched();
            assert_eq!(started.len(), 1, "{kind:?}");
            w.place.finish(started[0], how);
            assert_eq!(w.state(), state, "{kind:?} {how}");
        }
    }
}

/// Our own status keeps GitLab's pipeline running, so nothing tells when its jobs have ended.
#[test]
fn a_running_pipeline_of_gitlab_is_looked_at_every_minute() {
    let w = world(Kind::Gitlab);
    w.evaluate();
    w.pass_time(900);
    assert_eq!(w.state(), Posted::Running);
    w.app.store.exec("DELETE FROM jobs", &[]).unwrap();
    assert_eq!(w.state(), Posted::Running);
    let rows = w
        .app
        .store
        .query("SELECT not_before FROM jobs", &[])
        .unwrap();
    let at: Vec<i64> = rows
        .iter()
        .map(|row| row.int("not_before").unwrap())
        .collect();
    assert_eq!(at, [w.app.clock.now() + 60]);
    w.place.finish(w.place.dispatched()[0], "success");
    w.pass_time(60);
    w.app.store.exec("DELETE FROM jobs", &[]).unwrap();
    assert_eq!(w.state(), Posted::Passed);
    assert_eq!(waiting(&w.app), []);
}

#[test]
fn a_new_commit_needs_its_own_result_on_each_forge() {
    for kind in KINDS {
        let mut w = world(kind);
        w.submit(&w.run());
        assert_eq!(w.state(), Posted::Passed, "{kind:?}");
        w.pass_time(60);
        w.commit(BRANCH, &[("b.txt", "three")]);
        assert_eq!(w.state(), Posted::Running, "{kind:?}");
    }
}

#[test]
fn an_owner_lets_a_flagged_change_through_on_each_forge() {
    for kind in KINDS {
        let mut w = world(kind);
        w.submit(&RunPredicate {
            guard: vec![guard_flag()],
            ..w.run()
        });
        assert_eq!(w.state(), Posted::Failed, "{kind:?}");
        w.pass_time(60);
        // Not an owner, and also the author.
        w.place.approve("alice");
        assert_eq!(w.state(), Posted::Failed, "{kind:?}");
        w.place.approve("owner");
        let shown = w.evaluate();
        assert_eq!(shown.state, Posted::Passed, "{kind:?}: {}", shown.text);
        // It was for that commit only.
        w.pass_time(60);
        w.commit(BRANCH, &[("b.txt", "three")]);
        w.submit(&RunPredicate {
            guard: vec![guard_flag()],
            ..w.run()
        });
        assert_eq!(w.state(), Posted::Failed, "{kind:?}: an old approval");
    }
}

#[test]
fn a_changed_ci_file_needs_its_owner_on_each_forge() {
    for kind in KINDS {
        let mut w = world(kind);
        let text = std::fs::read_to_string(w.work.join(ci_path(kind))).unwrap();
        w.commit(BRANCH, &[(ci_path(kind), &format!("{text}# weaker\n"))]);
        assert_eq!(w.state(), Posted::Running, "{kind:?}");
        w.pass_time(900);
        assert_eq!(w.state(), Posted::Failed, "{kind:?}");
        assert!(w.detail().contains(ci_file(kind)), "{}", w.detail());
        assert_eq!(w.place.dispatched(), [0; 0], "{kind:?}");
        w.place.approve("owner");
        assert_eq!(w.state(), Posted::Running, "{kind:?}");
        w.place.finish(w.place.dispatched()[0], "success");
        assert_eq!(w.state(), Posted::Passed, "{kind:?}");
    }
}

#[test]
fn commands_fit_the_forge() {
    for (kind, label, log) in [
        (
            Kind::Github,
            "gh pr edit --add-label preci-override",
            "gh run view",
        ),
        (
            Kind::Gitlab,
            "glab mr update --label preci-override",
            "glab ci get",
        ),
        (Kind::Bitbucket, "", ""),
    ] {
        let w = world(kind);
        w.evaluate();
        w.pass_time(900);
        w.evaluate();
        let run = w.place.dispatched()[0];
        w.place.finish(run, "failure");
        w.evaluate();
        let failed = w.detail();
        assert!(failed.contains(&run.to_string()), "{failed}");
        w.submit(&RunPredicate {
            guard: vec![guard_flag()],
            ..w.run()
        });
        w.evaluate();
        let flagged = w.detail();
        for (text, command) in [(&failed, log), (&flagged, label)] {
            if command.is_empty() {
                assert!(!text.contains("Next, run"), "{kind:?}: {text}");
            } else {
                let next = format!("Next, run: {command}");
                assert!(text.contains(&next), "{kind:?}: {text}");
            }
            if kind != Kind::Github {
                assert!(!text.contains("gh ") && !text.contains("GitHub"), "{text}");
            }
        }
    }
}

// ---- names that differ only in the host ----

#[test]
fn same_slug_on_two_forges_stays_apart() {
    let template = template();
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template.dir.path(), dir.path());
    let bare = dir.path().join("app.git");
    let mut app = test_app();
    // The same commits, so that only the host tells them apart.
    let places = KINDS.map(|kind| connect(&mut app, kind, &bare));
    let policy = org_yml(Kind::Github);
    publish(&app, org_files(&policy));
    for place in &places {
        assert_eq!(place.open_pr("alice"), 1);
    }
    let device = device(&app);
    let head = &template.head;
    let tree = git(
        &dir.path().join("work"),
        &["rev-parse", &format!("{head}^{{tree}}")],
    );
    let run = passing(&places[0].repo, &policy, &device, tree);
    // A pass on the first says nothing about the others.
    store_result(&app, &places[0].repo, head, head, &device, &run);
    for (index, place) in places.iter().enumerate() {
        let before: Vec<usize> = places.iter().map(Place::requests).collect();
        evaluate(&app, &place.repo, head).unwrap();
        for (other, before) in places.iter().zip(before) {
            let asked = other.requests() > before;
            assert_eq!(asked, other.repo == place.repo, "{}", other.repo);
        }
        let state = place.shown(head).expect("a check").state;
        let wanted = [Posted::Passed, Posted::Running][usize::from(index > 0)];
        assert_eq!(state, wanted, "{}", place.repo);
    }
    // The next sweep asks each forge about its own repo.
    app.store.exec("DELETE FROM jobs", &[]).unwrap();
    sweep(&app).unwrap();
    let mut queued: Vec<String> = waiting(&app)
        .into_iter()
        .map(|job| match job {
            Job::Evaluate { repo, sha } => {
                assert_eq!(&sha, head);
                repo
            }
            other => panic!("{other:?}"),
        })
        .collect();
    queued.sort();
    let mut names: Vec<String> = places.iter().map(|place| place.repo.clone()).collect();
    names.sort();
    assert_eq!(queued, names);
}

#[test]
fn a_start_reaches_only_the_forge_of_its_repo() {
    let template = template();
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template.dir.path(), dir.path());
    let mut app = test_app();
    let places = KINDS.map(|kind| connect(&mut app, kind, &dir.path().join("app.git")));
    let head = &template.head;
    for place in &places {
        place.open_pr("alice");
        app.store.exec("DELETE FROM bundles", &[]).unwrap();
        app.store.exec("DELETE FROM bundle_keys", &[]).unwrap();
        publish(&app, org_files(&org_yml(place.kind)));
        let before: Vec<usize> = places.iter().map(|p| p.dispatched().len()).collect();
        evaluate(&app, &place.repo, head).unwrap();
        advance(&app, 900);
        for place in &places {
            place.pass_time(900, app.clock.now());
        }
        evaluate(&app, &place.repo, head).unwrap();
        for (other, before) in places.iter().zip(before) {
            let started = other.dispatched().len() - before;
            assert_eq!(
                started,
                usize::from(other.repo == place.repo),
                "{}",
                other.repo
            );
        }
    }
}

#[test]
fn a_webhook_names_only_repos_of_its_forge() {
    let template = template();
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template.dir.path(), dir.path());
    let mut app = test_app();
    let places = KINDS.map(|kind| connect(&mut app, kind, &dir.path().join("app.git")));
    let live = tokio::runtime::Runtime::new().unwrap();
    let listener = live
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let hooks = format!("http://{}/webhooks", listener.local_addr().unwrap());
    let routes = router(app.clone());
    live.spawn(async move { axum::serve(listener, routes).await });
    for place in &places {
        app.store.exec("DELETE FROM jobs", &[]).unwrap();
        match &place.stub {
            Stub::Github(gh) => gh.webhook_target(&format!("{hooks}/github"), gh.webhook_secret()),
            Stub::Gitlab(gl) => gl.webhook_target(&format!("{hooks}/gitlab"), gl.signing_token()),
            Stub::Bitbucket(_) => {}
        }
        place.open_pr("alice");
        if let Stub::Bitbucket(bb) = &place.stub {
            // This stub sends none by itself.
            let body = json!({"repository": {"full_name": SLUG}, "pullrequest": {
                "id": 1, "source": {"commit": {"hash": &template.head[..12]},
                                    "repository": {"full_name": SLUG}}}})
            .to_string();
            let mut mac = Hmac::<Sha256>::new_from_slice(bb.webhook_secret().as_bytes()).unwrap();
            mac.update(body.as_bytes());
            let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
            let request = Request::post("/webhooks/bitbucket")
                .header("x-event-key", "pullrequest:created")
                .header("x-hub-signature", signature)
                .body(Body::from(body))
                .unwrap();
            let (status, said) = send(&app, request);
            assert!(status.is_success(), "{status} {said}");
        }
        for job in waiting(&app) {
            if let Job::Webhook { delivery } = job {
                github::handle_delivery(&app, &delivery).unwrap();
            }
        }
        let named: Vec<String> = waiting(&app)
            .into_iter()
            .filter_map(|job| match job {
                Job::Evaluate { repo, .. } => Some(repo),
                _ => None,
            })
            .collect();
        assert_eq!(named, [place.repo.as_str()]);
    }
}

#[test]
fn an_owner_on_one_forge_is_nobody_on_another() {
    let template = template();
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template.dir.path(), dir.path());
    let mut app = test_app();
    let places = KINDS.map(|kind| connect(&mut app, kind, &dir.path().join("app.git")));
    for place in &places {
        place.open_pr("alice");
        place.pass_time(60, START + 60);
    }
    let pr = PullRequest {
        number: 1,
        author: "alice".into(),
        head_sha: template.head.clone(),
        head_ref: BRANCH.into(),
        base_ref: "main".into(),
        from_fork: false,
        fork_hidden: false,
    };
    for place in &places {
        place.approve("owner");
        for other in &places {
            let found = overrides::active(&app, &other.repo, &pr, &["a.txt".into()]).unwrap();
            assert_eq!(
                !found.is_empty(),
                other.repo == place.repo,
                "{}",
                other.repo
            );
        }
        match &place.stub {
            Stub::Github(gh) => gh.review(SLUG, 1, "owner", "CHANGES_REQUESTED"),
            Stub::Gitlab(gl) => gl.review(SLUG, 1, "owner", "CHANGES_REQUESTED"),
            Stub::Bitbucket(bb) => bb.review(SLUG, 1, "owner", false),
        }
    }
}

/// GitLab and Bitbucket number their runs themselves, so two repos can have a run 1.
#[test]
fn the_same_run_id_on_two_hosts_is_two_runs() {
    let template = template();
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template.dir.path(), dir.path());
    let mut app = test_app();
    let kinds = [Kind::Github, Kind::Bitbucket];
    let [github, bitbucket] =
        kinds.map(|kind| connect(&mut app, kind, &dir.path().join("app.git")));
    publish(&app, org_files(&org_yml(Kind::Bitbucket)));
    let head = &template.head;
    for place in [&github, &bitbucket] {
        place.open_pr("alice");
        app.store
            .exec(
                "INSERT INTO hosted_jobs (repo, sha, run_id, job, leg, conclusion, seconds, \
                 finished_at) VALUES ($1, $2, 1, 'bitbucket-pipelines.yml/test', '', 'failure', 5, $3)",
                &vals![format!("{}-other", place.repo), head, START],
            )
            .unwrap();
    }
    evaluate(&app, &bitbucket.repo, head).unwrap();
    advance(&app, 900);
    evaluate(&app, &bitbucket.repo, head).unwrap();
    assert_eq!(bitbucket.dispatched(), [1]);
    bitbucket.finish(1, "success");
    evaluate(&app, &bitbucket.repo, head).unwrap();
    let rows = app.store.query(
        "SELECT repo, conclusion FROM hosted_jobs WHERE run_id = 1 ORDER BY repo",
        &[],
    );
    let rows: Vec<(String, String)> = rows
        .unwrap()
        .iter()
        .map(|row| {
            let text = |name| row.text(name).unwrap().to_string();
            (text("repo"), text("conclusion"))
        })
        .collect();
    let row = |repo: &str, how: &str| (repo.to_string(), how.to_string());
    assert_eq!(
        rows,
        [
            row("bitbucket.org/acme/app", "success"),
            row("bitbucket.org/acme/app-other", "failure"),
            row("github.com/acme/app-other", "failure"),
        ]
    );
}

#[test]
fn a_busy_forge_does_not_hold_up_the_others() {
    let template = template();
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template.dir.path(), dir.path());
    let mut app = test_app();
    let places = KINDS.map(|kind| connect(&mut app, kind, &dir.path().join("app.git")));
    publish(&app, org_files(&org_yml(Kind::Github)));
    for place in &places {
        place.open_pr("alice");
        evaluate(&app, &place.repo, &template.head).unwrap();
    }
    app.store.exec("DELETE FROM jobs", &[]).unwrap();
    let Stub::Bitbucket(bb) = &places[2].stub else {
        unreachable!()
    };
    // Bitbucket comes first in the sweep.
    bb.fail_next("/pullrequests", 429, "slow down");
    sweep(&app).unwrap();
    assert_eq!(waiting(&app).len(), 2, "GitHub and GitLab");
}

// ---- hosts that this server doesn't serve ----

#[test]
fn unknown_host_is_refused_at_intake() {
    let w = world(Kind::Github);
    let alias = RepoName::parse("git@github-work:acme/app").unwrap();
    assert!(!forge::known_host(&w.app, &alias));
    let (status, said) = ask_nonce(&w.app, &w.device, "git@github-work:acme/app");
    assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
    let said = said.to_string();
    assert!(said.contains("github-work"), "{said}");
    assert!(said.contains("github.com/acme/app"), "which name: {said}");

    for repo in ["gitlab.com/acme/app", "bitbucket.org/acme/app"] {
        let (status, said) = ask_nonce(&w.app, &w.device, repo);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
    }
    let nonces = w.app.store.query("SELECT nonce FROM nonces", &[]).unwrap();
    assert!(nonces.is_empty());
    let (status, said) = ask_nonce(&w.app, &w.device, "git@github.com:Acme/App.git");
    assert_eq!(status, StatusCode::OK, "{said}");
}

#[test]
fn forge_not_set_up_says_how() {
    let app = test_app();
    let device = device(&app);
    publish(&app, org_files(&org_yml(Kind::Github)));
    for (repo, forge, next) in [
        ("gitlab.com/acme/app", "GitLab", "connect"),
        ("bitbucket.org/acme/app", "Bitbucket", "connect"),
    ] {
        let (status, said) = ask_nonce(&app, &device, repo);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
        let said = said.to_string();
        assert!(said.contains(forge) && said.contains(next), "{said}");
        assert_eq!(client(&app, repo).err(), Some(ForgeError::NotRegistered));
        // Nothing to post to, so the job isn't tried again and again.
        store_result(
            &app,
            repo,
            &template().head,
            &template().head,
            &device,
            &passing(repo, &org_yml(Kind::Github), &device, "3".repeat(40)),
        );
        evaluate(&app, repo, &template().head).unwrap();
    }
    sweep(&app).unwrap();
    let github = client(&app, "github.com/acme/app").err();
    assert_eq!(github, Some(ForgeError::NotRegistered));
}

#[test]
fn only_the_connected_workspace_and_server_are_known() {
    let w = world(Kind::Bitbucket);
    let other = client(&w.app, "bitbucket.org/other/app").err();
    assert_eq!(other, Some(ForgeError::NotInstalled));
    let (status, said) = ask_nonce(&w.app, &w.device, "bitbucket.org/other/app");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(said.to_string().contains("acme"), "{said}");

    let w = world(Kind::Gitlab);
    let before = w.place.requests();
    let other = client(&w.app, "gitlab.com/acme/app").err();
    assert_eq!(other, Some(ForgeError::NotInstalled));
    let (_, said) = ask_nonce(&w.app, &w.device, "gitlab.com/acme/app");
    assert!(said.to_string().contains("127.0.0.1"), "{said}");
    assert_eq!(w.place.requests(), before, "it isn't asked");
}

/// Where the server's GitHub is, repos of another GitHub aren't.
#[test]
fn github_names_belong_to_one_server() {
    let known = |web: &str, api: &str, repo: &str| {
        let mut app = test_app();
        app.urls.github = web.into();
        app.urls.github_api = api.into();
        forge::known_host(&app, &RepoName::parse(repo).unwrap())
    };
    let (com, api) = ("https://github.com", "https://api.github.com");
    assert!(known(com, api, "github.com/acme/app"));
    assert!(!known(com, api, "github.acme.com/acme/app"));
    let (web, own) = ("https://github.acme.com", "https://github.acme.com/api/v3");
    assert!(known(web, own, "github.acme.com/acme/app"));
    assert!(!known(web, own, "github.com/acme/app"));
    let (web, own) = ("https://acme.ghe.com", "https://api.acme.ghe.com");
    assert!(known(web, own, "acme.ghe.com/acme/app"));
    assert!(!known(web, own, "github.com/acme/app"));
}

/// One of the two addresses was forgotten. Asking the other GitHub would be wrong.
#[test]
fn half_set_github_addresses_look_nothing_up() {
    let gh = StubGithub::start();
    for (web, api, repo) in [
        (
            "https://github.com",
            format!("{}/api/v3", gh.url()),
            "github.com/acme/app",
        ),
        (
            "https://github.acme.com",
            gh.url(),
            "github.acme.com/acme/app",
        ),
        (
            "https://github.acme.com",
            format!("{}/api/v3", gh.url()),
            "github.acme.com/acme/app",
        ),
    ] {
        let mut app = test_app();
        save_app(&app, &gh);
        app.urls.github = web.into();
        app.urls.github_api = api;
        match client(&app, repo).err() {
            Some(ForgeError::Other(why)) => assert!(why.contains("PRECI_GITHUB_API_URL"), "{why}"),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(gh.requests().len(), 0);
}

/// Three starts that nobody can find again are enough, on each forge and for each repo.
#[test]
fn lost_starts_are_counted_per_repo() {
    for kind in [Kind::Gitlab, Kind::Bitbucket] {
        let w = world(kind);
        w.pass_time(900);
        w.app.store.exec("DELETE FROM heads", &[]).unwrap();
        assert_eq!(w.state(), Posted::Running, "{kind:?}");
        for repo in ["github.com/acme/app", "gitlab.example.com/acme/app"] {
            for _ in 0..3 {
                w.app
                    .store
                    .exec(
                        "INSERT INTO hosted_starts (repo, sha, workflow, created_at) \
                         VALUES ($1, $2, $3, $4)",
                        &vals![repo, &w.head, ci_file(kind), START],
                    )
                    .unwrap();
            }
        }
        w.pass_time(900);
        assert_eq!(w.state(), Posted::Running, "{kind:?}");
        assert_eq!(w.place.dispatched().len(), 1, "{kind:?}: those were others");

        let w = world(kind);
        for _ in 0..3 {
            w.app
                .store
                .exec(
                    "INSERT INTO hosted_starts (repo, sha, workflow, created_at) \
                     VALUES ($1, $2, $3, $4)",
                    &vals![&w.place.repo, &w.head, ci_file(kind), START],
                )
                .unwrap();
        }
        assert_eq!(w.state(), Posted::Running, "{kind:?}");
        w.pass_time(900);
        assert_eq!(w.state(), Posted::Failed, "{kind:?}");
        assert_eq!(w.place.dispatched(), [0; 0], "{kind:?}");
        let detail = w.detail();
        assert!(detail.contains("3 times"), "{detail}");
        assert!(
            !detail.contains("GitHub") && !detail.contains("gh "),
            "{detail}"
        );
    }
}

#[test]
fn the_link_of_a_result_is_on_its_own_forge() {
    for (kind, path) in [
        (Kind::Github, "acme/app/commit/"),
        (Kind::Gitlab, "acme/app/-/commit/"),
        (Kind::Bitbucket, "acme/app/commits/"),
    ] {
        let w = world(kind);
        let web = match &w.place.stub {
            Stub::Github(gh) => gh.url(),
            Stub::Gitlab(gl) => gl.url(),
            Stub::Bitbucket(_) => "https://bitbucket.org".into(),
        };
        let body = json!({"repo": w.place.repo, "commit": w.head});
        let (status, nonce) = post(&w.app, &w.device, "/api/v1/nonces", &body);
        assert_eq!(status, StatusCode::OK, "{nonce}");
        let run = RunPredicate {
            nonce: nonce["nonce"].as_str().unwrap().into(),
            ..w.run()
        };
        let envelope = sign_run(&w.place.repo, &w.head, &run, &w.device.key);
        let body = json!({"envelope": envelope, "digest": ""});
        let (_, answer) = post(&w.app, &w.device, "/api/v1/attestations", &body);
        assert_eq!(answer["accepted"], true, "{answer}");
        assert_eq!(answer["url"], format!("{web}/{path}{}", w.head));
    }
}

// ---- owners ----

#[test]
fn owner_approval_works_on_gitlab() {
    let codeowners = "* @everyone\n\n[Code] @owner\n*.rs\n/docs/ @acme/tools/writers\n\n\
                      [Security][2]\n/auth/ @sec @owner\n";
    let mut w = world(Kind::Gitlab);
    w.commit_below(&[("CODEOWNERS", codeowners)]);
    let Stub::Gitlab(gl) = &w.place.stub else {
        unreachable!()
    };
    for login in ["everyone", "sec", "writer"] {
        gl.add_developer(SLUG, login);
    }
    gl.add_group_member("acme/tools/writers", "writer");
    gl.share_with(SLUG, "acme/tools/writers", 30);
    w.pass_time(60);
    w.place.approve("owner");
    // Every section with a matching line has to agree, and one of them isn't enough.
    assert_eq!(w.overridden_by("a.rs"), []);
    let missing = w.missing("a.rs");
    assert!(missing.contains("@everyone"), "{missing}");
    w.place.approve("everyone");
    let by = |login: &str| (login.to_string(), OverrideSource::Review);
    assert_eq!(w.overridden_by("a.rs"), [by("everyone"), by("owner")]);
    // A group in a group.
    assert_eq!(w.overridden_by("docs/a.md"), []);
    w.place.approve("writer");
    assert_eq!(w.overridden_by("docs/a.md"), [by("everyone"), by("writer")]);
    // A section that asks for two people.
    assert_eq!(w.overridden_by("auth/login"), []);
    w.place.approve("sec");
    assert_eq!(w.overridden_by("auth/login").len(), 3);
}

#[test]
fn a_label_works_on_gitlab_too() {
    let mut w = world(Kind::Gitlab);
    w.pass_time(60);
    let Stub::Gitlab(gl) = &w.place.stub else {
        unreachable!()
    };
    gl.label(SLUG, 1, "alice", LABEL);
    assert_eq!(w.overridden_by("a.txt"), [], "by the author");
    gl.unlabel(SLUG, 1, "alice", LABEL);
    gl.label(SLUG, 1, "owner", LABEL);
    let by_label = ("owner".to_string(), OverrideSource::Label);
    assert_eq!(w.overridden_by("a.txt"), [by_label]);
    w.pass_time(60);
    w.commit(BRANCH, &[("b.txt", "three")]);
    assert_eq!(w.overridden_by("a.txt"), [], "for an older commit");
}

#[test]
fn a_line_that_preci_cannot_read_blocks_on_gitlab() {
    let mut w = world(Kind::Gitlab);
    // GitLab reads the second line, so the first one isn't the last word.
    w.commit_below(&[("CODEOWNERS", "* @owner\n/src/[ab].rs @boss\n")]);
    w.pass_time(60);
    w.place.approve("owner");
    assert_eq!(w.overridden_by("src/a.rs"), []);
    let missing = w.missing("src/a.rs");
    assert!(missing.contains("/src/[ab].rs"), "{missing}");
}

#[test]
fn bitbucket_label_never_overrides() {
    let mut w = world(Kind::Bitbucket);
    w.pass_time(60);
    // As if a label of the same PR number had been stored.
    w.app
        .store
        .exec(
            "INSERT INTO overrides (repo, pr, head_sha, login, label, created_at) \
             VALUES ($1, 1, $2, 'owner', $3, $4)",
            &vals![&w.place.repo, &w.head, LABEL, START],
        )
        .unwrap();
    assert_eq!(w.overridden_by("a.txt"), []);
    let missing = w.missing("a.txt");
    assert!(!missing.contains("label"), "it has none: {missing}");
    w.place.approve("owner");
    assert_eq!(w.overridden_by("a.txt").len(), 1);

    // Nobody can be told to be in a group.
    w.commit_below(&[(".bitbucket/CODEOWNERS", "* @acme/owners:all\n")]);
    w.pass_time(60);
    w.place.approve("owner");
    assert_eq!(w.overridden_by("a.txt"), []);
    let missing = w.missing("a.txt");
    assert!(missing.contains("@acme/owners"), "{missing}");
    assert!(missing.contains("Groups"), "{missing}");
}

// ---- CI files that include others ----

/// After the window, for a PR with these files on top of a `main` with those.
fn with_ci(kind: Kind, below: &[(&str, &str)], files: &[(&str, &str)]) -> World {
    let mut w = world(kind);
    w.commit_below(below);
    if !files.is_empty() {
        w.commit(BRANCH, files);
    }
    assert_eq!(w.state(), Posted::Running);
    w.pass_time(900);
    w
}

#[test]
fn a_changed_include_is_a_changed_ci_file() {
    let main = "include:\n  - local: /ci/build.yml\n  - ci/test.yml\nlint: { script: [x] }\n";
    let deeper = "include: { local: ci/deep.yml }\n";
    let below = [
        (".gitlab-ci.yml", main),
        ("ci/build.yml", deeper),
        ("ci/test.yml", PIPELINE),
        ("ci/deep.yml", PIPELINE),
        ("CODEOWNERS", "* @owner\n/ci/deep.yml @boss\n"),
    ];
    let w = with_ci(Kind::Gitlab, &below, &[]);
    assert_eq!(w.state(), Posted::Running, "nothing changed");
    assert_eq!(w.place.dispatched().len(), 1);

    let w = with_ci(Kind::Gitlab, &below, &[("ci/deep.yml", "test: {}\n")]);
    let Stub::Gitlab(gl) = &w.place.stub else {
        unreachable!()
    };
    gl.add_developer(SLUG, "boss");
    assert_eq!(w.state(), Posted::Failed);
    assert!(w.detail().contains("ci/deep.yml"), "{}", w.detail());
    assert_eq!(w.place.dispatched(), [0; 0]);
    // The owner of the file that changed has to agree.
    w.place.approve("owner");
    assert_eq!(w.state(), Posted::Failed);
    w.place.approve("boss");
    assert_eq!(w.state(), Posted::Running);
    assert_eq!(w.place.dispatched().len(), 1);
}

#[test]
fn an_include_that_preci_cannot_see_needs_an_owner() {
    for include in [
        "include: { project: acme/ci, file: /test.yml }\n",
        "include: 'https://example.com/ci.yml'\n",
        "include: [{ remote: 'https://example.com/ci.yml' }]\n",
        "include: [{ component: gitlab.com/acme/ci/test@1 }]\n",
        "include: [{ template: Jobs/Test.gitlab-ci.yml }]\n",
        "include: 'ci/*.yml'\n",
        "include: 'ci/$NAME.yml'\n",
        ".x: &x { include: 'https://example.com/ci.yml' }\n<<: *x\n",
        "include: !reference [.x, y]\n",
        "a: [\n",
    ] {
        let w = with_ci(Kind::Gitlab, &[(".gitlab-ci.yml", include)], &[]);
        assert_eq!(w.state(), Posted::Failed, "{include}");
        let detail = w.detail();
        assert!(detail.contains("can't see"), "{detail}");
        assert!(!detail.contains("This PR changes"), "{detail}");
        assert_eq!(w.place.dispatched(), [0; 0], "{include}");
        w.place.approve("owner");
        assert_eq!(w.state(), Posted::Running, "{include}");
    }
}

#[test]
fn the_ci_file_of_a_project_can_be_elsewhere() {
    let below = [("ci/main.yml", PIPELINE)];
    let changed = [("ci/main.yml", "test: {}\n")];
    let place = |w: &World, path: &str| {
        let Stub::Gitlab(gl) = &w.place.stub else {
            unreachable!()
        };
        gl.set_ci_config_path(SLUG, path);
    };
    let w = with_ci(Kind::Gitlab, &below, &changed);
    place(&w, "ci/main.yml");
    assert_eq!(w.state(), Posted::Failed);
    assert!(w.detail().contains("ci/main.yml"), "{}", w.detail());
    assert_eq!(w.place.dispatched(), [0; 0]);

    for elsewhere in [
        "main.yml@acme/ci",
        "main.yml@acme/ci:v1",
        "https://example.com/ci.yml",
    ] {
        let w = with_ci(Kind::Gitlab, &below, &[]);
        place(&w, elsewhere);
        assert_eq!(w.state(), Posted::Failed, "{elsewhere}");
        assert!(w.detail().contains("can't see"), "{}", w.detail());
        assert_eq!(w.place.dispatched(), [0; 0]);
    }
}

#[test]
fn imports_of_bitbucket_count_too() {
    let main = "definitions:\n  imports:\n    shared: .bitbucket/shared-pipelines.yml\npipelines:\n  custom:\n    preci:\n      import: preci@shared\n";
    let shared = "definitions:\n  pipelines:\n    preci:\n      - step: { name: test, script: [npm test] }\n";
    let file = ".bitbucket/shared-pipelines.yml";
    let below = [("bitbucket-pipelines.yml", main), (file, shared)];
    let w = with_ci(Kind::Bitbucket, &below, &[]);
    assert_eq!(w.state(), Posted::Running);
    assert_eq!(w.place.dispatched().len(), 1);
    let w = with_ci(Kind::Bitbucket, &below, &[(file, "definitions: {}\n")]);
    assert_eq!(w.state(), Posted::Failed);
    assert!(w.detail().contains(file), "{}", w.detail());

    for elsewhere in [
        "definitions:\n  imports:\n    shared: other-repo:main\npipelines:\n  custom:\n    preci:\n      import: preci@shared\n",
        "pipelines:\n  custom:\n    preci:\n      import: other-repo:main:preci\n",
        "pipelines:\n  custom:\n    preci:\n      import: preci@unknown\n",
    ] {
        let w = with_ci(
            Kind::Bitbucket,
            &[("bitbucket-pipelines.yml", elsewhere)],
            &[],
        );
        assert_eq!(w.state(), Posted::Failed, "{elsewhere}");
        assert!(w.detail().contains("can't see"), "{}", w.detail());
        assert_eq!(w.place.dispatched(), [0; 0]);
    }
}

/// A policy written for GitHub Actions, on a repo that has none.
#[test]
fn a_hosted_job_of_another_forge_is_said_to_be_wrong() {
    for kind in [Kind::Gitlab, Kind::Bitbucket] {
        let w = world(kind);
        let yml = org_yml(Kind::Github);
        w.app.store.exec("DELETE FROM bundles", &[]).unwrap();
        w.app.store.exec("DELETE FROM bundle_keys", &[]).unwrap();
        publish(&w.app, org_files(&yml));
        w.evaluate();
        w.pass_time(900);
        assert_eq!(w.state(), Posted::Failed, "{kind:?}");
        assert!(w.detail().contains(ci_file(kind)), "{}", w.detail());
        assert_eq!(w.place.dispatched(), [0; 0], "{kind:?}");
    }
}
