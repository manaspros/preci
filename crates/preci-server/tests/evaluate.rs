//! `preci/verified` end to end against the stub GitHub: facts in, check run out.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use preci_attest::bundle::{BUNDLE_SCHEMA, BundlePayload, sign_bundle};
use preci_attest::keys::{PublicKey, SecretKey};
use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, Platform, RunPredicate, RunResult, sign_run,
};
use preci_core::config::{Os, parse_config};
use preci_core::policy::{PolicySet, effective};
use preci_core::repo_name::RepoName;
use preci_core::report::{Compliance, GuardFlag, GuardRule};
use preci_server::clock::ManualClock;
use preci_server::evaluate::{evaluate, sweep};
use preci_server::github::Credentials;
use preci_server::jobs::Job;
use preci_server::settings::{DatabaseUrl, Urls};
use preci_server::store::{Store, open_postgres, open_sqlite};
use preci_server::testutil::{START, advance, device_session, test_app};
use preci_server::{App, vals};
use preci_stubs::{StubCheckRun, StubGithub};

const SLUG: &str = "acme/app";
const REPO: &str = "github.com/acme/app";
const DAY: i64 = 24 * 3600;

const WORKFLOW: &str = "on:\n  workflow_dispatch:\n    inputs:\n      preci_legs: {type: string}\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps: [{run: npm test}]\n";

/// `test` covers a Linux and a Windows leg.
const CHECKS: &str = r#"
checks:
  test: { run: [npm, test], replaces: [ci.yml/test] }
hosted:
  - { id: ci.yml/test, leg: ubuntu-latest, name: test (ubuntu-latest), os: linux }
  - { id: ci.yml/test, leg: windows-latest, name: test (windows-latest), os: windows }
"#;
const UBUNTU: &str = "test (ubuntu-latest)";
const WINDOWS: &str = "test (windows-latest)";

// ---- the world --------------------------------------------------------------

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

/// Made once per test process, because git is slow on Windows.
struct Template {
    dir: tempfile::TempDir,
    key: SecretKey,
    preci_yml: String,
    main: String,
    head: String,
}

fn template() -> &'static Template {
    static TEMPLATE: OnceLock<Template> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let key = SecretKey::generate();
        let preci_yml = preci_yml(&[key.public()]);
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join(".github/workflows")).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join(".github/workflows/ci.yml"), WORKFLOW).unwrap();
        std::fs::write(work.join(".preci.yml"), &preci_yml).unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", "one"]);
        let main = git(&work, &["rev-parse", "HEAD"]);
        git(dir.path(), &["clone", "-q", "--bare", "work", "app.git"]);
        // Relative, so that a copy pushes to its own `app.git`.
        git(&work, &["remote", "add", "origin", "../app.git"]);
        git(&work, &["checkout", "-qb", "feat/x"]);
        let head = commit(&work, "a.txt", "two");
        Template {
            dir,
            key,
            preci_yml,
            main,
            head,
        }
    })
}

fn preci_yml(keys: &[PublicKey]) -> String {
    let keys: Vec<String> = keys.iter().map(|key| format!("\"{key}\"")).collect();
    format!(
        "version: 1\norg: {{ server: \"https://preci.acme.test\", bundle_keys: [{}] }}\n",
        keys.join(", ")
    )
}

/// Commits one file on the current branch and pushes it.
fn commit(work: &Path, file: &str, text: &str) -> String {
    std::fs::write(work.join(file), text).unwrap();
    git(work, &["add", "."]);
    git(work, &["commit", "-qm", "change"]);
    git(work, &["push", "-q", "-f", "origin", "HEAD"]);
    git(work, &["rev-parse", "HEAD"])
}

struct World {
    app: App,
    gh: StubGithub,
    work: PathBuf,
    /// The head of PR 1, `feat/x`.
    head: String,
    device: Device,
    _dir: tempfile::TempDir,
}

struct Device {
    key: SecretKey,
    id: String,
}

fn org_yml(stage: &str, spot: u8, rest: &str) -> String {
    format!("name: acme\nstage: {stage}\nspot_check_percent: {spot}\nallow: [[npm]]\n{rest}")
}

/// An enforced policy without spot checks.
fn world() -> World {
    world_with(&org_yml("enforce", 0, CHECKS))
}

/// A server with the App on `acme/app`, policy version 7, one device, and PR 1 by `alice`.
fn world_with(org_yml: &str) -> World {
    world_on(StubGithub::start(), test_app(), org_yml)
}

fn world_on(gh: StubGithub, mut app: App, org_yml: &str) -> World {
    let template = template();
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template.dir.path(), dir.path());
    gh.set_time(START);
    gh.add_repo(SLUG, &dir.path().join("app.git"));
    app.urls.github_api = gh.api_url();
    app.urls.github = gh.url();
    Credentials {
        app_id: gh.app_id(),
        client_id: gh.client_id().into(),
        slug: "preci-stub".into(),
        private_key: gh.private_key_pem().into(),
        webhook_secret: gh.webhook_secret().into(),
    }
    .save(app.store.as_ref())
    .unwrap();
    gh.open_pr(SLUG, "feat/x", "alice", false);
    let world = World {
        device: Device::new(&app),
        app,
        gh,
        work: dir.path().join("work"),
        head: template.head.clone(),
        _dir: dir,
    };
    world.publish(7, org_yml);
    world
}

impl Device {
    fn new(app: &App) -> Self {
        let (key, _) = device_session(app);
        let rows = app.store.query(
            "SELECT id FROM devices WHERE public_key = $1",
            &vals![key.public().to_string()],
        );
        let id = rows.unwrap()[0].text("id").unwrap().to_string();
        Self { key, id }
    }
}

fn files(org_yml: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("org.yml".to_string(), org_yml.to_string())])
}

impl World {
    fn publish(&self, version: u64, org_yml: &str) {
        self.publish_signed(version, org_yml, &template().key);
    }

