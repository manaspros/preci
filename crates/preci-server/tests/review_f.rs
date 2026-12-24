//! Review F of the fixes for the Phase 2 security reviews: what it found open, and gaps that breaking
//! the code showed. The world is the one of evaluate.rs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use preci_attest::bundle::{BUNDLE_SCHEMA, BundlePayload, sign_bundle};
use preci_attest::keys::{PublicKey, SecretKey};
use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, Platform, RunPredicate, RunResult, sign_run,
};
use preci_core::config::{Os, parse_config};
use preci_core::policy::{PolicySet, effective};
use preci_core::repo_name::RepoName;
use preci_core::report::Compliance;
use preci_server::evaluate::{evaluate, sweep};
use preci_server::github::Credentials;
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

/// A server with the App on `acme/app`, policy version 7, one device, and PR 1 by `alice`.
fn world_with(org_yml: &str) -> World {
    let template = template();
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template.dir.path(), dir.path());
    let gh = StubGithub::start();
    gh.set_time(START);
    gh.add_repo(SLUG, &dir.path().join("app.git"));
    let mut app = test_app();
    app.urls.github_api = gh.url();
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
            base_commit: git(&self.work, &["merge-base", "main", sha]),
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
                    toolchain: None,
                    eval: None,
                    quarantined: vec![],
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

    fn run_jobs(&self) {
        self.app.jobs.run_due(&self.app).unwrap();
    }
}
fn linux_checks() -> String {
    CHECKS
        .lines()
        .filter(|line| !line.contains("windows"))
        .map(|line| format!("{line}\n"))
        .collect()
}

// ---- review F: helpers ------------------------------------------------------------------------

fn summary(w: &World) -> String {
    w.checks_at(&w.head)[0].summary.clone()
}

/// Merges a branch whose first commit changes `file` to `weak` (`None`: deletes it) and whose second
/// one puts it back, so that its pull request doesn't show the file. Returns the first commit.
fn hide_weak_version(w: &World, file: &str, weak: Option<&str>) -> String {
    git(&w.work, &["checkout", "-q", "main"]);
    let good = std::fs::read_to_string(w.work.join(file)).unwrap();
    git(&w.work, &["checkout", "-qb", "prep"]);
    let weakened = match weak {
        Some(text) => commit(&w.work, file, text),
        None => {
            git(&w.work, &["rm", "-q", file]);
            git(&w.work, &["commit", "-qm", "gone"]);
            std::fs::create_dir_all(w.work.join(file).parent().unwrap()).unwrap();
            git(&w.work, &["rev-parse", "HEAD"])
        }
    };
    commit(&w.work, file, &good);
    git(&w.work, &["checkout", "-q", "main"]);
    git(&w.work, &["merge", "-q", "--no-ff", "-m", "merge", "prep"]);
    git(&w.work, &["push", "-q", "origin", "main"]);
    assert_eq!(std::fs::read_to_string(w.work.join(file)).unwrap(), good);
    weakened
}

/// Commits `file` on main and pushes it. The work folder is on `back` afterwards.
fn on_main(w: &World, file: &str, text: &str, back: &str) {
    git(&w.work, &["checkout", "-q", "main"]);
    std::fs::create_dir_all(w.work.join(file).parent().unwrap()).unwrap();
    commit(&w.work, file, text);
    git(&w.work, &["checkout", "-q", back]);
}

/// A pull request that starts at the commit `from`.
fn attack_from(w: &mut World, from: &str) -> u64 {
    git(&w.work, &["checkout", "-qb", "attack", from]);
    w.head = commit(&w.work, "a.txt", "broken code");
    w.gh.open_pr(SLUG, "attack", "mallory", false)
}

/// Nobody sends a result, and every hosted run passes.
fn hosted_passes(w: &World) {
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    for run in w.gh.dispatched(SLUG) {
        w.gh.finish_run(run.id, &[(UBUNTU, "success", 5)]);
    }
    w.evaluate();
}

// ---- review F: what it found open -------------------------------------------------------------

/// C1 again, one step to the side: the script that the good workflow runs comes from the old commit.
/// The policy protects it, and the pull request shows no change of it.
#[test]
fn f2_a_weak_protected_file_from_an_old_side_commit() {
    let policy = org_yml(
        "enforce",
        0,
        &format!("protected: [\"tools/**\"]\n{}", linux_checks()),
    );
    let mut w = world_with(&policy);
    on_main(&w, "tools/test.sh", "npm test\n", "main");
    let weak = hide_weak_version(&w, "tools/test.sh", Some("exit 0\n"));
    attack_from(&mut w, &weak);
    hosted_passes(&w);
    let head_has = git(&w.work, &["show", "HEAD:tools/test.sh"]);
    assert_eq!(head_has, "exit 0");
    assert_ne!(w.state(), "success", "{}", summary(&w));
}

