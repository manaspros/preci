//! `preci ci --wait` when GitHub stumbles or has nothing to say, and `preci fix` after the part was
//! removed. `gh` is the stub; nothing here reaches GitHub.
#![cfg(debug_assertions)]

use std::fs;
use std::path::Path;
use std::process::Output;

use preci_testkit::{FixtureRepo, fake_tool_path, fixture, preci_command, sandboxed};
use serde_json::{Value, json};

struct World {
    fx: FixtureRepo,
    /// The answers of the stub `gh`.
    gh: tempfile::TempDir,
    cfg: tempfile::TempDir,
}

fn text(out: &Output) -> String {
    [out.stdout.clone(), out.stderr.clone()]
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .concat()
}

impl World {
    /// `feat` is pushed.
    fn new(config: &str, files: &[(&str, &str)]) -> World {
        let w = World {
            fx: fixture("empty"),
            gh: tempfile::tempdir().unwrap(),
            cfg: tempfile::tempdir().unwrap(),
        };
        w.fx.write(".gitattributes", "* -text\n");
        w.fx.write(".preci.yml", config);
        for (path, content) in files {
            w.fx.write(path, content);
        }
        w.git(&["add", "-A"]);
        w.git(&["commit", "-q", "-m", "checks"]);
        w.git(&["remote", "add", "origin", "https://github.com/acme/app.git"]);
        w.git(&["checkout", "-q", "-b", "feat"]);
        w.git(&["update-ref", "refs/remotes/origin/feat", "HEAD"]);
        w
    }

    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    fn git(&self, args: &[&str]) -> String {
        let out = sandboxed("git")
            .arg("-C")
            .arg(self.dir())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out));
        text(&out).trim().to_string()
    }

    fn preci(&self, args: &[&str]) -> (Option<i32>, String) {
        let out = preci_command()
            .args(args)
            .current_dir(self.dir())
            .env("PRECI_CONFIG_DIR", self.cfg.path())
            .env("STUB_GH_DIR", self.gh.path())
            .env("PRECI_TEST_GH", preci_stubs::gh_path())
            .env("PRECI_TEST_CI_POLL_MS", "20")
            .output()
            .unwrap();
        (out.status.code(), text(&out))
    }

    /// `ending`: `.err` refuses with `body`.
    fn answer(&self, path: &str, ending: &str, body: &str) {
        let plain = |c: char| if c.is_ascii_alphanumeric() { c } else { '_' };
        let name: String = format!("repos/acme/app/{path}")
            .chars()
            .map(plain)
            .collect();
        fs::write(self.gh.path().join(name + ending), body).unwrap();
    }

    fn runs_path(&self) -> String {
        let head = self.git(&["rev-parse", "HEAD"]);
        format!("actions/runs?head_sha={head}&per_page=100&page=1")
    }

    fn runs(&self, runs: &[Value]) {
        let body = json!({"total_count": runs.len(), "workflow_runs": runs});
        self.answer(&self.runs_path(), "", &body.to_string());
    }

    fn suites(&self, suites: &[Value]) {
        let head = self.git(&["rev-parse", "HEAD"]);
        let path = format!("commits/{head}/check-suites?per_page=100&page=1");
        let body = json!({"total_count": suites.len(), "check_suites": suites});
        self.answer(&path, "", &body.to_string());
    }
}

const PLAIN: &str = "version: 1\nchecks:\n  unit:\n    run: [git, --version]\n";

fn run(id: u64, status: &str, conclusion: Option<&str>) -> Value {
    json!({"id": id, "name": "CI", "workflow_id": 9, "check_suite_id": id, "run_attempt": 1,
        "head_branch": "feat", "status": status, "conclusion": conclusion,
        "created_at": "2026-01-01T10:00:00Z"})
}

fn suite(id: u64, status: &str, conclusion: Option<&str>) -> Value {
    json!({"id": id, "status": status, "conclusion": conclusion, "app": {"slug": "github-actions"}})
}

/// One bad answer in the middle of a wait says nothing about the checks. Exit code 1 means that they
/// failed.
#[test]
fn one_bad_answer_of_github_during_a_wait_is_no_failure() {
    let w = World::new(PLAIN, &[]);
    assert_eq!(w.preci(&["add", "ci"]).0, Some(0));
    w.runs(&[run(41, "in_progress", None)]);
    w.answer(&w.runs_path(), ".err", "gh: Bad Gateway (HTTP 502)");
    let (code, said) = w.preci(&["ci", "--wait", "--timeout", "300ms"]);
    assert_eq!(code, Some(3), "{said}");
}