    /// Stores a bundle as the publish route does.
    fn publish_signed(&self, version: u64, org_yml: &str, key: &SecretKey) {
        let now = self.app.clock.now();
        let payload = BundlePayload {
            schema: BUNDLE_SCHEMA,
            org: "acme".into(),
            server: None,
            version,
            issued_at: now,
            expires_at: now + 30 * DAY,
            source_commit: "2".repeat(40),
            files: files(org_yml),
        };
        let public = key.public().to_string();
        let store = &self.app.store;
        store
            .exec(
                "INSERT INTO bundle_keys (public_key, created_at) VALUES ($1, $2) ON CONFLICT DO NOTHING",
                &vals![&public, now],
            )
            .unwrap();
        store
            .exec(
                "INSERT INTO bundles (version, envelope, public_key, source_commit, issued_at, \
                 expires_at, published_at) VALUES ($1, $2, $3, $4, $5, $6, $5)",
                &vals![
                    version as i64,
                    serde_json::to_string(&sign_bundle(&payload, key)).unwrap(),
                    &public,
                    "2".repeat(40),
                    now,
                    now + 30 * DAY
                ],
            )
            .unwrap();
    }

    /// A passing Linux run of `sha` under the policy `org_yml` and version `version`.
    fn run(&self, device: &Device, sha: &str, version: u64, org_yml: &str) -> RunPredicate {
        let set = PolicySet::from_files(&files(org_yml)).unwrap();
        let base = parse_config(&template().preci_yml).unwrap();
        let policy = effective(&set, &RepoName::parse(REPO).unwrap(), &base).unwrap();
        RunPredicate {
            nonce: String::new(),
            device_id: device.id.clone(),
            base_commit: template().main.clone(),
            tree: git(&self.work, &["rev-parse", &format!("{sha}^{{tree}}")]),
            config_hash: policy.hash(),
            config_format: CONFIG_FORMAT,
            bundle_version: version,
            compliance: Compliance::Compliant,
            result: RunResult::Passed,
            checks: policy
                .config
                .checks
                .iter()
                .map(|(name, def)| CheckOutcome {
                    name: name.clone(),
                    status: Outcome::Passed,
                    required: def.required,
                    duration_ms: 5,
                    eval: None,
                    quarantined: vec![],
                    toolchain: None,
                })
                .collect(),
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

    /// Stores a signed result as intake does.
    fn submit(&self, device: &Device, sha: &str, run: &RunPredicate) {
        let rows = self
            .app
            .store
            .query("SELECT COUNT(*) AS n FROM attestations", &[]);
        let run = RunPredicate {
            nonce: format!("{:064x}", rows.unwrap()[0].int("n").unwrap()),
            ..run.clone()
        };
        let envelope = sign_run(REPO, sha, &run, &device.key);
        self.app
            .store
            .exec(
                "INSERT INTO attestations (repo, sha, device_id, nonce, bundle_version, compliance, \
                 result, envelope, digest, received_at) VALUES ($1, $2, $3, $4, $5, 'x', 'x', $6, '', $7)",
                &vals![
                    REPO,
                    sha,
                    &device.id,
                    &run.nonce,
                    run.bundle_version as i64,
                    serde_json::to_string(&envelope).unwrap(),
                    self.app.clock.now()
                ],
            )
            .unwrap();
    }

    /// A good result for the head under the policy `org_yml`, version 7.
    fn submit_pass(&self, org_yml: &str) {
        let run = self.run(&self.device, &self.head, 7, org_yml);
        self.submit(&self.device, &self.head, &run);
    }

    /// A Linux run covers the only leg, so that no hosted job is needed.
    fn linux_only() -> String {
        org_yml("enforce", 0, &linux_checks())
    }

    fn evaluate(&self) {
        evaluate(&self.app, REPO, &self.head).unwrap();
    }

    fn pass_time(&self, seconds: i64) {
        advance(&self.app, seconds);
        self.gh.set_time(self.app.clock.now());
    }

    fn checks_at(&self, sha: &str) -> Vec<StubCheckRun> {
        self.gh.check_runs(SLUG, sha)
    }

    /// The one check run on the head: its conclusion, or its status while it has none.
    fn state(&self) -> String {
        let checks = self.checks_at(&self.head);
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].name, "preci/verified");
        let check = checks[0].clone();
        check.conclusion.unwrap_or(check.status)
    }

    fn column(&self, table: &str, column: &str, sha: &str) -> Option<i64> {
        let rows = self.app.store.query(
            &format!("SELECT {column} AS v FROM {table} WHERE repo = $1 AND sha = $2"),
            &vals![REPO, sha],
        );
        rows.unwrap()
            .first()
            .and_then(|row| row.opt_int("v").unwrap())
    }

    fn suspended(&self, device: &Device) -> bool {
        let rows = self.app.store.query(
            "SELECT suspended_at, suspended_reason FROM devices WHERE id = $1",
            &vals![&device.id],
        );
        let row = &rows.unwrap()[0];
        let suspended = row.opt_int("suspended_at").unwrap().is_some();
        assert_eq!(
            suspended,
            row.opt_text("suspended_reason").unwrap().is_some()
        );
        suspended
    }

    fn restore(&self, device: &Device) {
        self.app
            .store
            .exec(
                "UPDATE devices SET suspended_at = NULL, suspended_reason = NULL WHERE id = $1",
                &vals![&device.id],
            )
            .unwrap();
    }

    /// Waiting jobs: (job, not_before, attempts).
    fn waiting(&self) -> Vec<(Job, i64, i64)> {
        let rows = self.app.store.query(
            "SELECT job, not_before, attempts FROM jobs WHERE state = 'pending' ORDER BY id",
            &[],
        );
        rows.unwrap()
            .iter()
            .map(|row| {
                (
                    serde_json::from_str(row.text("job").unwrap()).unwrap(),
                    row.int("not_before").unwrap(),
                    row.int("attempts").unwrap(),
                )
            })
            .collect()
    }

    fn run_jobs(&self) {
        self.app.jobs.run_due(&self.app).unwrap();
    }

    fn job(&self, sha: &str) -> Job {
        Job::Evaluate {
            repo: REPO.into(),
            sha: sha.into(),
        }
    }
}

fn linux_checks() -> String {
    CHECKS
        .lines()
        .filter(|line| !line.contains("windows"))
        .map(|line| format!("{line}\n"))
        .collect()
}