/// The same with a commit in which the tests are gone.
#[test]
fn f2_tests_missing_since_an_old_side_commit() {
    let policy = World::linux_only();
    let mut w = world_with(&policy);
    on_main(&w, "src/a.test.ts", "test('a', () => {})\n", "main");
    let weak = hide_weak_version(&w, "src/a.test.ts", None);
    attack_from(&mut w, &weak);
    w.submit_pass(&policy);
    w.evaluate();
    assert!(!w.work.join("src/a.test.ts").exists());
    assert_ne!(w.state(), "success", "{}", summary(&w));
}

/// An owner who approves sees the pull request's changes. The old workflow isn't among them.
#[test]
fn f3_an_approval_does_not_cover_a_workflow_the_diff_hides() {
    let mut w = world_with(&World::linux_only());
    on_main(&w, "CODEOWNERS", "* @carol\n", "main");
    let edited = WORKFLOW.replace("npm test", "exit 0");
    let weak = hide_weak_version(&w, ".github/workflows/ci.yml", Some(&edited));
    let pr = attack_from(&mut w, &weak);
    w.gh.set_permission(SLUG, "carol", "write");
    w.gh.review(SLUG, pr, "carol", "APPROVED");
    hosted_passes(&w);
    assert_ne!(w.state(), "success", "{}", summary(&w));
}

/// The check says to add a CODEOWNERS file. Whoever does that must see it work.
#[test]
fn f5_adding_codeowners_is_noticed_soon() {
    let policy = org_yml(
        "enforce",
        0,
        &format!("protected: [\"deploy/**\"]\n{}", linux_checks()),
    );
    let mut w = world_with(&policy);
    std::fs::create_dir_all(w.work.join("deploy")).unwrap();
    // The sweep looks at each commit in one turn of eleven. Take one whose turn comes late.
    let turn = (w.app.clock.now() + 3600) / 300;
    for n in 0.. {
        w.head = commit(&w.work, "deploy/run.sh", &format!("echo {n}"));
        let slot = w.head.bytes().map(i64::from).sum::<i64>();
        if (turn + slot) % 11 == 1 {
            break;
        }
    }
    w.gh.set_permission(SLUG, "carol", "write");
    w.gh.review(SLUG, 1, "carol", "APPROVED");
    w.submit_pass(&policy);
    w.evaluate();
    assert_eq!(w.state(), "action_required");
    assert!(summary(&w).contains("CODEOWNERS"), "{}", summary(&w));
    // The policy is new for the first sweeps.
    w.pass_time(3600);
    sweep(&w.app).unwrap();
    w.run_jobs();
    on_main(&w, ".github/CODEOWNERS", "* @carol\n", "feat/x");
    // What the webhook of that push queues.
    evaluate(&w.app, REPO, &git(&w.work, &["rev-parse", "main"])).unwrap();
    let mut minutes = 0;
    while w.state() != "success" && minutes < 90 {
        w.pass_time(300);
        sweep(&w.app).unwrap();
        w.run_jobs();
        minutes += 5;
    }
    assert!(minutes <= 10, "noticed after {minutes} minutes");
}

/// How much a commit costs that waits for a hosted run, for the report.
#[test]
fn f_requests_of_a_commit_that_waits_for_hosted_ci() {
    let w = world_with(&World::linux_only());
    w.evaluate();
    w.pass_time(3600);
    sweep(&w.app).unwrap();
    w.run_jobs();
    assert_eq!(w.state(), "in_progress");
    let before = w.gh.requests().len();
    for _ in 0..12 {
        w.pass_time(300);
        sweep(&w.app).unwrap();
        w.run_jobs();
    }
    let hour = w.gh.requests().len() - before;
    println!("{hour} requests an hour");
    assert!(hour <= 120, "{hour} requests an hour");
}

// ---- review F: breaks of the code that no other test noticed ----------------------------------

fn spot_policy(percent: u8) -> String {
    org_yml("enforce", percent, &linux_checks())
}

