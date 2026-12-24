//! What every forge client must do, whatever the forge. Each client's tests bring a [`ForgeWorld`]
//! on their stub and call [`forge_contract`].

// Every test binary compiles this module and uses its own part of it.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use preci_server::forge::{Forge, ForgeError};
use preci_server::github::{CheckRun, CheckState};
use serde_json::{Value, json};

/// The branch that is one commit ahead of `main`.
pub const BRANCH: &str = "feat/x";
pub const LABEL: &str = "preci-override";
/// Not plain ASCII, so that a client that mixes up encodings is noticed.
pub const CONFIG: &str = "version: 1 # für alle\n";

/// How a forge shows `preci/verified`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Posted {
    Running,
    Passed,
    Failed,
}

/// A hosted run that the client started.
pub struct Dispatched {
    pub id: u64,
    pub branch: String,
    pub legs: Value,
}

/// The test's side of a forge: what people and CI do there. The repo is [`Fixture::bare`], and all
/// calls are about it.
pub trait ForgeWorld {
    fn fixture(&self) -> &Fixture;

    /// Whether the forge can tell the tree hash of a commit.
    fn has_tree_hash(&self) -> bool {
        true
    }

    /// Whether PRs can have labels.
    fn has_labels(&self) -> bool {
        true
    }

    /// Whether the forge can tell who is in a team. Without that, nobody is.
    fn has_teams(&self) -> bool {
        true
    }

    /// The file that hosted jobs are defined in, as in a hosted id.
    fn workflow(&self) -> &str;

    /// Opens a PR from `branch` into `main`.
    fn open_pr(&self, branch: &str, author: &str, from_fork: bool) -> u64;

    /// Lets the forge notice commits that were pushed to the bare repo.
    fn pushed(&self);

    /// `login` approves the PR's head, or asks for changes.
    fn review(&self, pr: u64, login: &str, approve: bool);

    fn label(&self, _pr: u64, _login: &str, _label: &str) {}

    fn unlabel(&self, _pr: u64, _login: &str, _label: &str) {}

    /// Makes `login` a person who may push to the repo.
    fn add_writer(&self, login: &str);

    /// Makes `login` a person who may only read the repo.
    fn add_reader(&self, login: &str);

    fn add_to_team(&self, _org: &str, _team: &str, _login: &str) {}

    /// Moves the clocks of the forge and the server.
    fn pass_time(&self, seconds: i64);

    fn posted(&self, sha: &str) -> Option<Posted>;

    /// `None` where the forge doesn't block merges by itself.
    fn mergeable(&self, pr: u64) -> Option<bool>;

    fn dispatched(&self) -> Vec<Dispatched>;

    /// Ends a hosted run with these jobs; `true` is a job that passed.
    fn finish_run(&self, id: u64, jobs: &[(&str, bool)]);
}

/// A bare repo with `main` and [`BRANCH`], and a clone to work in.
pub struct Fixture {
    pub bare: PathBuf,
    pub work: PathBuf,
    pub main: String,
    pub head: String,
    _dir: tempfile::TempDir,
}

impl Fixture {
    /// Copied from one template per test process: running git a dozen times per test is slow on
    /// Windows.
    pub fn new() -> Self {
        let (template, main, head) = template();
        let dir = tempfile::tempdir().unwrap();
        copy_dir(template.path(), dir.path());
        Self {
            bare: dir.path().join("app.git"),
            work: dir.path().join("work"),
            main: main.clone(),
            head: head.clone(),
            _dir: dir,
        }
    }

    /// Commits one file on [`BRANCH`] and pushes it.
    pub fn commit(&self, file: &str, text: &str) -> String {
        write_and_push(&self.work, file, text)
    }

    pub fn git(&self, args: &[&str]) -> String {
        git(&self.work, args)
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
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

fn write_and_push(work: &Path, file: &str, text: &str) -> String {
    std::fs::write(work.join(file), text).unwrap();
    git(work, &["add", "."]);
    git(work, &["commit", "-qm", "change"]);
    git(work, &["push", "-q", "origin", "HEAD"]);
    git(work, &["rev-parse", "HEAD"])
}

fn template() -> &'static (tempfile::TempDir, String, String) {
    static TEMPLATE: OnceLock<(tempfile::TempDir, String, String)> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join("docs")).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join(".preci.yml"), CONFIG).unwrap();
        std::fs::write(work.join("docs/old name.md"), "one\ntwo\nthree\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", "one"]);
        let main = git(&work, &["rev-parse", "HEAD"]);
        git(dir.path(), &["clone", "-q", "--bare", "work", "app.git"]);
        // Relative, so that a copy pushes to its own `app.git`.
        git(&work, &["remote", "add", "origin", "../app.git"]);
        git(&work, &["checkout", "-qb", BRANCH]);
        git(&work, &["mv", "docs/old name.md", "docs/new name.md"]);
        let head = write_and_push(&work, "a.txt", "two");
        (dir, main, head)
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