// ---- what is posted ---------------------------------------------------------

#[test]
fn verified_pass_costs_no_hosted_run() {
    let w = world_with(&World::linux_only());
    w.submit_pass(&World::linux_only());
    w.evaluate();
    assert_eq!(w.state(), "success");
    assert!(w.gh.dispatched(SLUG).is_empty());
    let check = &w.checks_at(&w.head)[0];
    assert_eq!(check.app_id, w.gh.app_id());
    assert!(check.summary.contains("doesn't prove the run was honest"));
    let row = &w.app.store.query("SELECT * FROM heads", &[]).unwrap()[0];
    assert_eq!(row.text("decision").unwrap(), "success");
    assert_eq!(row.text("branch").unwrap(), "feat/x");
    assert_eq!(row.text("author").unwrap(), "alice");
    assert_eq!(row.int("pr").unwrap(), 1);
    let detail = row.text("decision_detail").unwrap();
    assert!(!detail.contains(['`', '\\']), "plain text: {detail}");
}

#[test]
fn a_result_that_cannot_count_is_a_failure() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    let good = w.run(&w.device, &w.head, 7, &policy);
    let bad = [
        RunPredicate {
            tree: "4".repeat(40),
            ..good.clone()
        },
        RunPredicate {
            config_hash: "abc".into(),
            ..good.clone()
        },
        RunPredicate {
            compliance: Compliance::Modified,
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
    ];
    for run in bad {
        w.submit(&w.device, &w.head, &run);
        w.evaluate();
        assert_eq!(w.state(), "failure", "{run:?}");
    }
    // It stays that way after the window, and the next good result fixes it.
    w.pass_time(3600);
    w.evaluate();
    assert_eq!(w.state(), "failure");
    assert!(w.gh.dispatched(SLUG).is_empty());
    w.submit(&w.device, &w.head, &good);
    w.evaluate();
    assert_eq!(w.state(), "success");
}

#[test]
fn a_device_revoked_later_does_not_count() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.submit_pass(&policy);
    w.evaluate();
    assert_eq!(w.state(), "success");
    w.app
        .store
        .exec("UPDATE devices SET revoked_at = $1", &vals![START])
        .unwrap();
    w.evaluate();
    assert_eq!(w.state(), "failure");
}

#[test]
fn never_posts_neutral_or_skipped() {
    for how in ["skipped", "neutral", "cancelled"] {
        let w = world();
        w.evaluate();
        assert_eq!(w.state(), "in_progress");
        w.pass_time(900);
        w.evaluate();
        let run = w.gh.dispatched(SLUG)[0].id;
        w.gh.finish_run(run, &[(UBUNTU, how, 5), (WINDOWS, how, 5)]);
        w.evaluate();
        assert_eq!(w.state(), "failure", "{how}");
    }
}

#[test]
fn evaluate_twice_posts_once() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.submit_pass(&policy);
    w.evaluate();
    w.evaluate();
    let posts = w.gh.requests();
    let posts = posts
        .iter()
        .filter(|r| r.method != "GET" && r.path.contains("check-runs"));
    assert_eq!(posts.count(), 1);
}

#[test]
fn two_evaluations_at_once_agree_in_the_end() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.submit_pass(&policy);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| w.evaluate());
        }
    });
    w.run_jobs();
    // GitHub counts the newest check run of a name.
    let newest = w
        .checks_at(&w.head)
        .into_iter()
        .max_by_key(|c| c.id)
        .unwrap();
    assert_eq!(newest.conclusion.as_deref(), Some("success"));
    assert_eq!(
        w.column("heads", "check_run_id", &w.head),
        Some(newest.id as i64)
    );
    // A later change reaches that one.
    w.app
        .store
        .exec("UPDATE devices SET revoked_at = $1", &vals![START])
        .unwrap();
    w.evaluate();
    let newest = w
        .checks_at(&w.head)
        .into_iter()
        .max_by_key(|c| c.id)
        .unwrap();
    assert_eq!(newest.conclusion.as_deref(), Some("failure"));
}

#[test]
fn old_head_result_does_not_cover_new_head() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.submit_pass(&policy);
    w.evaluate();
    let new = commit(&w.work, "a.txt", "three");
    evaluate(&w.app, REPO, &new).unwrap();
    let checks = w.checks_at(&new);
    assert_eq!(checks[0].status, "in_progress");
    // The old head has no PR any more.
    w.evaluate();
    assert!(w.column("heads", "closed_at", &w.head).is_some());
}

#[test]
fn guard_flags_wait_for_an_owner() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    let mut run = w.run(&w.device, &w.head, 7, &policy);
    run.guard = vec![GuardFlag {
        rule: GuardRule::SkipMarkerAdded,
        file: Some("a_@team.test.ts".into()),
        line: Some(1),
        message: String::new(),
    }];
    w.submit(&w.device, &w.head, &run);
    w.evaluate();
    assert_eq!(w.state(), "action_required");
    let summary = &w.checks_at(&w.head)[0].summary;
    assert!(summary.contains(r"a\_&#64;team.test.ts"), "{summary}");
    // Nobody can approve before there is a CODEOWNERS file.
    assert!(summary.ends_with(".github/CODEOWNERS`"), "{summary}");
    git(&w.work, &["checkout", "-q", "main"]);
    commit(&w.work, "CODEOWNERS", "* @carol\n");
    w.evaluate();
    let summary = &w.checks_at(&w.head)[0].summary;
    assert!(
        summary.ends_with("`gh pr edit --add-label preci-override`"),
        "{summary}"
    );
}

