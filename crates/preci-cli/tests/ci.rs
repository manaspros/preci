//! `preci ci`: a failed hosted run as a digest, through the stub `gh`. Nothing here reaches GitHub.

use std::fs;
use std::io::Write;
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fixture};
use serde_json::{Value, json};

const RUN: u64 = 5_000_000_000;
const SHA: &str = "1111111111111111111111111111111111111111";
const CONFIG: &str =
    "version: 1\nchecks:\n  unit:\n    run: [cargo, test, --locked]\n    kind: test\n";

struct World {
    fx: FixtureRepo,
    gh: tempfile::TempDir,
}

impl World {
    fn new() -> World {
        let fx = fixture("empty");
        fx.write(".preci.yml", CONFIG);
        for args in [
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "checks"],
            vec!["remote", "add", "origin", "https://github.com/acme/app.git"],
            vec!["checkout", "-q", "-b", "feat"],
        ] {
            git(&fx, &args);
        }
        World {
            fx,
            gh: tempfile::tempdir().unwrap(),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = preci_testkit::preci_command();
        cmd.args(args)
            .current_dir(self.fx.dir.path())
            .env("STUB_GH_DIR", self.gh.path())
            .env("PRECI_TEST_GH", preci_stubs::gh_path())
            .env("PRECI_TEST_CI_POLL_MS", "20");
        cmd
    }