pub fn check(sha: &str, state: CheckState) -> CheckRun {
    CheckRun {
        sha: sha.into(),
        state,
        title: "2 checks ran on a laptop".into(),
        summary: "All of them passed.".into(),
        details_url: "https://preci.test/runs/1".into(),
    }
}

/// The behaviour that the decisions rest on. `f` is the client for the repo of `world`.
pub fn forge_contract(f: &dyn Forge, world: &dyn ForgeWorld) {
    reads_git(f, world);
    let pr = f_open(f, world);
    finds_people(f, world);
    counts_only_fresh_consent(f, world, pr);
    posts_the_check(f, world, pr);
    runs_hosted_jobs(f, world);
}

fn reads_git(f: &dyn Forge, world: &dyn ForgeWorld) {
    let repo = world.fixture();
    let branch = f.default_branch().unwrap();
    assert_eq!(
        (branch.name.as_str(), &branch.sha),
        ("main", &repo.main),
        "the default branch"
    );

    let tree = world
        .has_tree_hash()
        .then(|| repo.git(&["rev-parse", &format!("{}^{{tree}}", repo.head)]));
    assert_eq!(f.commit_tree(&repo.head).unwrap(), tree, "the tree");

    assert_eq!(f.merge_base("main", &repo.head).unwrap(), repo.main);
    let mut files = f
        .changed_files(&repo.main, &repo.head)
        .unwrap()
        .expect("fewer than 300 files");
    files.sort();
    // Both names of a renamed file: either may be the one that a rule is about.
    assert_eq!(files, ["a.txt", "docs/new name.md", "docs/old name.md"]);
    assert_eq!(
        f.changed_files(&repo.main, &repo.main).unwrap(),
        Some(vec![])
    );

    let head = repo.head.as_str();
    assert_eq!(f.file(".preci.yml", head).unwrap().as_deref(), Some(CONFIG));
    assert_eq!(f.file("a.txt", head).unwrap().as_deref(), Some("two"));
    assert_eq!(f.file("a.txt", &repo.main).unwrap(), None);
    assert_eq!(f.file("docs", head).unwrap(), None, "a folder isn't a file");
    assert_eq!(
        f.blob_sha("docs/new name.md", head).unwrap(),
        Some(repo.git(&["rev-parse", &format!("{head}:docs/new name.md")]))
    );
    assert_eq!(f.blob_sha("nope.txt", head).unwrap(), None);
    // "No such commit" must not read as "no such file".
    let gone = "1".repeat(40);
    assert_eq!(f.file("a.txt", &gone), Err(ForgeError::NotFound));
    assert_eq!(f.blob_sha("a.txt", &gone), Err(ForgeError::NotFound));
}

fn f_open(f: &dyn Forge, world: &dyn ForgeWorld) -> u64 {
    let head = world.fixture().head.as_str();
    assert_eq!(f.open_prs_for(head).unwrap(), []);
    assert_eq!(f.open_prs().unwrap(), []);
    let number = world.open_pr(BRANCH, "alice", false);
    let found = f.open_prs_for(head).unwrap();
    let [pr] = &found[..] else {
        panic!("one PR, not {found:?}");
    };
    assert_eq!(pr.number, number);
    assert_eq!(pr.author, "alice");
    assert_eq!(pr.head_sha, head);
    assert_eq!(pr.head_ref, BRANCH);
    assert_eq!(pr.base_ref, "main");
    assert!(!pr.from_fork);
    assert_eq!(f.open_prs_for(&world.fixture().main).unwrap(), []);
    assert_eq!(f.open_prs().unwrap(), found, "whatever their heads are");
    number
}

fn finds_people(f: &dyn Forge, world: &dyn ForgeWorld) {
    world.add_writer("wendy");
    world.add_reader("rita");
    assert!(f.can_write("wendy").unwrap());
    assert!(!f.can_write("rita").unwrap());
    assert!(!f.can_write("nobody").unwrap());
    world.add_to_team("acme", "platform", "wendy");
    assert_eq!(
        f.in_team("acme", "platform", "wendy").unwrap(),
        world.has_teams()
    );
    assert!(!f.in_team("acme", "platform", "rita").unwrap());
    assert!(!f.in_team("acme", "platform", "nobody").unwrap());
    assert!(!f.in_team("acme", "no-such-team", "wendy").unwrap());
}