#[test]
fn an_owner_approves_a_flag_on_every_pr_of_the_commit() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    git(&w.work, &["checkout", "-q", "main"]);
    commit(&w.work, "CODEOWNERS", "* @alice @carol\n");
    for login in ["alice", "carol"] {
        w.gh.set_permission(SLUG, login, "write");
    }
    let mut run = w.run(&w.device, &w.head, 7, &policy);
    run.guard = vec![GuardFlag {
        rule: GuardRule::SkipMarkerAdded,
        file: Some("a.test.ts".into()),
        line: Some(1),
        message: String::new(),
    }];
    w.submit(&w.device, &w.head, &run);
    // Alice wrote PR 1, so she approves the same commit in somebody else's PR.
    let other = w.gh.open_pr(SLUG, "feat/x", "bob", false);
    w.gh.review(SLUG, other, "alice", "APPROVED");
    w.evaluate();
    assert_eq!(w.state(), "action_required");
    let summary = &w.checks_at(&w.head)[0].summary;
    assert!(
        summary.contains("a.test.ts needs the approval of &#64;alice or &#64;carol"),
        "{summary}"
    );
    w.gh.review(SLUG, 1, "carol", "APPROVED");
    w.evaluate();
    assert_eq!(w.state(), "success");
}

// ---- hosted runs ------------------------------------------------------------

#[test]
fn window_expiry_dispatches_every_leg_once() {
    let w = world();
    w.evaluate();
    assert_eq!(w.waiting(), [(w.job(&w.head), START + 900, 0)]);
    assert!(w.gh.dispatched(SLUG).is_empty());
    w.pass_time(900);
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| w.evaluate());
        }
    });
    w.evaluate();
    let runs = w.gh.dispatched(SLUG);
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].r#ref, "feat/x");
    assert_eq!(
        runs[0].inputs["preci_legs"],
        r#"{"test":["ubuntu-latest","windows-latest"]}"#
    );
    w.gh.finish_run(
        runs[0].id,
        &[(UBUNTU, "success", 61), (WINDOWS, "success", 9)],
    );
    w.evaluate();
    let newest = w
        .checks_at(&w.head)
        .into_iter()
        .max_by_key(|c| c.id)
        .unwrap();
    assert_eq!(newest.conclusion.as_deref(), Some("success"));
    // What the savings are worked out from.
    let rows = w
        .app
        .store
        .query(
            "SELECT job, leg, conclusion, seconds FROM hosted_jobs ORDER BY leg",
            &[],
        )
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text("job").unwrap(), "ci.yml/test");
    assert_eq!(rows[0].text("leg").unwrap(), "\"ubuntu-latest\"");
    assert_eq!(rows[0].text("conclusion").unwrap(), "success");
    assert_eq!(rows[0].int("seconds").unwrap(), 61);
}

#[test]
fn only_uncovered_legs_are_dispatched() {
    let w = world();
    w.submit_pass(&org_yml("enforce", 0, CHECKS));
    w.evaluate();
    assert_eq!(w.state(), "in_progress");
    let runs = w.gh.dispatched(SLUG);
    assert_eq!(
        runs[0].inputs["preci_legs"],
        r#"{"test":["windows-latest"]}"#
    );
    // Another submission changes nothing about what runs already.
    let mut run = w.run(&w.device, &w.head, 7, &org_yml("enforce", 0, CHECKS));
    run.platform.os = Os::Windows;
    w.submit(&w.device, &w.head, &run);
    w.evaluate();
    let runs = w.gh.dispatched(SLUG);
    assert_eq!(runs.len(), 2);
    assert_eq!(
        runs[1].inputs["preci_legs"],
        r#"{"test":["ubuntu-latest"]}"#
    );
}

#[test]
fn foreign_run_ignored() {
    let w = world();
    w.pass_time(1);
    let run =
        w.gh.start_run(SLUG, "ci.yml", "feat/x", "mallory", "workflow_dispatch");
    w.gh.finish_run(run, &[(UBUNTU, "success", 5), (WINDOWS, "success", 5)]);
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    assert_eq!(w.state(), "in_progress");
    assert_eq!(w.gh.dispatched(SLUG).len(), 1);
}

#[test]
fn run_at_other_sha_ignored() {
    let w = world();
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    let old_run = w.gh.dispatched(SLUG)[0].id;
    // The branch moved before the run started.
    let new = commit(&w.work, "a.txt", "three");
    w.gh.set_run_head(old_run, &new);
    w.gh.finish_run(old_run, &[(UBUNTU, "success", 5), (WINDOWS, "success", 5)]);
    w.evaluate();
    assert_eq!(w.gh.dispatched(SLUG).len(), 1, "the old head is over");
    evaluate(&w.app, REPO, &new).unwrap();
    assert_eq!(w.checks_at(&new)[0].status, "in_progress");
    w.pass_time(900);
    evaluate(&w.app, REPO, &new).unwrap();
    let runs = w.gh.dispatched(SLUG);
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].head_sha, new);
    assert_eq!(w.checks_at(&new)[0].status, "in_progress");
}

#[test]
fn a_run_at_another_commit_is_replaced_while_the_head_stays() {
    let w = world();
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    let run = w.gh.dispatched(SLUG)[0].id;
    w.gh.set_run_head(run, &template().main);
    w.gh.finish_run(run, &[(UBUNTU, "success", 5), (WINDOWS, "success", 5)]);
    w.evaluate();
    assert_eq!(w.state(), "in_progress");
    assert_eq!(w.gh.dispatched(SLUG).len(), 2);
}

#[test]
fn a_changed_workflow_is_not_started_without_an_owner() {
    let mut w = world();
    let edited = WORKFLOW.replace("npm test", "exit 0");
    w.head = commit(&w.work, ".github/workflows/ci.yml", &edited);
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    assert_eq!(w.state(), "action_required");
    assert!(w.gh.dispatched(SLUG).is_empty());
}

#[test]
fn a_fork_is_never_dispatched() {
    let mut w = world();
    git(&w.work, &["checkout", "-q", "-b", "theirs"]);
    w.head = commit(&w.work, "b.txt", "theirs");
    w.gh.open_pr(SLUG, "theirs", "mallory", true);
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    assert_eq!(w.state(), "action_required");
    assert!(w.gh.dispatched(SLUG).is_empty());
}

#[test]
fn a_workflow_that_cannot_start_is_explained() {
    let w = world_with(&org_yml(
        "enforce",
        0,
        &CHECKS.replace("ci.yml", "gone.yml"),
    ));
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    assert_eq!(w.state(), "action_required");
    let summary = &w.checks_at(&w.head)[0].summary;
    assert!(summary.contains("gone.yml"), "{summary}");
    assert!(summary.ends_with("`preci policy workflows`"), "{summary}");
}

