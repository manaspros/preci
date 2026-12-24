//! preci on a computer that is short of memory, through the real binary. What the computer "has"
//! comes from files and variables that only debug builds read, so nothing here fills it.

#![cfg(debug_assertions)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::Value;

const AGENT_ENV: [&str; 6] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
    "PRECI_AGENT_TIMEOUT",
];
const HANG: Duration = Duration::from_secs(120);

fn quoted(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap()
}

/// A computer of our own making, a repo with a remote, and the pre-push hook.
struct Place {
    fx: FixtureRepo,
    remote: tempfile::TempDir,
    extra: tempfile::TempDir,
}

impl Place {
    /// `checks`: the YAML below `checks:`, with TOOL for the fake tool and DIR for a folder
    /// outside the repo.
    fn new(top: &str, checks: &str) -> Place {
        let place = Place {
            fx: fixture("empty"),
            remote: tempfile::tempdir().unwrap(),
            extra: tempfile::tempdir().unwrap(),
        };
        place.computer(16_000, 12_000);
        place.config(top, checks);
        place.commit("checks");
        place.git(place.remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        let url = place.remote.path().to_string_lossy().into_owned();
        place.git(place.root(), &["remote", "add", "origin", &url]);
        let hooks = place.fx.repo.common_dir.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-push");
        let script = preci_agents::githook::script(&preci_testkit::preci_exe());
        std::fs::write(&hook, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        place
    }

    fn root(&self) -> &Path {
        self.fx.dir.path()
    }

    fn config(&self, top: &str, checks: &str) {
        let checks = checks.replace("TOOL", &quoted(&fake_tool_path())).replace(
            "DIR",
            &self.extra.path().to_string_lossy().replace('\\', "/"),
        );
        self.fx.write(
            ".preci.yml",
            &format!("version: 1\nmode: block\n{top}checks:\n{checks}"),
        );
    }

    fn computer(&self, total_mb: u64, left_mb: u64) {
        let text = format!("{total_mb} {left_mb} 8");
        std::fs::write(self.extra.path().join("computer"), text).unwrap();
    }

    fn with_env(&self, mut cmd: Command) -> Command {
        cmd.env("PRECI_TEST_MACHINE", self.extra.path().join("computer"))
            .env("NO_COLOR", "1")
            .stdin(Stdio::null());
        for v in AGENT_ENV {
            cmd.env_remove(v);
        }
        cmd
    }

    fn preci(&self, dir: &Path, args: &[&str]) -> Command {
        let mut cmd = self.with_env(preci_testkit::preci_command());
        cmd.args(args).current_dir(dir);
        cmd
    }

    fn git_cmd(&self, dir: &Path, args: &[&str]) -> Command {
        let mut cmd = self.with_env(preci_testkit::sandboxed("git"));
        cmd.arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args);
        cmd
    }

    fn git(&self, dir: &Path, args: &[&str]) {
        let out = self.git_cmd(dir, args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", all(&out));
    }

    fn commit(&self, message: &str) {
        self.git(self.root(), &["add", "-A"]);
        self.git(self.root(), &["commit", "-q", "-m", message]);
    }

    fn pushed(&self) -> bool {
        self.git_cmd(
            self.remote.path(),
            &["rev-parse", "--verify", "-q", "refs/heads/main"],
        )
        .output()
        .unwrap()
        .status
        .success()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.extra.path().join(name)
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.preci(self.root(), args).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", all(&out)))
    }
}

fn all(out: &Output) -> String {
    format!(
        "[{:?}] {}{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < HANG, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn piped(mut cmd: Command) -> Child {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// The disk is full, says the check, and the computer agrees.
const FULL_DISK: &str =
    "  build:\n    run: [TOOL, \"--say\", \"No space left on device\", \"--exit\", \"1\"]\n";

// ---- one budget for all runs ----

#[test]
fn six_runs_in_six_worktrees_share_one_budget() {
    let place = Place::new(
        "",
        "  heavy:\n    run: [TOOL, \"--count-in\", \"DIR/count\", \"--allocate-mb\", \"60\", \"--sleep-ms\", \"400\"]\n",
    );
    std::fs::create_dir_all(place.file("count")).unwrap();
    // 40 MB more than what stays free. That is too little for a second one also when preci has
    // learned that a check needs only 60 MB.
    place.computer(8_000, 1_064);
    let mut runs = Vec::new();
    for i in 0..6 {
        let tree = place.file(&format!("tree{i}"));
        let path = tree.to_string_lossy().into_owned();
        let branch = format!("b{i}");
        place.git(
            place.root(),
            &["worktree", "add", "-q", "-b", &branch, &path],
        );
        // Another commit each, or they would share one result.
        std::fs::write(tree.join("own.txt"), &branch).unwrap();
        place.git(&tree, &["add", "-A"]);
        place.git(&tree, &["commit", "-q", "-m", &branch]);
        runs.push(piped(place.preci(&tree, &["run", "--json"])));
    }
    for run in runs {
        let out = run.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", all(&out));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["checks"][0]["status"], "passed", "{report}");
    }
    let most = std::fs::read_to_string(place.file("count").join("most")).unwrap();
    assert_eq!(most.trim(), "1", "so many ran at the same time");
}

#[test]
fn a_killed_owner_of_a_slot_is_not_waited_for() {
    let place = Place::new(
        "",
        "  long:\n    run: [TOOL, \"--touch-file\", \"DIR/up\", \"--sleep-ms\", \"60000\"]\n  quick:\n    run: [TOOL]\n",
    );
    place.computer(8_000, 1_600);
    let mut owner = piped(place.preci(place.root(), &["run", "--only", "long"]));
    until("the long check runs", || place.file("up").exists());
    let status = place.json(&["status", "--json"]);
    assert!(
        status["running_now"][0]["check"]
            .as_str()
            .unwrap()
            .starts_with("long of "),
        "{status}"
    );
    let waiting = piped(place.preci(place.root(), &["run", "--only", "quick"]));
    until("the second run waits", || {
        let now = place.json(&["status", "--json"]);
        now["running_now"].as_array().unwrap().len() == 2
    });
    owner.kill().unwrap();
    owner.wait().unwrap();
    let out = waiting.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", all(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("number 1 in line, after `long of "),
        "{}",
        all(&out)
    );
}

/// A run whose only check runs preci in another repo. The computer has too little for a second
/// check, so one that waits for others gives up after 3 seconds and fails. Returns whether the
/// outer run passed, and what the inner one said.
fn nested(before: &str) -> (bool, String) {
    let inner = Place::new("", "  inner:\n    run: [TOOL]\n");
    let outer = Place::new("", "  x:\n    run: [TOOL]\n");
    let dir = inner.root().to_string_lossy().replace('\\', "/");
    // `preci` has no option for another folder, so the inner run starts through git.
    outer.config(
        "",
        &format!(
            "  outer:\n    run: [git, \"-C\", \"{dir}\", \"-c\", \"alias.p=!{before}{} run\", p]\n",
            preci_testkit::preci_exe()
                .to_string_lossy()
                .replace('\\', "/")
        ),
    );
    outer.commit("nested");
    outer.computer(8_000, 880);
    let out = outer
        .preci(outer.root(), &["run", "--json"])
        .env("PRECI_TEST_WAIT_MS", "3000")
        .output()
        .unwrap();
    let report: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", all(&out)));
    let log = report["checks"][0]["log_path"].as_str().unwrap();
    (out.status.success(), std::fs::read_to_string(log).unwrap())
}

#[test]
fn preci_inside_preci_does_not_wait_for_itself() {
    let (passed, log) = nested("");
    assert!(passed && !log.contains("waiting for memory"), "{log}");
    // Without the mark the inner run is a stranger. It waits for the outer one, which waits for it.
    let (passed, log) = nested("unset PRECI_INSIDE; ");
    assert!(!passed && log.contains("waiting for memory"), "{log}");
}

#[test]
fn two_runs_of_the_same_commit_share_one_result() {
    let place = Place::new(
        "",
        "  slow:\n    run: [TOOL, \"--append-to\", \"DIR/starts\", \"--wait-for-file\", \"DIR/go\"]\n",
    );
    let first = piped(place.preci(place.root(), &["run", "--json"]));
    until("the first run has started its check", || {
        place.file("starts").exists()
    });
    let second = piped(place.preci(place.root(), &["run"]));
    std::thread::sleep(Duration::from_millis(1500));
    std::fs::write(place.file("go"), "").unwrap();
    let (first, second) = (
        first.wait_with_output().unwrap(),
        second.wait_with_output().unwrap(),
    );
    assert!(first.status.success(), "{}", all(&first));
    assert!(second.status.success(), "{}", all(&second));
    let starts = std::fs::read_to_string(place.file("starts")).unwrap();
    assert_eq!(starts.lines().count(), 1, "the check ran twice");
    assert!(
        all(&second).contains("is checking the same commit now"),
        "{}",
        all(&second)
    );
}

// ---- the agent can always deliver ----

fn push(place: &Place, disk_mb: Option<u64>) -> Output {
    let mut cmd = place.git_cmd(place.root(), &["push", "origin", "main"]);
    if let Some(mb) = disk_mb {
        cmd.env("PRECI_TEST_DISK_MB", mb.to_string());
    }
    cmd.output().unwrap()
}

#[test]
fn a_push_goes_ahead_unchecked_when_the_computer_lacks_disk_space() {
    let place = Place::new("", FULL_DISK);
    let out = push(&place, Some(10));
    let text = all(&out);
    assert!(out.status.success() && place.pushed(), "{text}");
    assert!(text.contains("NOT CHECKED"), "{text}");
    assert!(text.contains("not enough disk space"), "{text}");
    assert!(
        !text.contains("failed"),
        "it is not called a failure: {text}"
    );
    let status = place.json(&["status", "--json"]);
    let result = status["last_run"]["result"].as_str().unwrap();
    assert!(result.starts_with("NOT CHECKED"), "{status}");
    // It never counts as a pass.
    let run = place.json(&["run", "--json"]);
    assert_ne!(run["checks"][0]["status"], "cached", "{run}");
}

#[test]
fn the_agent_reads_what_to_do_in_two_sentences() {
    let place = Place::new("", FULL_DISK);
    let out = place
        .preci(place.root(), &["run", "--agent"])
        .env("PRECI_TEST_DISK_MB", "10")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("NOT CHECKED"), "{text}");
    assert!(text.contains("Commit and push"), "{text}");
    assert!(text.contains("don't debug it"), "{text}");
    assert!(text.chars().count() <= 1600);
}

/// Under an agent the hook starts the run in the background, and that one must use them, too.
#[test]
fn a_push_of_an_agent_is_checked_with_the_merged_checks() {
    let place = Place::new("", "  unit:\n    run: [TOOL, \"--exit\", \"1\"]\n");
    place.git(
        place.root(),
        &["push", "-q", "--no-verify", "origin", "main"],
    );
    place.config("", "  unit:\n    run: [TOOL]\n");
    place.fx.write("more.txt", "x");
    place.commit("a change and an easier check");
    let out = place
        .git_cmd(place.root(), &["push", "origin", "main:next"])
        .env("PRECI_AGENT_TIMEOUT", "5m")
        .output()
        .unwrap();
    let text = all(&out);
    assert!(!out.status.success() && text.contains("unit"), "{text}");
    assert!(text.contains("also changes CI files"), "{text}");
}

#[test]
fn a_real_failure_in_another_check_still_blocks() {
    let place = Place::new(
        "",
        &format!("{FULL_DISK}  test:\n    run: [TOOL, \"--exit\", \"1\"]\n"),
    );
    let out = push(&place, Some(10));
    assert!(!out.status.success() && !place.pushed(), "{}", all(&out));
}

#[test]
fn the_same_words_with_room_on_the_disk_block() {
    let place = Place::new("", FULL_DISK);
    let out = push(&place, Some(50_000));
    assert!(!out.status.success() && !place.pushed(), "{}", all(&out));
}

#[test]
fn a_limit_of_the_repo_itself_blocks() {
    let place = Place::new(
        "",
        "  build:\n    memory: 60MB\n    run: [TOOL, \"--allocate-mb\", \"300\", \"--sleep-ms\", \"2000\"]\n",
    );
    let out = push(&place, None);
    let text = all(&out);
    assert!(!out.status.success() && !place.pushed(), "{text}");
    assert!(text.contains("its own limit of 60 MB"), "{text}");
}

#[test]
fn the_repo_can_say_that_an_unchecked_push_waits() {
    let place = Place::new("on_no_resources: block\n", FULL_DISK);
    let out = push(&place, Some(10));
    assert!(!out.status.success() && !place.pushed(), "{}", all(&out));
    assert!(
        all(&out).contains("on_no_resources: block"),
        "{}",
        all(&out)
    );
}

#[test]
fn a_commit_is_never_held() {
    let place = Place::new("on_no_resources: block\n", FULL_DISK);
    place.fx.write("more.txt", "x");
    place.git(place.root(), &["add", "-A"]);
    let out = place
        .git_cmd(place.root(), &["commit", "-m", "more"])
        .env("PRECI_TEST_DISK_MB", "10")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", all(&out));
}

// ---- runs that outlast the tool call of an agent ----

const GATED: &str =
    "  slow:\n    run: [TOOL, \"--touch-file\", \"DIR/up\", \"--wait-for-file\", \"DIR/go\"]\n";

#[test]
fn a_long_run_goes_on_and_the_agent_learns_how_to_wait() {
    let place = Place::new("", GATED);
    let out = place
        .preci(place.root(), &["run", "--agent"])
        .env("PRECI_AGENT_TIMEOUT", "4s")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(3), "{}", all(&out));
    let id = text
        .split_whitespace()
        .find(|w| w.starts_with("r_"))
        .unwrap()
        .trim_matches(|c: char| !c.is_alphanumeric());
    assert!(
        text.contains(&format!("`preci wait {id} --timeout 9m`")),
        "{text}"
    );
    until("the check runs", || place.file("up").exists());
    let still = place
        .preci(place.root(), &["wait", id, "--timeout", "300ms"])
        .env("PRECI_TEST_QUIET_MS", "100")
        .output()
        .unwrap();
    assert_eq!(still.status.code(), Some(3), "{}", all(&still));
    assert!(
        String::from_utf8_lossy(&still.stderr).contains("0 of 1 checks done, running: slow"),
        "{}",
        all(&still)
    );
    std::fs::write(place.file("go"), "").unwrap();
    let done = place
        .preci(place.root(), &["wait", id, "--timeout", "60s"])
        .output()
        .unwrap();
    assert_eq!(done.status.code(), Some(0), "{}", all(&done));
}

#[test]
fn a_short_run_under_an_agent_reads_as_always() {
    let place = Place::new("", "  bad:\n    run: [TOOL, \"--exit\", \"1\"]\n");
    let out = place
        .preci(place.root(), &["run", "--agent"])
        .env("CLAUDECODE", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("preci ✗"), "{text}");
}

/// Codex cuts a command after 10 seconds, and only its thread id says that it is Codex.
#[test]
fn codex_gets_the_hand_over_before_its_own_limit() {
    let place = Place::new("", GATED);
    let out = place
        .preci(place.root(), &["run"])
        .env("CODEX_THREAD_ID", "0199")
        .output()
        .unwrap();
    std::fs::write(place.file("go"), "").unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", all(&out));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--timeout 9m`"), "{text}");
}

#[test]
fn a_killed_agent_leaves_no_check_behind() {
    let place = Place::new(
        "",
        "  slow:\n    run: [TOOL, \"--touch-file\", \"DIR/up\", \"--beat\", \"DIR/beat\", \"--sleep-ms\", \"60000\"]\n",
    );
    let mut cmd = place.preci(place.root(), &["run", "--agent"]);
    cmd.env("CLAUDECODE", "1");
    let mut run = piped(cmd);
    let beat = place.file("beat");
    until("the check runs", || beat.exists());
    run.kill().unwrap();
    run.wait().unwrap();
    // The check writes to the file all the time. When that stops, it is gone.
    until("the check has ended", || {
        let before = std::fs::read(&beat).unwrap_or_default();
        std::thread::sleep(Duration::from_millis(700));
        before == std::fs::read(&beat).unwrap_or_default()
    });
}

#[test]
fn a_push_of_an_agent_waits_in_the_background_and_then_goes_through() {
    let place = Place::new("", GATED);
    let mut cmd = place.git_cmd(place.root(), &["push", "origin", "main"]);
    cmd.env("PRECI_AGENT_TIMEOUT", "4s");
    let out = cmd.output().unwrap();
    let text = all(&out);
    assert!(!out.status.success() && !place.pushed(), "{text}");
    assert!(text.contains("push again"), "{text}");
    std::fs::write(place.file("go"), "").unwrap();
    let runs = place.fx.repo.common_dir.join("preci/runs");
    until("the background run is done", || {
        std::fs::read_dir(&runs)
            .unwrap()
            .flatten()
            .any(|d| d.path().join("done").exists())
    });
    let mut again = place.git_cmd(place.root(), &["push", "origin", "main"]);
    again.env("PRECI_AGENT_TIMEOUT", "60s");
    let out = again.output().unwrap();
    assert!(out.status.success() && place.pushed(), "{}", all(&out));
}

// ---- explained ----

#[test]
fn explain_memory_lists_every_setting() {
    let place = Place::new("", "  a:\n    run: [TOOL]\n");
    let out = place
        .preci(place.root(), &["explain", "memory"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    for (name, _) in preci_runner::tame::settings() {
        assert!(text.contains(name), "{name}: {text}");
    }
}