fn open_picks(w: &World) -> usize {
    let open = "SELECT pr FROM spot_picks WHERE done_at IS NULL";
    w.app.store.query(open, &[]).unwrap().len()
}

/// `c11` in review_c.rs has a policy that is old and expired. Each alone must be enough.
#[test]
fn a_result_kept_for_later_does_not_count_under_a_newer_policy() {
    let old = World::linux_only();
    let mut w = world_with(&old);
    git(&w.work, &["checkout", "-qb", "later"]);
    w.head = commit(&w.work, "a.txt", "kept for later");
    w.submit_pass(&old);
    w.pass_time(2 * DAY);
    let lint = "  lint: { run: [npm, run, lint] }\nhosted:";
    let newer = org_yml("enforce", 0, &linux_checks().replace("hosted:", lint));
    w.publish(8, &newer);
    w.gh.open_pr(SLUG, "later", "mallory", false);
    w.evaluate();
    assert_eq!(w.state(), "action_required", "{}", summary(&w));
    assert!(summary(&w).contains("no longer the newest"));
}

#[test]
fn a_result_under_an_expired_policy_does_not_count() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.evaluate();
    w.pass_time(31 * DAY);
    w.publish(8, &policy);
    w.submit_pass(&policy);
    w.evaluate();
    assert_eq!(w.state(), "action_required", "{}", summary(&w));
    assert!(summary(&w).contains("has expired"), "{}", summary(&w));
}

#[test]
fn a_rate_of_zero_ends_a_waiting_spot_check() {
    let mut w = world_with(&spot_policy(100));
    w.submit_pass(&spot_policy(100));
    w.evaluate();
    assert_eq!(open_picks(&w), 1);
    let off = spot_policy(0);
    w.publish(8, &off);
    w.head = commit(&w.work, "a.txt", "next push");
    let run = w.run(&w.device, &w.head, 8, &off);
    w.submit(&w.device, &w.head, &run);
    w.evaluate();
    assert_eq!(w.column("heads", "spot_check", &w.head), Some(0));
    assert_eq!(w.state(), "success", "{}", summary(&w));
}

/// Otherwise every later commit of the fork needs an owner again.
#[test]
fn an_owner_ends_the_spot_check_of_a_fork() {
    let mut w = world_with(&spot_policy(100));
    on_main(&w, "CODEOWNERS", "* @carol\n", "main");
    git(&w.work, &["checkout", "-q", "-b", "theirs"]);
    w.head = commit(&w.work, "b.txt", "theirs");
    let pr = w.gh.open_pr(SLUG, "theirs", "mallory", true);
    w.submit_pass(&spot_policy(100));
    w.evaluate();
    assert_eq!(open_picks(&w), 1);
    w.gh.set_permission(SLUG, "carol", "write");
    w.gh.review(SLUG, pr, "carol", "APPROVED");
    w.evaluate();
    assert_eq!(w.state(), "success", "{}", summary(&w));
    assert_eq!(open_picks(&w), 0);
}

#[test]
fn a_revoked_policy_key_reaches_settled_commits_with_the_next_sweep() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    let next = SecretKey::generate();
    let both = preci_yml(&[template().key.public(), next.public()]);
    on_main(&w, ".preci.yml", &both, "feat/x");
    w.submit_pass(&policy);
    w.evaluate();
    w.publish_signed(8, &policy, &next);
    w.pass_time(3600);
    sweep(&w.app).unwrap();
    w.run_jobs();
    assert_eq!(w.state(), "success");
    // Skip the turn in which the sweep looks at this commit anyway.
    let slot = w.head.bytes().map(i64::from).sum::<i64>();
    w.pass_time(300);
    while (w.app.clock.now() / 300 + slot) % 11 == 0 {
        sweep(&w.app).unwrap();
        w.pass_time(300);
    }
    // The newest policy has another key and stays valid.
    let sql = "UPDATE bundle_keys SET revoked_at = $1 WHERE public_key = $2";
    let old = vals![w.app.clock.now(), template().key.public().to_string()];
    w.app.store.exec(sql, &old).unwrap();
    sweep(&w.app).unwrap();
    w.run_jobs();
    assert_eq!(w.state(), "action_required", "{}", summary(&w));
}