#[test]
fn a_lost_dispatch_is_tried_again() {
    let w = world();
    w.evaluate();
    w.pass_time(900);
    w.gh.fail_next("dispatches", 502);
    evaluate(&w.app, REPO, &w.head).unwrap_err();
    // It may have started, so it isn't started again at once.
    w.evaluate();
    assert!(w.gh.dispatched(SLUG).is_empty());
    assert_eq!(w.state(), "in_progress");
    w.pass_time(600);
    w.evaluate();
    assert_eq!(w.gh.dispatched(SLUG).len(), 1);
}

// ---- spot checks ------------------------------------------------------------

fn spot_policy() -> String {
    org_yml("enforce", 100, &linux_checks())
}

#[test]
fn spot_check_waits_for_hosted() {
    let w = world_with(&spot_policy());
    w.submit_pass(&spot_policy());
    w.evaluate();
    assert_eq!(w.state(), "in_progress");
    let run = w.gh.dispatched(SLUG)[0].id;
    w.gh.finish_run(run, &[(UBUNTU, "success", 5)]);
    w.evaluate();
    assert_eq!(w.state(), "success");
    assert!(!w.suspended(&w.device));
}

#[test]
fn spot_pick_happens_after_submission_and_sticks() {
    let w = world_with(&spot_policy());
    w.evaluate();
    let drawn = |w: &World| w.column("heads", "spot_check", &w.head);
    assert_eq!(drawn(&w), None, "nobody can know it before submitting");
    let mut failed = w.run(&w.device, &w.head, 7, &spot_policy());
    failed.result = RunResult::Failed;
    w.submit(&w.device, &w.head, &failed);
    w.evaluate();
    assert_eq!(drawn(&w), None);
    w.submit_pass(&spot_policy());
    w.evaluate();
    assert_eq!(drawn(&w), Some(1));
    // Neither another submission nor another rate draws again.
    w.publish(8, &org_yml("enforce", 0, &linux_checks()));
    w.submit_pass(&spot_policy());
    w.evaluate();
    assert_eq!(drawn(&w), Some(1));
    assert_eq!(w.state(), "in_progress");
    assert_eq!(w.gh.dispatched(SLUG).len(), 1);
}

#[test]
fn disagreement_suspends_device() {
    let w = world_with(&spot_policy());
    w.submit_pass(&spot_policy());
    w.evaluate();
    let run = w.gh.dispatched(SLUG)[0].id;
    // A later failed result doesn't hide the claim.
    let mut failed = w.run(&w.device, &w.head, 7, &spot_policy());
    failed.result = RunResult::Failed;
    w.submit(&w.device, &w.head, &failed);
    let bystander = Device::new(&w.app);
    w.gh.finish_run(run, &[(UBUNTU, "failure", 5)]);
    w.evaluate();
    assert_eq!(w.state(), "failure");
    assert!(w.suspended(&w.device));
    assert!(!w.suspended(&bystander));
}

#[test]
fn a_cancelled_spot_check_suspends_nobody() {
    let w = world_with(&spot_policy());
    w.submit_pass(&spot_policy());
    w.evaluate();
    let run = w.gh.dispatched(SLUG)[0].id;
    w.gh.finish_run(run, &[(UBUNTU, "cancelled", 5)]);
    w.evaluate();
    assert_eq!(w.state(), "failure");
    assert!(!w.suspended(&w.device));
}

#[test]
fn restored_device_can_verify() {
    let mut w = world_with(&spot_policy());
    w.submit_pass(&spot_policy());
    w.evaluate();
    let run = w.gh.dispatched(SLUG)[0].id;
    w.gh.finish_run(run, &[(UBUNTU, "failure", 5)]);
    w.evaluate();
    assert!(w.suspended(&w.device));
    w.restore(&w.device);
    // The old commit still fails, and doesn't suspend the device again.
    w.evaluate();
    assert_eq!(w.state(), "failure");
    assert!(!w.suspended(&w.device));
    w.head = commit(&w.work, "a.txt", "fixed");
    w.submit_pass(&spot_policy());
    w.evaluate();
    let run = w.gh.dispatched(SLUG)[1].id;
    w.gh.finish_run(run, &[(UBUNTU, "success", 5)]);
    w.evaluate();
    assert_eq!(w.state(), "success");
}

// ---- GitHub in trouble, and webhooks that never came ------------------------

#[test]
fn github_down_keeps_last_state_and_retries() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.evaluate();
    w.submit_pass(&policy);
    let job = w.job(&w.head);
    w.app
        .jobs
        .push(w.app.store.as_ref(), job.clone(), START)
        .unwrap();
    w.gh.fail_next("/pulls", 503);
    w.run_jobs();
    assert_eq!(w.state(), "in_progress");
    assert_eq!(w.waiting(), [(job, START + 10, 1)]);
    w.pass_time(10);
    w.run_jobs();
    assert_eq!(w.state(), "success");
}

#[test]
fn a_commit_that_is_not_on_github_yet_waits_for_its_push() {
    let w = world();
    std::fs::write(w.work.join("a.txt"), "unpushed").unwrap();
    git(&w.work, &["commit", "-qam", "unpushed"]);
    let sha = git(&w.work, &["rev-parse", "HEAD"]);
    let run = w.run(&w.device, &sha, 7, &org_yml("enforce", 0, CHECKS));
    w.submit(&w.device, &sha, &run);
    // Trying again would only cost requests: the push tells the server, or the next sweep does.
    evaluate(&w.app, REPO, &sha).unwrap();
    assert!(w.waiting().is_empty());
    git(&w.work, &["push", "-q", "origin", "HEAD"]);
    evaluate(&w.app, REPO, &sha).unwrap();
    assert_eq!(w.checks_at(&sha).len(), 1);
}