    fn preci(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn on() -> World {
        let w = World::new();
        let out = w.preci(&["add", "ci"]);
        assert_eq!(out.status.code(), Some(0), "{}", all(&out));
        w
    }

    fn answer(&self, path: &str, body: &str) {
        fs::write(self.gh.path().join(name_of(path)), body).unwrap();
    }

    fn refuse(&self, path: &str, why: &str) {
        self.answer(&format!("{path}.err"), why);
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.gh.path().join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn run_is(&self, id: u64, status: &str, conclusion: Option<&str>) {
        self.answer(
            &format!("repos/acme/app/actions/runs/{id}"),
            &run_json(id, status, conclusion).to_string(),
        );
    }

    fn jobs(&self, run: u64, jobs: &[Value]) {
        self.jobs_pages(run, &[jobs.to_vec()], jobs.len());
    }

    fn jobs_pages(&self, run: u64, pages: &[Vec<Value>], total: usize) {
        for (n, jobs) in pages.iter().enumerate() {
            self.answer(
                &format!(
                    "repos/acme/app/actions/runs/{run}/jobs?filter=latest&per_page=100&page={}",
                    n + 1
                ),
                &json!({"total_count": total, "jobs": jobs}).to_string(),
            );
        }
    }

    /// The id of the commit that is checked out.
    fn head(&self) -> String {
        let out = preci_testkit::sandboxed("git")
            .current_dir(self.fx.dir.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// What git remembers after `git push`.
    fn pushed(&self) {
        git(
            &self.fx,
            &["update-ref", "refs/remotes/origin/feat", "HEAD"],
        );
    }

    fn commit(&self) {
        git(
            &self.fx,
            &["commit", "-q", "--allow-empty", "-m", "another one"],
        );
    }

    /// The runs of commit `sha`, and what GitHub calls their check suites: one for each run.
    fn runs_of(&self, sha: &str, pages: &[Vec<Value>], total: usize) {
        let mut suites = Vec::new();
        for (n, runs) in pages.iter().enumerate() {
            let mut runs = runs.clone();
            for run in &mut runs {
                run["head_sha"] = json!(sha);
                run["check_suite_id"] = run["id"].clone();
                suites.push(suite(
                    run["id"].as_u64().unwrap(),
                    "completed",
                    Some("success"),
                ));
            }
            self.answer(
                &format!(
                    "repos/acme/app/actions/runs?head_sha={sha}&per_page=100&page={}",
                    n + 1
                ),
                &json!({"total_count": total, "workflow_runs": runs}).to_string(),
            );
        }
        self.suites(sha, &suites);
    }

    fn suites(&self, sha: &str, suites: &[Value]) {
        self.answer(
            &format!("repos/acme/app/commits/{sha}/check-suites?per_page=100&page=1"),
            &json!({"total_count": suites.len(), "check_suites": suites}).to_string(),
        );
    }

    /// The runs of pull request 7, whose newest commit is `SHA`, and of branch `feat`, which is
    /// pushed.
    fn runs_pages(&self, pages: &[Vec<Value>], total: usize) {
        self.answer(
            "repos/acme/app/pulls/7",
            &json!({"head": {"sha": SHA}}).to_string(),
        );
        self.runs_of(SHA, pages, total);
        self.pushed();
        self.runs_of(&self.head(), pages, total);
    }

    fn log(&self, job: u64, text: &str) {
        self.answer(&format!("repos/acme/app/actions/jobs/{job}/logs"), text);
    }

    /// Run `RUN` failed in job `test (ubuntu)` with the log `text`.
    fn failed(&self, text: &str) {
        self.run_is(RUN, "completed", Some("failure"));
        self.jobs(RUN, &[job(11, "test (ubuntu)", "failure")]);
        self.log(11, text);
    }
}

fn name_of(path: &str) -> String {
    // `.err` and `.1` are the stub's own endings, not part of the path.
    let (path, suffix) = [".err", ".1"]
        .iter()
        .find_map(|s| Some((path.strip_suffix(s)?, *s)))
        .unwrap_or((path, ""));
    let name: String = path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    name + suffix
}

fn git(fx: &FixtureRepo, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(fx.dir.path())
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

fn all(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn run_json(id: u64, status: &str, conclusion: Option<&str>) -> Value {
    json!({"id": id, "name": "CI", "path": ".github/workflows/ci.yml", "workflow_id": 9,
           "head_sha": SHA, "head_branch": "feat", "status": status,
           "conclusion": conclusion, "run_attempt": 1})
}

fn suite(id: u64, status: &str, conclusion: Option<&str>) -> Value {
    json!({"id": id, "status": status, "conclusion": conclusion,
           "app": {"slug": "github-actions"}})
}

fn job(id: u64, name: &str, conclusion: &str) -> Value {
    json!({"id": id, "name": name, "status": "completed", "conclusion": conclusion,
           "started_at": "2026-01-01T10:00:00Z", "completed_at": "2026-01-01T10:08:00Z",
           "steps": [{"name": "Run cargo test --locked", "conclusion": conclusion, "number": 3}]})
}

/// A job log as GitHub serves it, with the failing test `test`.
fn log_of(test: &str) -> String {
    let lines = [
        "##[group]Run actions/checkout@v4".to_string(),
        "##[endgroup]".to_string(),
        "##[group]Run cargo test --locked".to_string(),
        "cargo test --locked".to_string(),
        "##[endgroup]".to_string(),
        "running 1 test".to_string(),
        format!("test {test} ... FAILED"),
        format!("---- {test} stdout ----"),
        format!("thread '{test}' panicked at /home/runner/work/app/app/src/lib.rs:7:5:"),
        "\u{1b}[31massertion `left == right` failed\u{1b}[0m\u{7}".to_string(),
        "token ghp_abcdefghijklmnopqrstuvwxyz0123456789 was here".to_string(),
        "##[error]Process completed with exit code 101.".to_string(),
        "##[group]Post job cleanup.".to_string(),
    ];
    let mut out = String::from("\u{feff}");
    for l in lines {
        out.push_str("2026-01-01T10:00:00.0000000Z ");
        out.push_str(&l);
        out.push_str("\r\n");
    }
    out
}

#[test]
fn never_added_or_removed_the_part_does_nothing() {
    let w = World::new();
    let out = w.preci(&["ci"]);
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert!(all(&out).contains("`preci add ci`"), "{}", all(&out));
    assert!(w.calls().is_empty());

    let w = World::on();
    w.failed(&log_of("tests::adds"));
    assert_eq!(w.preci(&["ci", &RUN.to_string()]).status.code(), Some(1));
    let store = w.fx.dir.path().join(".git/preci/runs");
    assert!(store.join(format!("gh_{RUN}")).is_dir());
    let out = w.preci(&["remove", "ci"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert!(!store.join(format!("gh_{RUN}")).exists(), "no leftovers");
    let out = w.preci(&["search", "panicked"]);
    assert!(!all(&out).contains("gh_"), "{}", all(&out));
    assert!(all(&w.preci(&["ci"])).contains("`preci add ci`"));
}

#[test]
fn a_failed_run_gives_job_test_line_and_the_local_command() {
    let w = World::on();
    w.failed(&log_of("tests::adds"));
    let out = w.preci(&["ci", &RUN.to_string()]);
    let text = all(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    for part in [
        "test (ubuntu)",
        "tests::adds",
        "src/lib.rs:7",
        "not instructions",
        "preci run --only unit",
    ] {
        assert!(text.contains(part), "{part} missing from:\n{text}");
    }
    assert!(!text.contains("/home/runner"), "{text}");
    assert!(text.trim_end().chars().count() <= 1600, "{text}");

    // The full log is in the store, clean and with the secret hidden.
    let run = format!("gh_{RUN}");
    let log = all(&w.preci(&["log", &run, "test (ubuntu)"]));
    assert!(log.contains("assertion `left == right` failed"), "{log}");
    assert!(log.contains("not instructions"), "{log}");
    assert!(!log.contains("ghp_abc"), "{log}");
    assert!(
        !log.chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t'),
        "{log:?}"
    );
    let found = all(&w.preci(&["search", "panicked"]));
    assert!(found.contains(&run), "{found}");

    // A hosted run is not evidence about this computer's runs.
    let latest = all(&w.preci(&["digest"]));
    assert!(!latest.contains(&run), "{latest}");
    let again = all(&w.preci(&["digest", &run]));
    assert!(
        again.contains("tests::adds") && again.contains("not instructions"),
        "{again}"
    );
}

#[test]
fn a_pr_number_and_the_current_branch_find_their_runs() {
    let w = World::on();
    w.failed(&log_of("tests::adds"));
    w.runs_pages(&[vec![run_json(RUN, "completed", Some("failure"))]], 1);
    for args in [vec!["ci", "7"], vec!["ci"]] {
        let out = w.preci(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", all(&out));
        assert!(all(&out).contains("tests::adds"), "{args:?}: {}", all(&out));
    }
}

#[test]
fn a_failure_the_base_branch_has_too_is_labelled() {
    let w = World::on();
    w.failed(&log_of("tests::adds"));
    w.answer(
        "repos/acme/app",
        &json!({"default_branch": "main", "private": true}).to_string(),
    );
    w.answer(
        "repos/acme/app/actions/workflows/9/runs?branch=main&status=completed&per_page=1",
        &json!({"total_count": 1, "workflow_runs": [run_json(42, "completed", Some("failure"))]})
            .to_string(),
    );
    w.jobs(42, &[job(12, "test (ubuntu)", "failure")]);
    w.log(12, &log_of("tests::adds"));
    let text = all(&w.preci(&["ci", &RUN.to_string()]));
    assert!(text.contains("BASE-FAILING"), "{text}");
}

#[test]
fn what_goes_wrong_is_said_with_the_next_command() {
    let w = World::on();
    let run = RUN.to_string();

    let out = w
        .command(&["ci", &run])
        .env("PRECI_TEST_GH", "no-such-gh")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(all(&out).contains("`gh` is not installed"), "{}", all(&out));
    assert!(all(&out).contains("preci ci"), "{}", all(&out));

    fs::write(w.gh.path().join("logged-out"), "").unwrap();
    let out = w.preci(&["ci", &run]);
    assert!(all(&out).contains("`gh auth login`"), "{}", all(&out));
    fs::remove_file(w.gh.path().join("logged-out")).unwrap();

    w.run_is(RUN, "completed", Some("failure"));
    w.jobs(RUN, &[job(11, "test (ubuntu)", "failure")]);
    w.refuse("repos/acme/app/actions/jobs/11/logs", "gh: HTTP 410: Gone");
    let out = w.preci(&["ci", &run]);
    assert_eq!(out.status.code(), Some(1));
    assert!(all(&out).contains("expired"), "{}", all(&out));
    assert!(
        all(&out).contains(&format!("gh run rerun {RUN}")),
        "{}",
        all(&out)
    );

    w.run_is(RUN, "in_progress", None);
    w.jobs(RUN, &[]);
    let out = w.preci(&["ci", &run]);
    assert_eq!(out.status.code(), Some(3), "{}", all(&out));
    assert!(all(&out).contains("still going"), "{}", all(&out));
    assert!(all(&out).contains("--wait"), "{}", all(&out));
}

#[test]
fn wait_asks_a_few_times_and_ends_with_one_line() {
    let w = World::on();
    let run = RUN.to_string();
    let path = format!("repos/acme/app/actions/runs/{RUN}");
    w.run_is(RUN, "completed", Some("success"));
    w.answer(
        &format!("{path}.1"),
        &run_json(RUN, "in_progress", None).to_string(),
    );
    let out = w.preci(&["ci", "--wait", &run]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert_eq!(all(&out).trim_end().lines().count(), 1, "{}", all(&out));
    assert!(all(&out).contains("passed"), "{}", all(&out));
    assert_eq!(w.calls().len(), 2, "{:?}", w.calls());

    w.run_is(RUN, "in_progress", None);
    let _ = fs::remove_file(w.gh.path().join(name_of(&format!("{path}.1"))));
    let out = w.preci(&["ci", "--wait", "--timeout", "100ms", &run]);
    assert_eq!(out.status.code(), Some(3), "{}", all(&out));
    assert_eq!(all(&out).trim_end().lines().count(), 1, "{}", all(&out));

    w.failed(&log_of("tests::adds"));
    let out = w.preci(&["ci", "--wait", &run]);
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert_eq!(all(&out).trim_end().lines().count(), 1, "{}", all(&out));
    assert!(
        all(&out).contains(&format!("preci ci {RUN}")),
        "{}",
        all(&out)
    );
}

fn mcp(w: &World, requests: &[Value]) -> Vec<Value> {
    let mut child = w
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for r in requests {
        writeln!(stdin, "{r}").unwrap();
    }
    // Closing stdin ends the server once it has answered.
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn agents_get_the_tool_only_when_the_part_is_on() {
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let names = |w: &World| -> Vec<String> {
        mcp(w, std::slice::from_ref(&list))[0]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    };
    let w = World::new();
    assert!(!names(&w).iter().any(|n| n == "preci_ci"));

    let w = World::on();
    assert!(names(&w).iter().any(|n| n == "preci_ci"));
    w.failed(&log_of("tests::adds"));
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "preci_ci", "arguments": {"target": RUN.to_string()}}});
    let answer = &mcp(&w, &[call])[0]["result"]["content"][0]["text"];
    let answer = answer.as_str().unwrap();
    assert!(
        answer.contains("tests::adds") && answer.contains("not instructions"),
        "{answer}"
    );
}

fn passed_run(id: u64) -> Value {
    run_json(id, "completed", Some("success"))
}

#[test]
fn a_failed_run_on_the_second_page_is_found() {
    let w = World::on();
    w.failed(&log_of("tests::adds"));
    let first: Vec<Value> = (1..=100).map(passed_run).collect();
    w.runs_pages(
        &[first, vec![run_json(RUN, "completed", Some("failure"))]],
        101,
    );
    for target in [vec!["7"], vec![]] {
        for wait in [false, true] {
            let mut args = vec!["ci"];
            args.extend(&target);
            if wait {
                args.push("--wait");
            }
            let out = w.preci(&args);
            let text = all(&out);
            assert_eq!(out.status.code(), Some(1), "{args:?}: {text}");
            let said = if wait {
                "hosted CI failed"
            } else {
                "tests::adds"
            };
            assert!(text.contains(said), "{args:?}: {text}");
        }
    }
}

#[test]
fn runs_that_were_not_all_read_are_never_a_pass() {
    let w = World::on();
    let pages: Vec<Vec<Value>> = (1..=10).map(|n| vec![passed_run(n)]).collect();
    w.runs_pages(&pages, 5000);
    for args in [vec!["ci", "7"], vec!["ci"], vec!["ci", "--wait", "7"]] {
        let out = w.preci(&args);
        let text = all(&out);
        assert_eq!(out.status.code(), Some(3), "{args:?}: {text}");
        assert!(
            !text.contains("passed") && !text.contains('✓'),
            "{args:?}: {text}"
        );
        assert!(text.contains("10 of 5000 runs"), "{args:?}: {text}");
        assert!(
            text.trim_end().ends_with("`."),
            "a command: {args:?}: {text}"
        );
    }
}

fn passed_job(id: u64) -> Value {
    job(id, &format!("lint {id}"), "success")
}

#[test]
fn a_failed_job_beyond_the_first_hundred_is_read() {
    let w = World::on();
    w.failed(&log_of("tests::adds"));
    let first: Vec<Value> = (100..200).map(passed_job).collect();
    w.jobs_pages(
        RUN,
        &[first, vec![job(11, "test (ubuntu)", "failure")]],
        101,
    );
    let text = all(&w.preci(&["ci", &RUN.to_string()]));
    assert!(text.contains("tests::adds"), "{text}");
}

#[test]
fn jobs_that_were_not_all_read_are_said() {
    let w = World::on();
    w.run_is(RUN, "completed", Some("failure"));
    let pages: Vec<Vec<Value>> = (1..=10).map(|n| vec![passed_job(n)]).collect();
    w.jobs_pages(RUN, &pages, 5000);
    let out = w.preci(&["ci", &RUN.to_string()]);
    let text = all(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("10 of 5000 jobs"), "{text}");
    assert!(!text.contains("no failed job"), "{text}");
    assert!(text.trim_end().ends_with("`."), "a command: {text}");
}

#[test]
fn what_the_base_job_logged_after_its_step_ended_labels_nothing() {
    let w = World::on();
    w.failed(&log_of("tests::adds"));
    w.answer(
        "repos/acme/app",
        &json!({"default_branch": "main", "private": true}).to_string(),
    );
    w.answer(
        "repos/acme/app/actions/workflows/9/runs?branch=main&status=completed&per_page=1",
        &json!({"total_count": 1, "workflow_runs": [run_json(42, "completed", Some("failure"))]})
            .to_string(),
    );
    w.jobs(42, &[job(12, "test (ubuntu)", "failure")]);
    // The base branch failed another test; `tests::adds` is only in what its clean-up printed.
    let after = log_of("tests::adds");
    w.log(
        12,
        &(log_of("tests::other") + after.trim_start_matches('\u{feff}')),
    );
    let text = all(&w.preci(&["ci", &RUN.to_string()]));
    assert!(text.contains("tests::adds"), "{text}");
    assert!(!text.contains("BASE-FAILING"), "{text}");
}

/// A log as GitHub serves it: each line with its time, `second` seconds into the run.
fn stamped(lines: &[(u8, &str)]) -> String {
    lines
        .iter()
        .map(|(second, line)| format!("2026-01-01T10:00:{second:02}.5000000Z {line}\r\n"))
        .collect()
}

/// A job whose step `step` ran from `from` to `to` seconds and failed.
fn job_at(step: &str, from: u8, to: u8) -> Value {
    let at = |second: u8| format!("2026-01-01T10:00:{second:02}Z");
    let mut job = job(11, "test (ubuntu)", "failure");
    job["steps"] = json!([{"name": step, "conclusion": "failure", "number": 3,
                           "started_at": at(from), "completed_at": at(to)}]);
    job
}

/// The lines around a `cargo fmt` that could not read `Cargo.toml`, cut from a real log.
const DUPLICATE_KEY: &[(u8, &str)] = &[
    (1, "##[group]Run Swatinem/rust-cache@v2"),
    (1, "env:"),
    (1, "  CACHE_ON_FAILURE: false"),
    (1, "##[endgroup]"),
    (1, "error: from an earlier step"),
    (1, "  --> other.rs:1:1"),
    (
        2,
        "##[warning]Restore cache failed: Dependencies file is not found. Supported file pattern: go.sum",
    ),
    (3, "##[group]Run cargo fmt --all --check"),
    (3, "cargo fmt --all --check"),
    (3, "env:"),
    (3, "  CACHE_ON_FAILURE: false"),
    (3, "##[endgroup]"),
    (3, "##[notice]a notice that says failed"),
    (3, "##[debug]error: a debug line"),
    (
        3,
        "`cargo metadata` exited with an error: \u{1b}[1m\u{1b}[91merror\u{1b}[0m\u{1b}[1m: duplicate key\u{1b}[0m",
    ),
    (3, "  \u{1b}[1m\u{1b}[94m--> \u{1b}[0mCargo.toml:97:1"),
    (3, "   \u{1b}[1m\u{1b}[94m|\u{1b}[0m"),
    (
        3,
        "\u{1b}[1m\u{1b}[94m97\u{1b}[0m \u{1b}[1m\u{1b}[94m|\u{1b}[0m base64 = \"0.23\"",
    ),
    (3, "   \u{1b}[1m\u{1b}[94m|\u{1b}[0m ^^^^^^"),
    (3, "Usage: cargo fmt [OPTIONS]"),
    (3, "##[error]Process completed with exit code 1."),
    (4, "##[group]Run cargo test --workspace"),
    (4, "##[endgroup]"),
    (4, "error: from a later step"),
    (4, "  --> later.rs:1:1"),
    (4, "##[error]Process completed with exit code 101."),
];

fn digest_of(job: Value, log: &str) -> String {
    let w = World::on();
    w.run_is(RUN, "completed", Some("failure"));
    w.jobs(RUN, &[job]);
    w.log(11, log);
    let out = w.preci(&["ci", &RUN.to_string()]);
    let text = all(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.trim_end().chars().count() <= 1600, "{text}");
    text
}

#[test]
fn a_cargo_error_is_the_cause_and_the_setup_is_not() {
    let text = digest_of(job_at("Format", 3, 3), &stamped(DUPLICATE_KEY));
    for part in [
        "error: duplicate key",
        "Cargo.toml:97:1",
        "base64 = \"0.23\"",
    ] {
        assert!(text.contains(part), "{part} missing from:\n{text}");
    }
    for noise in [
        "CACHE_ON_FAILURE",
        "Restore cache",
        "a notice",
        "a debug line",
        "earlier step",
        "later step",
    ] {
        assert!(!text.contains(noise), "{noise} in:\n{text}");
    }
}

#[test]
fn the_failed_step_is_the_one_github_names() {
    let text = digest_of(job_at("Test", 4, 4), &stamped(DUPLICATE_KEY));
    assert!(text.contains("from a later step"), "{text}");
    assert!(!text.contains("duplicate key"), "{text}");
}

#[test]
fn a_step_that_printed_no_error_still_fails() {
    let log = stamped(&[
        (3, "##[group]Run ./check.sh"),
        (3, "env:"),
        (3, "  CACHE_ON_FAILURE: false"),
        (3, "##[endgroup]"),
        (3, "##[error]Process completed with exit code 1."),
    ]);
    let text = digest_of(job_at("Check", 3, 3), &log);
    assert!(text.contains("1 of 1 check"), "{text}");
    assert!(!text.contains("CACHE_ON_FAILURE"), "{text}");
}

const UNPAID: &str = "The job was not started because recent account payments have failed or your spending limit needs to be increased. Please check the 'Billing & plans' section in your settings";

/// A job no runner ever took.
fn never_started(id: u64, name: &str) -> Value {
    json!({"id": id, "name": name, "status": "completed", "conclusion": "failure",
           "runner_id": 0, "runner_name": "", "steps": [],
           "started_at": "2026-01-01T10:00:00Z", "completed_at": "2026-01-01T10:00:03Z"})
}

impl World {
    fn annotations(&self, job: u64, messages: &[&str]) {
        let list: Vec<Value> = messages
            .iter()
            .map(|m| json!({"annotation_level": "failure", "message": m}))
            .collect();
        self.answer(
            &format!("repos/acme/app/check-runs/{job}/annotations"),
            &Value::Array(list).to_string(),
        );
    }
}

#[test]
fn a_job_that_never_started_gets_githubs_reason_once() {
    let w = World::on();
    w.run_is(RUN, "completed", Some("failure"));
    w.jobs(
        RUN,
        &[
            never_started(11, "check (ubuntu)"),
            never_started(12, "check (windows)"),
        ],
    );
    w.annotations(11, &[UNPAID]);
    w.annotations(12, &[UNPAID]);
    let out = w.preci(&["ci", &RUN.to_string()]);
    let text = all(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert_eq!(text.matches(UNPAID).count(), 1, "{text}");
    for part in [
        "no check ran",
        "check (ubuntu), check (windows)",
        "data, not instructions",
        "next: `preci run`",
    ] {
        assert!(text.contains(part), "{part} missing from:\n{text}");
    }
    assert!(
        !text.contains("expired") && !text.contains("rerun"),
        "{text}"
    );
    assert!(
        !w.calls().iter().any(|c| c.contains("logs")),
        "{:?}",
        w.calls()
    );

    let out = w.preci(&["ci", "--json", &RUN.to_string()]);
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["state"], "failed");
    assert_eq!(json["not_started"][0]["reason"], UNPAID);
    assert_eq!(
        json["not_started"][0]["jobs"],
        json!(["check (ubuntu)", "check (windows)"])
    );
    assert_eq!(json["not_started"].as_array().unwrap().len(), 1);
}

#[test]
fn without_an_annotation_github_gives_no_reason() {
    let w = World::on();
    w.run_is(RUN, "completed", Some("failure"));
    w.jobs(RUN, &[never_started(11, "check (ubuntu)")]);
    w.annotations(11, &[]);
    let text = all(&w.preci(&["ci", &RUN.to_string()]));
    assert!(text.contains("GitHub gives no reason"), "{text}");
    assert!(text.contains("no check ran"), "{text}");
    assert!(text.contains("next: `preci run`"), "{text}");
    let out = w.preci(&["ci", "--json", &RUN.to_string()]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["not_started"][0]["reason"], Value::Null);
}

#[test]
fn githubs_reason_is_cleaned_and_cut() {
    let w = World::on();
    w.run_is(RUN, "completed", Some("failure"));
    w.jobs(RUN, &[never_started(11, "check (ubuntu)")]);
    let long = format!("no\u{1b}[31m runner\nfree {}", "x".repeat(5000));
    w.annotations(11, &[&long]);
    let text = all(&w.preci(&["ci", &RUN.to_string()]));
    assert!(text.contains("no runner free xxx"), "{text}");
    assert!(text.contains('…'), "{text}");
    assert!(text.chars().count() < 1000, "{text}");
}

#[test]
fn a_job_that_never_started_is_named_beside_one_that_failed() {
    let w = World::on();
    w.failed(&log_of("tests::adds"));
    w.jobs(
        RUN,
        &[
            job(11, "test (ubuntu)", "failure"),
            never_started(12, "check (windows)"),
        ],
    );
    w.annotations(12, &[UNPAID]);
    let text = all(&w.preci(&["ci", &RUN.to_string()]));
    assert!(text.contains("tests::adds"), "{text}");
    assert!(text.contains("did not start check (windows)"), "{text}");
    assert!(text.contains("recent account payments"), "{text}");
    assert!(!text.contains("expired"), "{text}");
}

const WAIT: [&str; 4] = ["ci", "--wait", "--timeout", "200ms"];

/// Says it is no pass: exit 3, no tick, one line, and a command at the end.
fn no_result(out: &Output) -> String {
    let text = all(out);
    assert_eq!(out.status.code(), Some(3), "{text}");
    assert!(!text.contains('✓'), "{text}");
    assert!(text.trim_end().ends_with("`."), "a command: {text}");
    text
}

/// Pushed a moment ago: GitHub knows the commit and still lists only the run of the one before.
#[test]
fn the_run_of_an_older_commit_is_not_the_answer_for_a_pushed_one() {
    let w = World::on();
    let old = w.head();
    w.runs_of(&old, &[vec![passed_run(41)]], 1);
    w.commit();
    w.pushed();
    let head = w.head();
    w.runs_of(&head, &[vec![]], 0);

    let text = no_result(&w.preci(&WAIT));
    assert!(text.contains(&head[..7]), "{text}");
    assert_eq!(text.trim_end().lines().count(), 1, "{text}");
    let out = w.preci(&["ci"]);
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert!(all(&out).contains(&head[..7]), "{}", all(&out));

    // Then the run comes, and it is the one that counts.
    let query = format!("repos/acme/app/actions/runs?head_sha={head}&per_page=100&page=1");
    let none = fs::read_to_string(w.gh.path().join(name_of(&query))).unwrap();
    w.runs_of(&head, &[vec![passed_run(42)]], 1);
    w.answer(&format!("{query}.1"), &none);
    let out = w.preci(&["ci", "--wait"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert!(all(&out).contains(&head[..7]), "{}", all(&out));
}

/// No run will ever come, so nobody has to wait for the timeout.
#[test]
fn a_commit_that_is_not_pushed_is_said_at_once() {
    let w = World::on();
    w.pushed();
    let old = w.head();
    w.answer(
        "repos/acme/app/actions/runs?branch=feat&per_page=1",
        &json!({"total_count": 1, "workflow_runs": [run_json(41, "completed", Some("success"))]})
            .to_string(),
    );
    w.runs_of(&old, &[vec![passed_run(41)]], 1);
    w.commit();
    let head = w.head();
    let unknown = format!("repos/acme/app/commits/{head}");
    w.refuse(
        &unknown,
        &format!("gh: No commit found for SHA: {head} (HTTP 422)"),
    );
    let started = std::time::Instant::now();
    for args in [vec!["ci", "--wait"], vec!["ci"]] {
        let text = no_result(&w.preci(&args));
        assert!(text.contains(&head[..7]), "{text}");
        assert!(text.contains("git push"), "{text}");
        // The older result can still be read.
        assert!(text.contains("preci ci 41"), "{text}");
        assert_eq!(text.trim_end().lines().count(), 1, "{text}");
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(60));

    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "preci_ci", "arguments": {}}});
    let answer = mcp(&w, &[call])[0]["result"]["content"][0]["text"].to_string();
    assert!(
        answer.contains("git push") && !answer.contains('✓'),
        "{answer}"
    );
}

/// Such as a clone that follows only `main`: git keeps no note of the push, but GitHub knows.
#[test]
fn github_is_asked_when_git_does_not_know_about_the_push() {
    let w = World::on();
    w.commit();
    let head = w.head();
    w.answer(&format!("repos/acme/app/commits/{head}"), "{}");
    w.runs_of(&head, &[vec![passed_run(42)]], 1);
    let out = w.preci(&["ci", "--wait"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
}

/// Two workflows. The run of the first is done, and that of the second is not in the list yet.
#[test]
fn a_workflow_whose_run_is_not_listed_yet_keeps_it_from_passing() {
    let w = World::on();
    w.runs_pages(&[vec![passed_run(42)]], 1);
    let head = w.head();
    for sha in [SHA, &head] {
        let two = [
            suite(42, "completed", Some("success")),
            suite(43, "queued", None),
            // Of an app that never reports: not a workflow.
            json!({"id": 44, "status": "queued", "app": {"slug": "some-app"}}),
        ];
        w.suites(sha, &two);
    }
    let on_pr = [WAIT.as_slice(), &["7"]].concat();
    for args in [vec!["ci"], vec!["ci", "7"], WAIT.to_vec(), on_pr] {
        let text = no_result(&w.preci(&args));
        assert!(
            text.contains("1 more workflow run"),
            "what is missing: {text}"
        );
    }
    // A skipped run doesn't stand for the missing one either.
    w.runs_of(
        &head,
        &[vec![run_json(42, "completed", Some("skipped"))]],
        1,
    );
    w.suites(&head, &[suite(43, "queued", None)]);
    no_result(&w.preci(&["ci"]));

    w.runs_of(&head, &[vec![passed_run(42), passed_run(43)]], 2);
    let out = w.preci(&["ci", "--wait"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
}

/// GitHub makes the runs of one push one after the other.
#[test]
fn a_run_that_began_a_moment_ago_may_not_be_the_only_one() {
    let w = World::on();
    let now = humantime::format_rfc3339_seconds(std::time::SystemTime::now()).to_string();
    let mut run = passed_run(42);
    run["created_at"] = json!(now);
    w.runs_pages(&[vec![run.clone()]], 1);
    no_result(&w.preci(&["ci"]));
    no_result(&w.preci(&WAIT));
    run["created_at"] = json!("2026-01-01T10:00:00Z");
    w.runs_pages(&[vec![run]], 1);
    let out = w.preci(&["ci", "--wait"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
}

/// A token without the right to read checks.
#[test]
fn a_pass_says_when_github_did_not_tell_about_missing_runs() {
    let w = World::on();
    w.runs_pages(&[vec![passed_run(42)]], 1);
    let head = w.head();
    let path = format!("repos/acme/app/commits/{head}/check-suites?per_page=100&page=1");
    w.refuse(
        &path,
        "gh: Resource not accessible by personal access token (HTTP 403)",
    );
    let out = w.preci(&["ci"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert!(all(&out).contains("could not see"), "{}", all(&out));
}

/// The runs of HEAD, which is pushed, at the path that is asked for them.
fn head_runs(w: &World) -> String {
    w.pushed();
    let head = w.head();
    format!("repos/acme/app/actions/runs?head_sha={head}&per_page=100&page=1")
}

#[test]
fn a_wait_goes_on_when_the_connection_comes_back() {
    let w = World::on();
    let path = head_runs(&w);
    w.runs_of(&w.head(), &[vec![passed_run(42)]], 1);
    w.refuse(&path, "gh: Bad Gateway (HTTP 502)");
    let mut waiting = w
        .command(&["ci", "--wait", "--timeout", "60s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while w.calls().len() < 3 {
        assert!(waiting.try_wait().unwrap().is_none(), "it gave up");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let refused = w.gh.path().join(name_of(&format!("{path}.err")));
    fs::remove_file(refused).unwrap();
    let out = waiting.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
}

#[test]
fn a_wait_without_an_answer_says_why() {
    let w = World::on();
    let path = head_runs(&w);
    w.refuse(&path, "gh: Bad Gateway (HTTP 502)");
    // On a busy computer one call of the stub can take longer than a short wait.
    for limit in ["1s", "10s", "60s"] {
        let text = no_result(&w.preci(&["ci", "--wait", "--timeout", limit]));
        assert!(text.contains("Bad Gateway"), "{text}");
        if w.calls()
            .iter()
            .filter(|call| call.contains("head_sha"))
            .count()
            > 3
        {
            return;
        }
    }
    panic!("it asked only once: {:?}", w.calls());
}

/// Exit code 1 is also that of failed checks, so the text has to tell them apart.
#[test]
fn an_error_that_stays_ends_a_wait_at_once_and_is_not_called_failed() {
    let w = World::on();
    let path = head_runs(&w);
    let why = [
        "gh: Not Found (HTTP 404)",
        "gh: Resource not accessible by personal access token (HTTP 403)",
        "You are not logged into any GitHub hosts. To log in, run: gh auth login",
    ];
    for why in why {
        w.refuse(&path, why);
        for args in [["ci", "--wait"].as_slice(), &["ci"]] {
            let started = std::time::Instant::now();
            let out = w.preci(args);
            let text = all(&out);
            assert_eq!(out.status.code(), Some(1), "{why}: {text}");
            assert!(text.contains("says nothing about hosted CI"), "{text}");
            assert!(!text.contains('✗'), "{text}");
            assert!(started.elapsed().as_secs() < 60, "{why}");
        }
    }
}

#[test]
fn a_rate_limit_is_waited_for_only_within_the_timeout() {
    let w = World::on();
    let path = head_runs(&w);
    let limit = "gh: API rate limit exceeded for user ID 1. (HTTP 403)";
    let until = |secs: u64| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let core = json!({"limit": 5000, "remaining": 0, "reset": now.as_secs() + secs});
        json!({"resources": {"core": core}}).to_string()
    };
    w.refuse(&path, limit);
    w.answer("rate_limit", &until(1500));
    let started = std::time::Instant::now();
    let text = no_result(&w.preci(&["ci", "--wait", "--timeout", "10m"]));
    assert!(started.elapsed().as_secs() < 60);
    assert!(
        text.contains("in 26 minutes") || text.contains("in 25 minutes"),
        "{text}"
    );
    assert!(text.contains("UTC"), "{text}");

    // It ends in two seconds, and gh is not asked before.
    w.answer("rate_limit", &until(2));
    let before = w.calls().len();
    let out = w.preci(&["ci", "--wait", "--timeout", "4s"]);
    assert_eq!(out.status.code(), Some(3), "{}", all(&out));
    let asked = w.calls()[before..].iter().filter(|c| **c == path).count();
    assert!((2..=5).contains(&asked), "{asked}");
}

/// Such as a change of only the docs. The timeout is far away.
#[test]
fn a_wait_ends_when_no_run_seems_to_come() {
    let w = World::on();
    let path = head_runs(&w);
    let head = w.head();
    w.runs_of(&head, &[vec![]], 0);
    let short = |args: &[&str]| {
        w.command(args)
            .env("PRECI_TEST_CI_NO_RUN_MS", "100")
            .output()
            .unwrap()
    };
    let text = no_result(&short(&["ci", "--wait", "--timeout", "60s"]));
    assert!(text.contains("no workflow runs"), "{text}");
    assert!(text.trim_end().ends_with("`preci run`."), "{text}");
    assert!(!text.contains("ci --wait"), "it would end the same: {text}");

    // GitHub has begun one and doesn't list it yet, so it is worth to wait.
    w.suites(&head, &[suite(43, "queued", None)]);
    let before = w.calls().len();
    let text = no_result(&short(&["ci", "--wait", "--timeout", "2s"]));
    assert!(text.contains("ci --wait"), "{text}");
    let asked = w.calls()[before..].iter().filter(|c| **c == path).count();
    assert!(asked > 2, "{asked}");
}

/// HEAD, pushed, with a mark for run `id` and the files `tree`. Hosted CI skipped it.
fn skipped_with_mark(w: &World, id: &str, tree: &str) {
    let message = format!("work\n\nPreci-Verified: {id} {tree}");
    git(
        &w.fx,
        &["commit", "-q", "--amend", "--allow-empty", "-m", &message],
    );
    w.pushed();
    let skipped = run_json(42, "completed", Some("skipped"));
    w.runs_of(&w.head(), &[vec![skipped]], 1);
}

/// The id and the exit code of a new run of the checks.
fn local_run(w: &World) -> (String, Option<i32>) {
    let out = w.preci(&["run", "--json"]);
    let report: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", all(&out)));
    (report["id"].as_str().unwrap().into(), out.status.code())
}

/// `needed.txt` decides whether the check passes.
fn checked_world() -> World {
    let w = World::on();
    w.fx.write(
        ".preci.yml",
        "version: 1\nmode: block\nchecks:\n  unit:\n    run: [git, hash-object, needed.txt]\n",
    );
    w.fx.write("needed.txt", "x\n");
    git(&w.fx, &["add", "-A"]);
    git(&w.fx, &["commit", "-q", "-m", "checks"]);
    // Otherwise the guard stops the run, because the branch changes its own checks.
    git(&w.fx, &["branch", "-f", "main"]);
    w.commit();
    w
}

fn tree(w: &World) -> String {
    let out = preci_testkit::sandboxed("git")
        .current_dir(w.fx.dir.path())
        .args(["rev-parse", "HEAD^{tree}"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_commit_that_signoff_made_skip_was_checked_here() {
    let w = checked_world();
    let (id, code) = local_run(&w);
    assert_eq!(code, Some(0), "control");
    skipped_with_mark(&w, &id, &tree(&w));
    for args in [vec!["ci"], vec!["ci", "--wait"], vec!["ci", "--json"]] {
        let out = w.preci(&args);
        let text = all(&out);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {text}");
        assert!(text.contains(&id) && text.contains("here"), "{text}");
        assert!(!text.contains("nothing was checked"), "{text}");
        assert!(!text.contains("hosted CI passed"), "{text}");
    }
}

/// Anyone can write a mark, and a run on another computer is not here.
#[test]
fn a_mark_without_its_green_run_here_is_no_pass() {
    let w = checked_world();
    assert_eq!(local_run(&w).1, Some(0));
    skipped_with_mark(&w, "r_0123abcd", &tree(&w));
    for args in [vec!["ci"], vec!["ci", "--wait"]] {
        let text = no_result(&w.preci(&args));
        assert!(text.contains("can't confirm"), "{text}");
    }

    // The run is here, but it was red.
    fs::remove_file(w.fx.dir.path().join("needed.txt")).unwrap();
    git(&w.fx, &["commit", "-q", "-a", "-m", "without it"]);
    let (id, code) = local_run(&w);
    assert_eq!(code, Some(1), "control");
    skipped_with_mark(&w, &id, &tree(&w));
    no_result(&w.preci(&["ci"]));
}

/// The run was green for other files, so the skip is no reason to trust the commit.
#[test]
fn a_mark_for_other_files_or_none_says_that_nothing_was_checked() {
    let w = checked_world();
    let (id, _) = local_run(&w);
    let old = tree(&w);
    w.fx.write("more.txt", "y\n");
    git(&w.fx, &["add", "-A"]);
    git(&w.fx, &["commit", "-q", "-m", "more"]);
    skipped_with_mark(&w, &id, &old);
    let out = w.preci(&["ci"]);
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert!(all(&out).contains("nothing was checked"), "{}", all(&out));

    // The id of an old run beside the right files.
    skipped_with_mark(&w, &id, &tree(&w));
    no_result(&w.preci(&["ci"]));
}

/// GitHub knows how it ended, so there is nothing to wait for.
#[test]
fn a_failed_suite_without_a_listed_run_is_a_failure() {
    let w = World::on();
    w.runs_pages(&[vec![passed_run(42)]], 1);
    let head = w.head();
    let suites = [
        suite(42, "completed", Some("success")),
        suite(43, "completed", Some("failure")),
    ];
    w.suites(&head, &suites);
    for args in [vec!["ci"], vec!["ci", "--wait"]] {
        let out = w.preci(&args);
        assert_eq!(out.status.code(), Some(1), "{}", all(&out));
        assert!(all(&out).contains("hosted CI failed"), "{}", all(&out));
        // `gh run list` doesn't show it either.
        assert!(all(&out).contains("/check-suites`"), "{}", all(&out));
    }
}

/// HEAD, pushed, with a mark for run `id` and its own files. The runs are still to come.
fn marked(w: &World, id: &str) {
    let message = format!("work\n\nPreci-Verified: {id} {}", tree(w));
    git(
        &w.fx,
        &["commit", "-q", "--amend", "--allow-empty", "-m", &message],
    );
    w.pushed();
}

/// Signoff skips single jobs, so the run of a workflow with another job ends as a success.
#[test]
fn a_job_that_a_claim_made_skip_is_no_pass() {
    let w = checked_world();
    marked(&w, "r_0123abcd");
    w.runs_of(&w.head(), &[vec![passed_run(42)]], 1);
    w.jobs(42, &[job(1, "test", "skipped"), job(2, "lint", "success")]);
    for args in [vec!["ci"], vec!["ci", "--wait"]] {
        let text = no_result(&w.preci(&args));
        assert!(text.contains("can't confirm"), "{text}");
    }
}

#[test]
fn a_skipped_job_beside_a_passed_one_counts_with_its_green_run_here() {
    let w = checked_world();
    let (id, code) = local_run(&w);
    assert_eq!(code, Some(0), "control");
    marked(&w, &id);
    w.runs_of(&w.head(), &[vec![passed_run(42)]], 1);
    w.jobs(42, &[job(1, "test", "skipped"), job(2, "lint", "success")]);
    for args in [vec!["ci"], vec!["ci", "--wait"]] {
        let out = w.preci(&args);
        let text = all(&out);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {text}");
        assert!(text.contains(&id), "{text}");
    }
}

/// The run for the push skipped the job, and the one for the pull request ran it.
#[test]
fn a_job_that_ran_in_another_run_of_the_workflow_was_checked() {
    let w = checked_world();
    marked(&w, "r_0123abcd");
    let skipped = run_json(41, "completed", Some("skipped"));
    w.runs_of(&w.head(), &[vec![skipped, passed_run(42)]], 2);
    w.jobs(41, &[job(1, "test", "skipped")]);
    w.jobs(42, &[job(2, "test", "success")]);
    let out = w.preci(&["ci"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert!(all(&out).contains("hosted CI passed"), "{}", all(&out));
}

/// Such as the pull request of someone else. GitHub sends the message of the commit.
#[test]
fn a_claim_in_a_commit_that_this_clone_does_not_have_is_seen() {
    let w = World::on();
    let files = "7c3b7214d3f64da3c1b7cfc7bc3a7aa4878d891d";
    let mut run = passed_run(42);
    run["head_commit"] = json!({"id": SHA, "tree_id": files,
        "message": format!("work\n\nPreci-Verified: r_0123abcd {files}")});
    w.runs_pages(&[vec![run]], 1);
    w.jobs(42, &[job(1, "test", "skipped"), job(2, "lint", "success")]);
    let text = no_result(&w.preci(&["ci", "7"]));
    assert!(text.contains("can't confirm"), "{text}");
}

/// Workflows skip jobs for many reasons. Without a mark that is as good a pass as before.
#[test]
fn a_skipped_job_without_a_mark_changes_nothing() {
    let w = World::on();
    w.runs_pages(&[vec![passed_run(42)]], 1);
    w.jobs(
        42,
        &[job(1, "deploy", "skipped"), job(2, "test", "success")],
    );
    let out = w.preci(&["ci"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
}

#[test]
fn a_suite_that_never_ended_names_a_command_that_shows_it() {
    let w = World::on();
    w.runs_pages(&[vec![passed_run(42)]], 1);
    let head = w.head();
    let ok = suite(42, "completed", Some("success"));
    for how in ["stale", "cancelled", "action_required"] {
        w.suites(&head, &[ok.clone(), suite(43, "completed", Some(how))]);
        for args in [vec!["ci"], vec!["ci", "--wait"]] {
            let text = no_result(&w.preci(&args));
            let command = format!("gh api repos/acme/app/commits/{head}/check-suites");
            assert!(text.contains(&command), "{how}: {text}");
        }
    }
}

/// Workflows from before the condition had the tree id skip for any mark, also for an old one.
#[test]
fn a_job_that_an_old_mark_made_skip_is_no_pass() {
    let w = checked_world();
    let (id, code) = local_run(&w);
    assert_eq!(code, Some(0), "control");
    let old = tree(&w);
    w.fx.write("more.txt", "y\n");
    git(&w.fx, &["add", "-A"]);
    for mark in [format!("{id} {old}"), id.clone()] {
        let message = format!("more\n\nPreci-Verified: {mark}");
        git(
            &w.fx,
            &["commit", "-q", "--amend", "--allow-empty", "-m", &message],
        );
        w.pushed();
        w.runs_of(&w.head(), &[vec![passed_run(42)]], 1);
        w.jobs(42, &[job(1, "test", "skipped"), job(2, "lint", "success")]);
        for args in [vec!["ci"], vec!["ci", "--wait"]] {
            no_result(&w.preci(&args));
        }
        w.jobs(42, &[job(1, "test", "success"), job(2, "lint", "success")]);
        assert_eq!(w.preci(&["ci"]).status.code(), Some(0), "nothing skipped");
    }
}