/// Such as a change of only the docs, which no workflow looks at. To wait once more ends the same.
#[test]
fn a_commit_that_never_gets_a_run_has_another_way_on_than_to_wait_again() {
    let w = World::new(PLAIN, &[]);
    assert_eq!(w.preci(&["add", "ci"]).0, Some(0));
    w.runs(&[]);
    let (code, said) = w.preci(&["ci", "--wait", "--timeout", "200ms"]);
    assert_eq!(code, Some(3), "{said}");
    assert!(said.contains("`preci run`"), "{said}");
}

/// GitHub knows how that one ended, so nobody has to wait for it.
#[test]
fn a_failed_suite_without_a_listed_run_is_not_called_unfinished() {
    let w = World::new(PLAIN, &[]);
    assert_eq!(w.preci(&["add", "ci"]).0, Some(0));
    w.runs(&[run(41, "completed", Some("success"))]);
    let ok = suite(41, "completed", Some("success"));
    w.suites(&[ok, suite(40, "completed", Some("failure"))]);
    let (code, said) = w.preci(&["ci"]);
    assert_ne!(code, Some(0), "{said}");
    assert!(!said.contains("without a result yet"), "{said}");
}

/// A workflow can stop at a gate for days.
#[test]
fn a_wait_ends_at_its_time_when_a_run_waits_for_a_person() {
    let w = World::new(PLAIN, &[]);
    assert_eq!(w.preci(&["add", "ci"]).0, Some(0));
    for status in ["waiting", "action_required", "queued"] {
        w.runs(&[run(41, status, None), run(42, "completed", Some("success"))]);
        let (code, said) = w.preci(&["ci", "--wait", "--timeout", "200ms"]);
        assert_eq!(code, Some(3), "{status}: {said}");
    }
}

const GOOD: &str = "one\ntwo\n";
const BAD: &str = "one\n  two\n";

fn with_fix() -> World {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    let config = format!(
        "version: 1\nchecks:\n  fmt:\n    run: [git, diff, --no-index, --exit-code, good.txt, a.txt]\n    kind: lint\n    fix: [\"{tool}\", --write-file, a.txt, --from, good.txt]\n"
    );
    let w = World::new(&config, &[("good.txt", GOOD), ("a.txt", BAD)]);
    assert_eq!(w.preci(&["add", "fix"]).0, Some(0));
    w
}

impl World {
    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let (code, said) = self.preci(args);
        assert_eq!(code, Some(0), "{args:?}: {said}");
        said
    }

    fn a(&self) -> String {
        fs::read_to_string(self.dir().join("a.txt")).unwrap()
    }
}

/// What the runs since a fix said stays wrong when the part goes and comes back.
#[test]
fn after_an_undo_and_a_new_start_of_the_part_nothing_failed_is_not_said() {
    let w = with_fix();
    assert_eq!(w.preci(&["run", "--agent"]).0, Some(1));
    w.ok(&["fix"]);
    w.ok(&["run", "--agent"]);
    w.ok(&["fix", "--undo"]);
    w.ok(&["remove", "fix"]);
    w.ok(&["add", "fix"]);
    assert_eq!(w.a(), BAD, "control");
    let (_, said) = w.preci(&["fix"]);
    assert!(!said.contains("nothing failed"), "{said}");
}

/// The copies of an undo from before the part was removed are not written over.
#[test]
fn an_undo_after_a_new_start_of_the_part_keeps_the_older_copies() {
    let w = with_fix();
    w.ok(&["fix", "fmt"]);
    let first = w.ok(&["fix", "--undo"]);
    let folder = |said: &str| {
        let part = said.split('`').find(|part| part.contains("taken-"));
        std::path::PathBuf::from(part.expect(said))
    };
    let first = folder(&first).join("a.txt");
    fs::write(&first, "somebody's work\n").unwrap();
    w.ok(&["remove", "fix"]);
    w.ok(&["add", "fix"]);
    w.ok(&["fix", "fmt"]);
    let second = folder(&w.ok(&["fix", "--undo"])).join("a.txt");
    assert_ne!(first, second);
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.a(), GOOD);
    assert_eq!(fs::read_to_string(&first).unwrap(), "somebody's work\n");
}