#[test]
fn missed_webhook_is_caught_by_sweep() {
    let w = world();
    w.evaluate();
    w.pass_time(900);
    w.run_jobs();
    // The stub has no webhook target, so nobody tells the server.
    let run = w.gh.dispatched(SLUG)[0].id;
    w.gh.finish_run(run, &[(UBUNTU, "success", 5), (WINDOWS, "success", 5)]);
    w.pass_time(300);
    w.run_jobs();
    assert_eq!(w.state(), "in_progress");
    sweep(&w.app).unwrap();
    w.run_jobs();
    assert_eq!(w.state(), "success");
}

#[test]
fn lost_synchronize_webhook_is_caught_by_sweep() {
    let w = world();
    w.evaluate();
    let new = commit(&w.work, "a.txt", "three");
    sweep(&w.app).unwrap();
    w.run_jobs();
    assert_eq!(w.checks_at(&new)[0].status, "in_progress");
    assert!(w.column("heads", "closed_at", &w.head).is_some());
    assert!(w.column("heads", "closed_at", &new).is_none());
    w.pass_time(900);
    w.run_jobs();
    let runs = w.gh.dispatched(SLUG);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].head_sha, new);
}

#[test]
fn sweep_reads_every_page_and_fails_when_one_does() {
    let w = world();
    w.evaluate();
    // A second PR on a branch of its own, behind 100 others with the same head.
    git(&w.work, &["checkout", "-q", "-b", "last"]);
    let last = commit(&w.work, "b.txt", "last");
    for _ in 0..100 {
        w.gh.open_pr(SLUG, "feat/x", "bob", true);
    }
    w.gh.open_pr(SLUG, "last", "carol", true);
    let before = w.gh.requests().len();
    sweep(&w.app).unwrap();
    let pages = w.gh.requests()[before..]
        .iter()
        .filter(|r| r.path.ends_with("/pulls"))
        .count();
    assert_eq!(pages, 2, "one listing for the repo");
    let jobs: Vec<Job> = w.waiting().into_iter().map(|(job, ..)| job).collect();
    assert!(jobs.contains(&w.job(&last)), "forks and page 2 are seen");
    w.gh.fail_next("/pulls", 502);
    sweep(&w.app).unwrap_err();
    assert!(w.column("heads", "closed_at", &w.head).is_none());
}

#[test]
fn sweep_does_not_forget_failed_tries() {
    let w = world();
    w.evaluate();
    let job = w.job(&w.head);
    w.app
        .jobs
        .push(w.app.store.as_ref(), job.clone(), START)
        .unwrap();
    w.gh.fail_next("/pulls", 503);
    w.run_jobs();
    let failing = [(job, START + 10, 1)];
    assert_eq!(w.waiting(), failing);
    sweep(&w.app).unwrap();
    assert_eq!(w.waiting(), failing);
}

#[test]
fn passed_heads_are_not_read_by_every_sweep() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.submit_pass(&policy);
    w.evaluate();
    // The policy is new for the first sweeps.
    w.pass_time(3600);
    sweep(&w.app).unwrap();
    w.app.store.exec("DELETE FROM jobs", &[]).unwrap();
    let mut looked = 0;
    for _ in 0..11 {
        w.pass_time(300);
        sweep(&w.app).unwrap();
        looked += w
            .waiting()
            .iter()
            .filter(|(_, at, _)| *at <= w.app.clock.now())
            .count();
        w.app.store.exec("DELETE FROM jobs", &[]).unwrap();
    }
    assert_eq!(looked, 1, "once an hour");
}

// ---- policy -----------------------------------------------------------------

#[test]
fn draft_stage_posts_nothing() {
    let policy = org_yml("draft", 0, CHECKS);
    let w = world_with(&policy);
    w.submit_pass(&policy);
    w.evaluate();
    w.pass_time(3600);
    w.evaluate();
    sweep(&w.app).unwrap();
    assert!(w.checks_at(&w.head).is_empty());
    assert!(w.gh.requests().is_empty(), "a draft costs no requests");
}

#[test]
fn a_repo_without_an_org_block_is_left_alone() {
    let mut w = world();
    git(&w.work, &["checkout", "-q", "main"]);
    commit(&w.work, ".preci.yml", "version: 1\n");
    git(&w.work, &["checkout", "-q", "feat/x"]);
    w.head = commit(&w.work, "a.txt", "three");
    w.evaluate();
    w.pass_time(3600);
    w.evaluate();
    assert!(w.checks_at(&w.head).is_empty());
    assert!(w.gh.dispatched(SLUG).is_empty());
}

#[test]
fn report_stage_title_says_report_only() {
    let policy = org_yml("report", 100, &linux_checks());
    let w = world_with(&policy);
    w.evaluate();
    let title = |w: &World| w.checks_at(&w.head)[0].title.clone();
    assert!(title(&w).starts_with("Report only: "), "{}", title(&w));
    w.submit_pass(&policy);
    w.evaluate();
    assert_eq!(
        w.state(),
        "success",
        "no spot check while nothing is enforced"
    );
    assert_eq!(title(&w), "Report only: verified");
}

#[test]
fn report_stage_reads_ordinary_runs() {
    let report = org_yml("report", 0, CHECKS);
    let w = world_with(&report);
    let run =
        w.gh.start_run(SLUG, "ci.yml", "feat/x", "alice", "pull_request");
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    assert_eq!(w.state(), "in_progress");
    w.gh.finish_run(run, &[(UBUNTU, "success", 5), (WINDOWS, "success", 5)]);
    w.evaluate();
    assert_eq!(w.state(), "success");
    assert!(w.gh.dispatched(SLUG).is_empty());
    // The same run means nothing once the policy is enforced.
    w.pass_time(1);
    w.publish(8, &org_yml("enforce", 0, CHECKS));
    w.evaluate();
    assert_eq!(w.state(), "in_progress");
    assert_eq!(w.gh.dispatched(SLUG).len(), 1);
}

#[test]
fn report_stage_shows_a_hosted_failure_despite_a_local_pass() {
    let policy = org_yml("report", 0, &linux_checks());
    let w = world_with(&policy);
    w.submit_pass(&policy);
    let run =
        w.gh.start_run(SLUG, "ci.yml", "feat/x", "alice", "pull_request");
    w.gh.finish_run(run, &[(UBUNTU, "failure", 5)]);
    w.evaluate();
    assert_eq!(w.state(), "failure");
    assert!(!w.suspended(&w.device), "report blocks nobody");
}

