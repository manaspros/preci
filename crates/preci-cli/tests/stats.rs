//! `preci stats`: only what preci knows happened.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::{Value, json};

struct World {
    fx: FixtureRepo,
    cfg: tempfile::TempDir,
}

impl World {
    /// A repo whose one check exits with `code`.
    fn new(code: u8) -> World {
        let fx = fixture("empty");
        let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
        fx.write(
            ".preci.yml",
            &format!(
                "version: 1\nmode: block\nchecks:\n  unit:\n    run: [\"{tool}\", \"--exit\", \"{code}\"]\n"
            ),
        );
        let w = World {
            fx,
            cfg: tempfile::tempdir().unwrap(),
        };
        w.git(&["add", "-A"]);
        w.git(&["commit", "-q", "-m", "checks"]);
        w
    }

    fn git(&self, args: &[&str]) {
        let out = preci_testkit::sandboxed("git")
            .arg("-C")
            .arg(self.fx.dir.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = preci_testkit::preci_command();
        cmd.args(args)
            .current_dir(self.fx.dir.path())
            .env("PRECI_CONFIG_DIR", self.cfg.path());
        cmd
    }

    fn preci(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.preci(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", all(&out));
        all(&out)
    }

    /// What git's pre-push hook does for a push of HEAD.
    fn push(&self) -> Option<i32> {
        self.push_with("NO_COLOR", "1")
    }

    fn push_with(&self, name: &str, value: &str) -> Option<i32> {
        let head = self.fx.repo.head().unwrap();
        let mut child = self
            .command(&["hook", "git", "pre-push", "origin"])
            .env(name, value)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let refs = format!(
            "refs/heads/main {head} refs/heads/main {}\n",
            "0".repeat(40)
        );
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), refs.as_bytes()).unwrap();
        child.wait_with_output().unwrap().status.code()
    }