/// Signoff makes hosted CI skip a commit that passed here. That is what it is for, and no failure.
#[test]
fn a_run_that_signoff_made_skip_is_not_called_unchecked() {
    let w = World::new(PLAIN, &[]);
    assert_eq!(w.preci(&["add", "ci"]).0, Some(0));
    let tree = w.git(&["rev-parse", "HEAD^{tree}"]);
    let message = format!("work\n\nPreci-Verified: r_0123abcd {tree}");
    w.git(&["commit", "-q", "--amend", "-m", &message]);
    w.git(&["update-ref", "refs/remotes/origin/feat", "HEAD"]);
    w.runs(&[run(41, "completed", Some("skipped"))]);
    w.suites(&[suite(41, "completed", Some("skipped"))]);
    for args in [vec!["ci"], vec!["ci", "--wait"]] {
        let (_, said) = w.preci(&args);
        assert!(!said.contains("nothing was checked"), "{args:?}: {said}");
    }
}

/// Most repos have more than one workflow. A mark makes the tests skip, and another one passes.
/// Without the run here, the mark is only a claim, as when all of them were skipped.
#[test]
fn a_claim_beside_a_workflow_that_passed_is_no_pass_either() {
    let w = World::new(PLAIN, &[]);
    assert_eq!(w.preci(&["add", "ci"]).0, Some(0));
    let tree = w.git(&["rev-parse", "HEAD^{tree}"]);
    let message = format!("work\n\nPreci-Verified: r_0123abcd {tree}");
    w.git(&["commit", "-q", "--amend", "-m", &message]);
    w.git(&["update-ref", "refs/remotes/origin/feat", "HEAD"]);
    let (skipped, passed) = (Some("skipped"), Some("success"));
    w.runs(&[run(41, "completed", skipped), run(42, "completed", passed)]);
    w.suites(&[
        suite(41, "completed", skipped),
        suite(42, "completed", passed),
    ]);
    for args in [vec!["ci"], vec!["ci", "--wait"]] {
        let (code, said) = w.preci(&args);
        assert_eq!(code, Some(3), "{args:?}: {said}");
    }
}

/// GitHub gives up on a suite that never ended, and people cancel runs. Neither is a failed check.
#[test]
fn an_unlisted_suite_that_never_ended_is_not_called_failed() {
    let w = World::new(PLAIN, &[]);
    assert_eq!(w.preci(&["add", "ci"]).0, Some(0));
    w.runs(&[run(41, "completed", Some("success"))]);
    for how in ["stale", "cancelled"] {
        let ok = suite(41, "completed", Some("success"));
        w.suites(&[ok, suite(40, "completed", Some(how))]);
        let (code, said) = w.preci(&["ci"]);
        assert_ne!(code, Some(0), "{how}: {said}");
        assert!(!said.contains("hosted CI failed"), "{how}: {said}");
    }
}

/// Many companies have this one. It stays until a person allows the token, so to wait is no use.
#[test]
fn a_login_without_single_sign_on_ends_a_wait_at_once() {
    let w = World::new(PLAIN, &[]);
    assert_eq!(w.preci(&["add", "ci"]).0, Some(0));
    let why = "gh: Resource protected by organization SAML enforcement. You must grant your OAuth token access to this organization. (HTTP 403)";
    w.answer(&w.runs_path(), ".err", why);
    let (code, said) = w.preci(&["ci", "--wait", "--timeout", "3s"]);
    assert_eq!(code, Some(1), "{said}");
    let calls = fs::read_to_string(w.gh.path().join("calls.log")).unwrap();
    assert!(calls.lines().count() < 4, "{calls}");
}

/// The newest run is about the files of now, but not that of the check with the fix.
#[test]
fn a_run_of_another_check_does_not_make_it_say_that_nothing_failed() {
    let w = with_fix();
    let config = fs::read_to_string(w.dir().join(".preci.yml")).unwrap();
    w.fx.write(
        ".preci.yml",
        &format!("{config}  other:\n    run: [git, --version]\n"),
    );
    w.fx.write("a.txt", GOOD);
    w.git(&["add", "-A"]);
    w.git(&["commit", "-q", "-m", "good"]);
    // Otherwise the guard stops the run, because the branch changes its own checks.
    w.git(&["branch", "-f", "main"]);
    w.git(&["commit", "-q", "--allow-empty", "-m", "more"]);
    w.ok(&["run", "--agent"]);
    w.fx.write("a.txt", BAD);
    w.ok(&["run", "--agent", "--only", "other"]);
    let (_, said) = w.preci(&["fix"]);
    assert!(!said.contains("nothing failed"), "{said}");
}