/// `c2c` in review_c.rs with a job that ran out of time.
#[test]
fn a_lost_run_that_timed_out_still_counts_as_failed() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    let run = w.gh.dispatched(SLUG)[0].id;
    w.gh.finish_run(run, &[(UBUNTU, "timed_out", 5)]);
    w.evaluate();
    assert_eq!(w.state(), "failure");
    w.submit_pass(&policy);
    w.gh.set_run_head(run, &template().main);
    w.evaluate();
    assert_ne!(w.state(), "success", "{}", summary(&w));
}

/// A spot check that fails because of the PR's own workflow says nothing about the device.
#[test]
fn a_changed_workflow_or_action_does_not_suspend_the_device() {
    for file in [
        ".github/workflows/ci.yml",
        ".github/actions/test/action.yml",
    ] {
        let mut w = world_with(&spot_policy(100));
        on_main(&w, "CODEOWNERS", "* @carol\n", "main");
        git(&w.work, &["checkout", "-qb", "new-ci"]);
        std::fs::create_dir_all(w.work.join(file).parent().unwrap()).unwrap();
        w.head = commit(&w.work, file, &format!("# new\n{WORKFLOW}"));
        let pr = w.gh.open_pr(SLUG, "new-ci", "alice", false);
        w.gh.set_permission(SLUG, "carol", "write");
        w.gh.review(SLUG, pr, "carol", "APPROVED");
        w.submit_pass(&spot_policy(100));
        w.evaluate();
        let runs = w.gh.dispatched(SLUG);
        assert_eq!(runs.len(), 1, "{file}: {}", summary(&w));
        w.gh.finish_run(runs[0].id, &[(UBUNTU, "failure", 5)]);
        w.evaluate();
        assert_eq!(w.state(), "failure");
        assert!(!w.suspended(&w.device), "{file}");
    }
}

#[test]
fn a_changed_action_needs_no_owner_if_nothing_runs_on_github() {
    let policy = World::linux_only();
    let mut w = world_with(&policy);
    std::fs::create_dir_all(w.work.join(".github/actions/test")).unwrap();
    w.head = commit(&w.work, ".github/actions/test/action.yml", "runs: {}\n");
    w.submit_pass(&policy);
    w.evaluate();
    assert_eq!(w.state(), "success", "{}", summary(&w));
}

/// GitHub lists 1000 names of a folder. A change behind them must not go unseen.
#[test]
fn a_change_behind_the_end_of_githubs_list_needs_an_owner() {
    for folder in [".github", ".github/actions"] {
        let mut w = world_with(&World::linux_only());
        git(&w.work, &["checkout", "-q", "main"]);
        let dir = w.work.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        // They sort before `actions`, `workflows` and `z`.
        for n in 0..1000 {
            std::fs::write(dir.join(format!("a{n:04}")), "").unwrap();
        }
        std::fs::create_dir_all(w.work.join(".github/actions/z")).unwrap();
        commit(&w.work, ".github/actions/z/action.yml", "runs: {}\n");
        git(&w.work, &["checkout", "-qb", "sneaky"]);
        let weak = "runs: {using: composite}\n";
        w.head = commit(&w.work, ".github/actions/z/action.yml", weak);
        w.gh.open_pr(SLUG, "sneaky", "mallory", false);
        w.evaluate();
        w.pass_time(900);
        w.evaluate();
        assert_eq!(w.state(), "action_required", "{folder}: {}", summary(&w));
        assert!(w.gh.dispatched(SLUG).is_empty(), "{folder}");
    }
}

/// The search ends after 20 folders. It must not end with "nothing changed".
#[test]
fn an_action_too_deep_to_find_needs_an_owner() {
    let mut w = world_with(&World::linux_only());
    let deep = format!(".github/actions/{}", ["d"; 24].join("/"));
    std::fs::create_dir_all(w.work.join(&deep)).unwrap();
    w.head = commit(&w.work, &format!("{deep}/action.yml"), "runs: {}\n");
    w.evaluate();
    w.pass_time(900);
    w.evaluate();
    assert_eq!(w.state(), "action_required", "{}", summary(&w));
    assert!(w.gh.dispatched(SLUG).is_empty());
}

/// Main was pushed with force, and GitHub no longer has the commit that the result passed against.
#[test]
fn a_green_commit_survives_that_its_old_tip_is_gone() {
    let policy = World::linux_only();
    let w = world_with(&policy);
    w.submit_pass(&policy);
    w.evaluate();
    let sql = "UPDATE passes SET tip = $1";
    w.app.store.exec(sql, &vals!["0".repeat(40)]).unwrap();
    w.evaluate();
    assert_eq!(w.state(), "success", "{}", summary(&w));
}