/// Whether `login`'s newest answer is an approval of exactly `head`.
pub fn approved(f: &dyn Forge, pr: u64, login: &str, head: &str) -> bool {
    f.reviews(pr)
        .unwrap()
        .iter()
        .rfind(|review| review.login == login)
        .is_some_and(|review| {
            review.state.eq_ignore_ascii_case("APPROVED") && review.commit_id == head
        })
}

fn counts_only_fresh_consent(f: &dyn Forge, world: &dyn ForgeWorld, pr: u64) {
    let old = world.fixture().head.clone();
    let labelled = |head: &str| f.label_appliers(pr, LABEL, head).unwrap();
    assert_eq!(f.reviews(pr).unwrap(), []);
    assert_eq!(labelled(&old), [""; 0]);

    world.pass_time(60);
    world.review(pr, "wendy", true);
    assert!(approved(f, pr, "wendy", &old));
    assert!(!approved(f, pr, "rita", &old));
    if world.has_labels() {
        world.label(pr, "wendy", LABEL);
        assert_eq!(labelled(&old), ["wendy"]);
        assert_eq!(f.label_appliers(pr, "other", &old).unwrap(), [""; 0]);
    }

    // Consent to one commit says nothing about the next.
    world.pass_time(60);
    let new = world.fixture().commit("b.txt", "three");
    world.pushed();
    assert_eq!(f.open_prs_for(&new).unwrap().len(), 1);
    assert_eq!(f.open_prs_for(&old).unwrap(), []);
    assert!(!approved(f, pr, "wendy", &new));
    assert_eq!(labelled(&new), [""; 0]);

    world.pass_time(60);
    world.review(pr, "wendy", true);
    assert!(approved(f, pr, "wendy", &new));
    world.pass_time(60);
    world.review(pr, "wendy", false);
    assert!(!approved(f, pr, "wendy", &new));
}

fn posts_the_check(f: &dyn Forge, world: &dyn ForgeWorld, pr: u64) {
    let head = world.fixture().git(&["rev-parse", "HEAD"]);
    assert_eq!(world.posted(&head), None);
    assert_ne!(
        world.mergeable(pr),
        Some(true),
        "nothing says it is verified"
    );
    let mut id = None;
    for (state, shown) in [
        (CheckState::InProgress, Posted::Running),
        // Evaluating again must not fail because nothing changed.
        (CheckState::InProgress, Posted::Running),
        (CheckState::Failure, Posted::Failed),
        (CheckState::ActionRequired, Posted::Failed),
        (CheckState::Success, Posted::Passed),
        (CheckState::Success, Posted::Passed),
        (CheckState::InProgress, Posted::Running),
        (CheckState::Success, Posted::Passed),
    ] {
        let new = f.put_check(id, &check(&head, state)).unwrap();
        id = (new != 0).then_some(new);
        assert_eq!(world.posted(&head), Some(shown), "{state:?}");
        if let Some(mergeable) = world.mergeable(pr) {
            assert_eq!(mergeable, shown == Posted::Passed, "{state:?}");
        }
    }
}

fn runs_hosted_jobs(f: &dyn Forge, world: &dyn ForgeWorld) {
    let head = world.fixture().git(&["rev-parse", "HEAD"]);
    let legs = json!([{"id": format!("{}/test", world.workflow()), "name": "test"}]);
    let id = f.dispatch(world.workflow(), BRANCH, &legs).unwrap();
    let started = world.dispatched();
    let [started] = &started[..] else {
        panic!("one run was started, not {}", started.len());
    };
    assert_eq!(
        (started.id, started.branch.as_str(), &started.legs),
        (id, BRANCH, &legs)
    );

    let run = f.run(id).unwrap();
    assert_eq!((run.id, &run.head_sha), (id, &head));
    assert_ne!(run.status, "completed");
    assert_eq!(
        run.path.rsplit('/').next(),
        world.workflow().rsplit('/').next()
    );

    world.finish_run(id, &[("test", true), ("lint", false)]);
    assert_eq!(f.run(id).unwrap().status, "completed");
    let jobs = f.run_jobs(id).unwrap();
    let ended = |name: &str| {
        let job = jobs.iter().find(|job| job.name == name).expect(name);
        assert!(job.completed_at >= job.started_at && job.started_at.is_some());
        job.conclusion.clone().expect("it ended")
    };
    assert_eq!(ended("test"), "success");
    assert_ne!(ended("lint"), "success");
    let ids: Vec<u64> = f.runs_at(&head).unwrap().iter().map(|run| run.id).collect();
    assert_eq!(ids, [id]);
    assert_eq!(f.runs_at(&world.fixture().main).unwrap(), []);
    assert_eq!(f.run(999_999), Err(ForgeError::NotFound));
}