impl World {
    /// HEAD, pushed, with this message and one run of each `(id, conclusion, jobs)`.
    fn hosted(&self, message: &str, runs: &[(u64, &str, &[&str])]) {
        self.git(&["commit", "-q", "--amend", "-m", message]);
        self.git(&["update-ref", "refs/remotes/origin/feat", "HEAD"]);
        let listed = |make: fn(u64, &str, Option<&str>) -> Value| -> Vec<Value> {
            let all = runs.iter();
            all.map(|(id, end, _)| {
                let mut it = make(*id, "completed", Some(end));
                it["workflow_id"] = json!(id);
                it
            })
            .collect()
        };
        self.runs(&listed(run));
        self.suites(&listed(suite));
        for (id, _, ends) in runs {
            let jobs = ends.iter().enumerate();
            let jobs: Vec<Value> = jobs
                .map(|(n, end)| {
                    json!({"id": id * 10 + n as u64, "name": format!("job {n}"),
                        "status": "completed", "conclusion": end})
                })
                .collect();
            let path = format!("actions/runs/{id}/jobs?filter=latest&per_page=100&page=1");
            let body = json!({"total_count": jobs.len(), "jobs": jobs});
            self.answer(&path, "", &body.to_string());
        }
    }

    #[track_caller]
    fn both_say(&self, code: i32) -> String {
        let (looked, said) = self.preci(&["ci"]);
        assert_eq!(looked, Some(code), "{said}");
        let (waited, text) = self.preci(&["ci", "--wait", "--timeout", "2s"]);
        assert_eq!(waited, Some(code), "{text}");
        said
    }
}

fn with_ci(config: &str) -> World {
    let w = World::new(config, &[]);
    assert_eq!(w.preci(&["add", "ci"]).0, Some(0));
    w
}

const SOME: &[&str] = &["skipped", "success"];
const ALL: &[&str] = &["skipped"];
const NONE: &[&str] = &["success", "success"];

/// Most repos never heard of signoff, and their workflows skip jobs all the time.
#[test]
fn without_a_mark_skipped_jobs_are_an_ordinary_pass_and_cost_no_question() {
    let w = with_ci(PLAIN);
    for message in ["work", "docs: how Preci-Verified: works"] {
        for runs in [
            &[(41, "success", SOME)][..],
            &[(41, "success", SOME), (42, "skipped", ALL)],
            &[(41, "success", NONE)],
        ] {
            w.hosted(message, runs);
            let said = w.both_say(0);
            assert!(said.contains("hosted CI passed"), "{message}: {said}");
        }
    }
    let calls = fs::read_to_string(w.gh.path().join("calls.log")).unwrap();
    assert!(!calls.contains("/jobs"), "{calls}");
}

/// Made up here, or real on another computer: from here both look the same.
#[test]
fn a_mark_whose_run_is_not_here_is_no_pass_when_it_skipped_something() {
    let w = with_ci(PLAIN);
    let tree = w.git(&["rev-parse", "HEAD^{tree}"]);
    for message in [
        format!("work\n\nPreci-Verified: r_0123abcd {tree}"),
        // The condition of the workflow finds these, too.
        format!("work\n\nsee preci-verified: and {tree}"),
        format!("Preci-Verified: r_0123abcd {tree} and more"),
    ] {
        w.hosted(&message, &[(41, "success", SOME)]);
        w.both_say(3);
        w.hosted(&message, &[(41, "skipped", ALL), (42, "success", NONE)]);
        w.both_say(3);
        // Hosted CI did all of it, whatever the message says.
        w.hosted(&message, &[(41, "success", NONE)]);
        w.both_say(0);
    }
}

#[test]
fn a_mark_with_its_green_run_here_is_a_pass() {
    let w = with_ci(PLAIN);
    let (code, said) = w.preci(&["run", "--json"]);
    assert_eq!(code, Some(0), "{said}");
    let id = said.split('"').find(|part| part.starts_with("r_")).unwrap();
    let tree = w.git(&["rev-parse", "HEAD^{tree}"]);
    let message = format!("work\n\nPreci-Verified: {id} {tree}");
    for runs in [
        &[(41, "success", SOME)][..],
        &[(41, "skipped", ALL)],
        &[(41, "skipped", ALL), (42, "success", NONE)],
    ] {
        w.hosted(&message, runs);
        assert!(w.both_say(0).contains(id));
    }
}

/// A workflow with the condition from before the tree id skips for a mark of other files as well.
#[test]
fn a_mark_of_other_files_that_an_old_workflow_skipped_for_is_no_pass() {
    let w = with_ci(PLAIN);
    let old = format!("work\n\nPreci-Verified: r_0123abcd {}", "1".repeat(40));
    w.hosted(&old, &[(41, "success", SOME)]);
    let (code, said) = w.preci(&["ci"]);
    assert_ne!(code, Some(0), "{said}");
}