/// A stricter policy: one more required check.
fn stricter() -> String {
    let more = linux_checks().replace("hosted:", "  scan: { run: [npm, audit] }\nhosted:");
    org_yml("enforce", 0, &more)
}

#[test]
fn new_bundle_does_not_flip_passed_heads() {
    let policy = World::linux_only();
    // Once passed by a local result, once by hosted CI.
    for submitted in [true, false] {
        let w = world_with(&policy);
        if submitted {
            w.submit_pass(&policy);
        }
        w.evaluate();
        if !submitted {
            w.pass_time(900);
            w.evaluate();
            let run = w.gh.dispatched(SLUG)[0].id;
            w.gh.finish_run(run, &[(UBUNTU, "success", 5)]);
            w.evaluate();
        }
        assert_eq!(w.state(), "success");
        w.pass_time(60);
        w.publish(8, &stricter());
        w.evaluate();
        assert_eq!(w.state(), "success", "submitted: {submitted}");
        // Also after the policy expired.
        w.pass_time(40 * DAY);
        w.evaluate();
        assert_eq!(w.state(), "success", "submitted: {submitted}");
    }
}

#[test]
fn the_hash_comes_from_the_version_the_run_names() {
    let w = world_with(&World::linux_only());
    w.publish(8, &stricter());
    let run = w.run(&w.device, &w.head, 8, &stricter());
    w.submit(&w.device, &w.head, &run);
    w.evaluate();
    assert_eq!(w.state(), "success");
    // The checks of version 8 with the name of version 7.
    let run = RunPredicate {
        bundle_version: 7,
        ..run
    };
    w.submit(&w.device, &w.head, &run);
    w.evaluate();
    assert_eq!(w.state(), "failure");
}

#[test]
fn a_new_head_is_judged_by_the_new_bundle() {
    let mut w = world_with(&World::linux_only());
    w.publish(8, &stricter());
    w.head = commit(&w.work, "a.txt", "three");
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    let run = w.gh.dispatched(SLUG)[0].id;
    w.gh.finish_run(run, &[(UBUNTU, "success", 5)]);
    w.evaluate();
    assert_eq!(w.state(), "action_required", "nothing has run `scan`");
}

#[test]
fn an_expired_policy_verifies_nothing_new() {
    let w = world();
    w.pass_time(31 * DAY);
    w.evaluate();
    assert_eq!(w.state(), "action_required");
    assert!(w.gh.dispatched(SLUG).is_empty());
}

#[test]
fn a_policy_signed_with_another_key_is_refused() {
    // A leaked or retired key: registered on the server, no longer listed by the repo.
    let policy = World::linux_only();
    let w = world_with(&policy);
    let lax = org_yml("enforce", 0, "checks:\n  ok: { run: [npm, version] }\n");
    let leaked = SecretKey::generate();
    w.publish_signed(8, &lax, &leaked);
    let run = w.run(&w.device, &w.head, 8, &lax);
    w.submit(&w.device, &w.head, &run);
    w.evaluate();
    assert_eq!(w.state(), "action_required");
    let summary = &w.checks_at(&w.head)[0].summary;
    assert!(summary.contains("version 8 isn't signed"), "{summary}");
    // A newer good one doesn't make version 8 count.
    w.publish(9, &policy);
    w.evaluate();
    assert_eq!(w.state(), "action_required");
}

#[test]
fn a_revoked_signing_key_takes_the_green_back() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.submit_pass(&policy);
    w.evaluate();
    assert_eq!(w.state(), "success");
    w.pass_time(3600);
    // Nothing else is published, then a good policy is.
    for republished in [false, true] {
        if republished {
            // The repo lists only the revoked key, so the new one isn't trusted either.
            w.publish_signed(8, &policy, &SecretKey::generate());
        } else {
            w.app
                .store
                .exec(
                    "UPDATE bundle_keys SET revoked_at = $1",
                    &vals![w.app.clock.now()],
                )
                .unwrap();
        }
        sweep(&w.app).unwrap();
        w.run_jobs();
        assert_eq!(w.state(), "action_required", "republished: {republished}");
    }
}

#[test]
fn trusted_keys_come_from_the_default_branch() {
    let mut w = world_with(&World::linux_only());
    let mine = SecretKey::generate();
    let lax = org_yml("enforce", 0, "checks:\n  ok: { run: [npm, version] }\n");
    w.publish_signed(8, &lax, &mine);
    // The PR adds its own key.
    let edited = preci_yml(&[template().key.public(), mine.public()]);
    w.head = commit(&w.work, ".preci.yml", &edited);
    let run = w.run(&w.device, &w.head, 8, &lax);
    w.submit(&w.device, &w.head, &run);
    w.evaluate();
    assert_eq!(w.state(), "action_required");
    // Removing a key on the default branch works at once, for open branches too.
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.submit_pass(&policy);
    w.evaluate();
    assert_eq!(w.state(), "success");
    git(&w.work, &["checkout", "-q", "main"]);
    commit(&w.work, ".preci.yml", &preci_yml(&[mine.public()]));
    w.evaluate();
    assert_eq!(w.state(), "action_required");
}

#[test]
fn a_policy_that_does_not_fit_the_repo_is_not_a_pass() {
    let mut w = world_with(&World::linux_only());
    git(&w.work, &["checkout", "-q", "main"]);
    let broken = format!(
        "{}checks:\n  a: {{ run: [x], depends_on: [nowhere] }}\n",
        template().preci_yml
    );
    commit(&w.work, ".preci.yml", &broken);
    git(&w.work, &["checkout", "-qb", "later"]);
    w.head = commit(&w.work, "c.txt", "c");
    w.gh.open_pr(SLUG, "later", "alice", false);
    w.submit_pass(&World::linux_only());
    w.evaluate();
    assert_eq!(w.state(), "action_required");
    assert!(w.checks_at(&w.head)[0].summary.contains("nowhere"));
}

// ---- starts without a run id ------------------------------------------------