    fn folder(&self) -> PathBuf {
        self.cfg.path().join("preci").join("stats")
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.preci(&[&["stats", "--json"], args].concat());
        assert_eq!(out.status.code(), Some(0), "{}", all(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn all(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn never_added_nothing_is_counted_or_written() {
    let w = World::new(1);
    w.preci(&["run"]);
    assert_eq!(w.push(), Some(1));
    assert!(!w.folder().exists());
    let out = w.preci(&["stats"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(all(&out).contains("`preci add stats`"), "{}", all(&out));
}

#[test]
fn blocked_pushes_are_counted_and_minutes_need_a_known_length() {
    let w = World::new(1);
    w.ok(&["add", "stats"]);
    assert_eq!(w.push(), Some(1));
    assert_eq!(w.push(), Some(1));
    let s = w.json(&[]);
    assert_eq!(s["pushes_blocked"], 2, "{s}");
    assert_eq!(s["commits_blocked"], 1, "{s}");
    assert_eq!(s["checks_run"], 2, "{s}");
    assert_eq!(s["minutes_not_spent"], Value::Null, "{s}");
    assert_eq!(s["money"], Value::Null, "{s}");
    let text = w.ok(&["stats"]);
    assert!(text.contains("--job"), "says how to add a length: {text}");

    w.ok(&["stats", "--job", "test=8m"]);
    let s = w.json(&[]);
    // One commit would have started CI once, however often it was pushed.
    assert_eq!(s["minutes_not_spent"], 8.0, "{s}");
    assert_eq!(s["money"], Value::Null, "{s}");
    let text = w.ok(&["stats"]);
    assert!(text.contains("Estimate") && !text.contains('$'), "{text}");

    w.ok(&["stats", "--job", "test=8m", "--price", "0.008"]);
    assert_eq!(w.json(&[])["money"], 0.064);

    // Removing old runs keeps the numbers.
    fs::remove_dir_all(w.fx.dir.path().join(".git/preci")).unwrap();
    assert_eq!(w.json(&[])["pushes_blocked"], 2);

    w.ok(&["remove", "stats"]);
    assert!(!w.folder().exists());
}

/// Under an agent the checks of a push run in the background.
#[test]
fn a_push_held_under_an_agent_is_counted_once() {
    let w = World::new(1);
    w.ok(&["add", "stats"]);
    assert_eq!(w.push_with("PRECI_AGENT_TIMEOUT", "5m"), Some(1));
    let s = w.json(&[]);
    assert_eq!(
        (&s["pushes_blocked"], &s["checks_run"]),
        (&json!(1), &json!(1)),
        "{s}"
    );
}

#[cfg(debug_assertions)]
#[test]
fn a_push_that_goes_ahead_unchecked_was_not_stopped() {
    let w = World::new(1);
    let config = w.fx.dir.path().join(".preci.yml");
    let text = fs::read_to_string(&config).unwrap();
    let full = "\"--say\", \"No space left on device\", \"--exit\"";
    fs::write(&config, text.replace("\"--exit\"", full)).unwrap();
    w.git(&["commit", "-q", "-am", "a full disk"]);
    w.ok(&["add", "stats"]);
    assert_eq!(w.push_with("PRECI_TEST_DISK_MB", "10"), Some(0));
    let s = w.json(&[]);
    assert_eq!(
        (&s["pushes_blocked"], &s["checks_run"]),
        (&json!(0), &json!(0)),
        "{s}"
    );
}

#[test]
fn cached_checks_are_counted_apart_and_since_leaves_out_old_numbers() {
    let w = World::new(0);
    w.ok(&["add", "stats"]);
    w.ok(&["run"]);
    w.ok(&["run"]);
    let s = w.json(&[]);
    assert_eq!(
        (&s["checks_run"], &s["checks_cached"]),
        (&json!(1), &json!(1)),
        "{s}"
    );
    assert_eq!(s["pushes_blocked"], 0);

    let file = fs::read_dir(w.folder())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .unwrap();
    let mut events = fs::read_to_string(&file).unwrap();
    events.push_str("{\"kind\":\"blocked\",\"at\":1000,\"commit\":\"old\"}\n");
    fs::write(&file, events).unwrap();
    assert_eq!(w.json(&["--since", "30d"])["pushes_blocked"], 0);
    assert_eq!(w.json(&[])["pushes_blocked"], 1);
    let out = w.preci(&["stats", "--since", "soon"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(all(&out).contains("30d"), "{}", all(&out));
}

#[test]
fn with_the_ci_part_lengths_come_from_gh_and_a_public_repo_costs_nothing() {
    let w = World::new(1);
    w.git(&["remote", "add", "origin", "https://github.com/acme/app.git"]);
    w.ok(&["add", "stats"]);
    w.ok(&["add", "ci"]);
    assert_eq!(w.push(), Some(1));

    let gh = tempfile::tempdir().unwrap();
    let answer =
        |name: &str, body: Value| fs::write(gh.path().join(name), body.to_string()).unwrap();
    answer(
        "repos_acme_app",
        json!({"default_branch": "main", "private": false}),
    );
    answer(
        "repos_acme_app_actions_runs_status_success_per_page_10",
        json!({"workflow_runs": [{"id": 1, "event": "push"}, {"id": 2, "event": "schedule"}]}),
    );
    answer(
        "repos_acme_app_actions_runs_1_jobs_filter_latest_per_page_100",
        json!({"jobs": [{"name": "test", "conclusion": "success",
            "started_at": "2026-01-01T10:00:00Z", "completed_at": "2026-01-01T10:06:00Z"}]}),
    );
    let out = w
        .command(&["stats", "--json", "--price", "0.008"])
        .env("STUB_GH_DIR", gh.path())
        .env("PRECI_TEST_GH", preci_stubs::gh_path())
        .output()
        .unwrap();
    let s: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", all(&out)));
    assert_eq!(s["minutes_not_spent"], 6.0, "{s}");
    assert_eq!(s["money"], Value::Null, "public repos cost nothing: {s}");
    assert_eq!(s["public_repo"], true, "{s}");
}