/// A Postgres schema of its own, dropped at the end. `None` without `PRECI_TEST_POSTGRES_URL`.
struct PgSchema {
    admin: Arc<dyn Store>,
    name: String,
    url: DatabaseUrl,
}

impl PgSchema {
    fn create() -> Option<Self> {
        let base = std::env::var("PRECI_TEST_POSTGRES_URL")
            .ok()
            .filter(|url| !url.is_empty())?;
        let admin = open_postgres(&DatabaseUrl::new(&base)).expect("connect to the test Postgres");
        let name = format!("preci_evaluate_{}", std::process::id());
        admin.exec(&format!("CREATE SCHEMA {name}"), &[]).unwrap();
        let joiner = if base.contains('?') { '&' } else { '?' };
        let url = DatabaseUrl::new(&format!("{base}{joiner}options=-c%20search_path%3D{name}"));
        Some(Self { admin, name, url })
    }
}

impl Drop for PgSchema {
    fn drop(&mut self) {
        let sql = format!("DROP SCHEMA {} CASCADE", self.name);
        let _ = self.admin.exec(&sql, &[]);
    }
}

type Open<'a> = &'a dyn Fn() -> Arc<dyn Store>;

/// The server as it comes up on a database that is already there.
fn server_on(open: Open, now: i64) -> App {
    let urls = Urls::new("http://127.0.0.1:8787").unwrap();
    App::new(open(), Arc::new(ManualClock::new(now)), urls).unwrap()
}

impl World {
    fn restart(&mut self, open: Open) {
        let mut app = server_on(open, self.app.clock.now());
        app.urls = self.app.urls.clone();
        self.app = app;
    }

    /// Evaluates, and lets a minute pass once GitHub has started a run.
    fn evaluate_for_a_minute(&self) -> anyhow::Result<()> {
        let before = self.gh.dispatched(SLUG).len();
        std::thread::scope(|scope| {
            let call = scope.spawn(|| evaluate(&self.app, REPO, &self.head));
            while self.gh.dispatched(SLUG).len() == before && !call.is_finished() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            self.pass_time(60);
            call.join().unwrap()
        })
    }

    fn unanswered_starts(&self) -> i64 {
        let rows = self.app.store.query(
            "SELECT COUNT(*) AS n FROM hosted_starts WHERE sha = $1",
            &vals![&self.head],
        );
        rows.unwrap()[0].int("n").unwrap()
    }
}

/// With a wrong bot login no run is ever recognised. Each start costs the customer minutes.
fn unrecognised_starts_end(open: Open) {
    let gh = StubGithub::start_enterprise("3.19");
    gh.set_run_actor("renamed[bot]");
    let mut w = world_on(gh, server_on(open, START), &org_yml("enforce", 0, CHECKS));
    w.evaluate();
    w.pass_time(900);
    for n in 1..=3 {
        let result = w.evaluate_for_a_minute();
        assert_eq!(w.gh.dispatched(SLUG).len(), n);
        if n < 3 {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("ci.yml"), "{error}");
            w.restart(open);
            w.evaluate();
            assert_eq!(
                w.gh.dispatched(SLUG).len(),
                n,
                "the last one may still appear"
            );
            assert_eq!(w.state(), "in_progress");
            w.pass_time(540);
        } else {
            result.unwrap();
        }
    }
    let stopped = |w: &World| {
        assert_eq!(w.state(), "action_required");
        let summary = w.checks_at(&w.head)[0].summary.replace('\\', "");
        for part in [
            "started the workflow ci.yml 3 times",
            "could not recognise",
            "started by renamed[bot]",
            "started by preci-stub[bot]",
            "A new commit",
        ] {
            assert!(summary.contains(part), "no `{part}`: {summary}");
        }
        let next = format!("gh run list --workflow ci.yml --commit {}", w.head);
        assert!(summary.contains(&next), "{summary}");
    };
    stopped(&w);
    w.restart(open);
    for _ in 0..2 {
        w.pass_time(3600);
        w.evaluate();
        assert_eq!(w.gh.dispatched(SLUG).len(), 3);
        stopped(&w);
    }

    // A new commit starts from zero.
    w.gh.set_run_actor("preci-stub[bot]");
    w.head = commit(&w.work, "a.txt", "three");
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    assert_eq!(w.gh.dispatched(SLUG).len(), 4);
    assert_eq!(w.state(), "in_progress");
    assert_eq!(w.unanswered_starts(), 0);
}

#[test]
fn unrecognised_starts_end_after_three_and_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preci.db");
    unrecognised_starts_end(&|| open_sqlite(&path).unwrap());
}

#[test]
fn unrecognised_starts_end_on_postgres_too() {
    match PgSchema::create() {
        Some(schema) => unrecognised_starts_end(&|| open_postgres(&schema.url).unwrap()),
        None => eprintln!("PRECI_TEST_POSTGRES_URL is not set: skipped"),
    }
}

#[test]
fn starts_with_a_run_id_do_not_count() {
    let w = world();
    w.evaluate();
    w.pass_time(900);
    for n in 1..=5 {
        w.evaluate();
        let runs = w.gh.dispatched(SLUG);
        assert_eq!(runs.len(), n);
        // It ran at another commit, so the next evaluation starts one more.
        w.gh.set_run_head(runs[n - 1].id, &"0".repeat(40));
    }
    assert_eq!(w.unanswered_starts(), 0);
}

/// Nothing ran, so nothing was paid for.
#[test]
fn refused_starts_do_not_count() {
    let policy = org_yml("enforce", 0, CHECKS);
    let w = world_on(StubGithub::start_enterprise("3.19"), test_app(), &policy);
    w.evaluate();
    w.pass_time(900);
    // Before the start GitHub is asked for the branch.
    for (path, status) in [("branches/feat", 502), ("dispatches", 429)] {
        for _ in 0..4 {
            w.gh.fail_next(path, status);
            evaluate(&w.app, REPO, &w.head).unwrap_err();
            assert_eq!(w.unanswered_starts(), 0, "{path}");
        }
    }
    w.evaluate();
    assert_eq!(w.gh.dispatched(SLUG).len(), 1);
}
