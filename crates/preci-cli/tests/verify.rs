//! `preci verify` and the push hooks of an org repo: the checks run on a clean copy of the commit,
//! and the signed result is sent once the remote has it.
//!
//! The server is the stand-in of `preci-client`, except in the last test, which starts the real
//! one. The remote is a bare repo on this computer behind a github.com address (`insteadOf`).
//! Debug builds only: approving, polling and the wait for a push are shortened by test hooks.
#![cfg(debug_assertions)]

mod failing_git;
#[path = "../../preci-client/tests/support/mod.rs"]
mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use failing_git::FailingGit;
use preci_attest::dsse::Envelope;
use preci_attest::keys::{PublicKey, SecretKey};
use preci_attest::statement::{Outcome, RunResult, RunStatement, open_run};
use preci_client::{Client, ClientError};
use preci_core::report::Compliance;
use preci_testkit::{fake_tool_path, preci_command, preci_exe, sandboxed, write_program};
use serde_json::Value;
use sha2::{Digest, Sha256};
use support::{DEVICE_ID, Fake, NONCE, bundle, bundle_for};
use tempfile::TempDir;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

const GITHUB: &str = "https://github.com/acme/web.git";

/// Only stops a hung test; nothing is measured against it.
const HANG: Duration = Duration::from_secs(120);

/// How long a waiting sender keeps asking, where a test needs it to give up. Long enough for a
/// slow machine to answer once.
const GIVE_UP_MS: &str = "3000";

fn quoted(path: &Path) -> String {
    serde_json::to_string(&path.to_string_lossy().replace('\\', "/")).unwrap()
}

fn tool() -> String {
    quoted(&fake_tool_path())
}

/// `[fake-tool, <args>]`, where `args` is the rest of a YAML list.
fn run(args: &str) -> String {
    format!("[{}, {args}]", tool())
}

/// `  <name>: { run: [fake-tool, <args>]<extra> }`
fn check_with(name: &str, args: &str, extra: &str) -> String {
    format!("  {name}: {{ run: {}{extra} }}\n", run(args))
}

fn check(name: &str, exit: i32) -> String {
    check_with(name, &format!("--exit, \"{exit}\""), "")
}

/// A check that passes only where `file` exists.
fn needs(name: &str, file: &str) -> String {
    check_with(
        name,
        &format!("--wait-for-file, \"{file}\", --wait-cap-ms, \"100\""),
        "",
    )
}

fn enforced(checks: &str) -> String {
    format!("stage: enforce\nmode: block\nguard: warn\nchecks:\n{checks}")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[track_caller]
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < HANG, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// A clone on branch `feature`, one commit ahead of `main`, whose remote is a bare repo.
struct Clone {
    dir: TempDir,
    remote: TempDir,
}

impl Clone {
    fn new(preci_yml: &str) -> Clone {
        let c = Clone {
            dir: tempfile::tempdir().unwrap(),
            remote: tempfile::tempdir().unwrap(),
        };
        git(c.remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        let p = c.path();
        git(p, &["init", "-q", "-b", "main"]);
        git(p, &["config", "core.autocrlf", "false"]);
        git(p, &["remote", "add", "origin", GITHUB]);
        let bare = c.remote.path().to_string_lossy().replace('\\', "/");
        git(p, &["config", &format!("url.{bare}.insteadOf"), GITHUB]);
        c.write("README.md", "hello\n");
        c.write(".gitignore", "*.ignored\n");
        c.write(".preci.yml", preci_yml);
        c.commit();
        git(p, &["push", "-q", "origin", "main"]);
        git(p, &["checkout", "-q", "-b", "feature"]);
        c.write("feature.txt", "one\n");
        c.commit();
        c
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn state(&self) -> PathBuf {
        self.path().join(".git/preci")
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path().join(name), text).unwrap();
    }

    fn commit(&self) {
        git(self.path(), &["add", "-A"]);
        git(self.path(), &["commit", "-q", "-m", "x"]);
    }

    fn head(&self) -> String {
        git(self.path(), &["rev-parse", "HEAD"])
    }

    fn push(&self) {
        git(self.path(), &["push", "-q", "--force", "origin", "feature"]);
    }

    fn preci(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        cmd.current_dir(self.path())
            .args(args)
            .stdin(Stdio::null())
            .env("PRECI_TEST_POLL_MS", "50")
            .env_remove("PRECI_TEST_APPROVE_CODE");
        for name in AGENT_ENV {
            cmd.env_remove(name);
        }
        cmd
    }

    #[track_caller]
    fn approved(&self) {
        let out = self
            .preci(&["approve", "policy"])
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
    }

    /// `preci verify <args>`, which must end with `code`.
    #[track_caller]
    fn verify(&self, code: i32, args: &[&str]) -> String {
        let out = self.preci(&["verify"]).args(args).output().unwrap();
        let said = text(&out);
        assert_eq!(out.status.code(), Some(code), "{said}");
        said
    }

    /// The Claude Code hook before `git push`.
    fn hook_command(&self) -> (Command, String) {
        let payload = serde_json::json!({
            "tool_name": "Bash",
            "tool_input": {"command": "git push"},
            "cwd": self.path(),
        });
        let mut cmd = self.preci(&["hook", "claude", "pre-tool-use"]);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        (cmd, payload.to_string())
    }

    #[track_caller]
    fn hook_with(&self, code: i32, set: impl FnOnce(&mut Command)) -> String {
        let (mut cmd, payload) = self.hook_command();
        set(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(payload.as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        let said = text(&out);
        assert_eq!(out.status.code(), Some(code), "{said}");
        said
    }

    #[track_caller]
    fn hook(&self, code: i32) -> String {
        self.hook_with(code, |_| {})
    }

    /// The saved results that were not sent yet.
    fn outbox(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.state().join("outbox"))
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect()
    }

    /// The folders verified runs work in.
    fn worktrees(&self) -> Vec<PathBuf> {
        let folders = |dir: PathBuf| {
            let entries = std::fs::read_dir(dir).into_iter().flatten();
            entries.map(|e| e.unwrap().path()).filter(|p| p.is_dir())
        };
        // The config folder that `preci_command` gives to every command of this test.
        let cmd = preci_command();
        let (_, dir) = cmd
            .get_envs()
            .find(|(name, _)| *name == "PRECI_CONFIG_DIR")
            .unwrap();
        folders(Path::new(dir.unwrap()).join("preci/trees"))
            .flat_map(folders)
            .collect()
    }

    fn status(&self) -> String {
        text(&self.preci(&["status"]).output().unwrap())
    }
}

struct Org {
    fake: Fake,
    signer: SecretKey,
}

impl Org {
    fn new() -> Org {
        let org = Org {
            fake: Fake::start(),
            signer: SecretKey::generate(),
        };
        org.fake.with(|d| d.enroll_token = Some("once".into()));
        let out = preci_command()
            .args(["login", &org.fake.url, "--enroll-token", "once"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        org
    }

    fn block(&self) -> String {
        format!(
            "org: {{ server: \"{}\", bundle_keys: [\"{}\"] }}\n",
            self.fake.url,
            self.signer.public()
        )
    }

    fn release(&self, version: u64, rest: &str) {
        let yml = format!(
            "name: acme\nallow: [[{}], [git], [node], [no-such-tool-here]]\n{rest}",
            tool()
        );
        self.fake
            .publish(bundle(version, &[("org.yml", &yml)], &self.signer));
    }

    /// An org whose policy is `rest`, and a clone in which its commands are approved.
    fn with(rest: &str) -> (Org, Clone) {
        let org = Org::new();
        org.release(1, rest);
        let c = Clone::new(&org.block());
        c.approved();
        (org, c)
    }

    /// Everything that was submitted, with its signature checked.
    fn submitted(&self) -> Vec<RunStatement> {
        let (sent, key) = self
            .fake
            .with(|d| (d.submitted.clone(), d.device_key.clone().unwrap()));
        let key = PublicKey::parse(&key).unwrap();
        sent.iter()
            .map(|body| {
                let env: Envelope = serde_json::from_value(body["envelope"].clone()).unwrap();
                open_run(&env, &key).unwrap()
            })
            .collect()
    }

    /// The one result that was submitted.
    #[track_caller]
    fn only(&self) -> RunStatement {
        let mut sent = self.submitted();
        assert_eq!(sent.len(), 1);
        sent.remove(0)
    }

    #[track_caller]
    fn last(&self) -> RunStatement {
        self.submitted().pop().expect("a submitted result")
    }
}

fn statuses(s: &RunStatement) -> Vec<(&str, Outcome)> {
    let checks = s.predicate.checks.iter();
    checks.map(|c| (c.name.as_str(), c.status)).collect()
}

fn other_os() -> &'static str {
    if cfg!(target_os = "linux") {
        "windows"
    } else {
        "linux"
    }
}

// ---- what runs ------------------------------------------------------------------------------

/// `npm ci` does that to the program of a package that is a folder of the repo. It happens in each
/// clean copy, so to run the checks again can't help.
#[cfg(unix)]
#[test]
fn a_program_that_setup_makes_executable_is_named_with_the_command_that_helps() {
    let make = r#"require("fs").chmodSync("tool.js", 0o755)"#;
    let (_org, c) = Org::with(&format!(
        "setup: [[node, -e, {}]]\n{}",
        serde_json::to_string(make).unwrap(),
        enforced(&check("test", 0))
    ));
    c.write("tool.js", "#!/usr/bin/env node\n");
    c.commit();
    let command = "git add --chmod=+x tool.js";
    for _ in 0..2 {
        let said = c.verify(1, &["--no-submit"]);
        assert!(said.contains("tool.js became executable"), "{said}");
        assert!(said.contains(&format!("`{command}`")), "{said}");
        assert!(!said.contains("the next run accepts it"), "{said}");
    }

    let words: Vec<&str> = command.split(' ').skip(1).collect();
    git(c.path(), &words);
    git(c.path(), &["commit", "-q", "-m", "It may run"]);
    c.verify(0, &["--no-submit"]);
}

/// In a clean copy of the commit a second run changes the same file again.
#[test]
fn a_file_that_setup_writes_is_not_promised_to_be_accepted_next_time() {
    let write = r#"require("fs").appendFileSync("notes.txt", "more\n")"#;
    let (_org, c) = Org::with(&format!(
        "setup: [[node, -e, {}]]\n{}",
        serde_json::to_string(write).unwrap(),
        enforced(&check("test", 0))
    ));
    c.write("notes.txt", "words\n");
    c.commit();
    for _ in 0..2 {
        let said = c.verify(1, &["--no-submit"]);
        assert!(said.contains("notes.txt changed"), "{said}");
        assert!(said.contains("A verified run accepts no change"), "{said}");
        assert!(!said.contains("the next run accepts it"), "{said}");
    }
}

#[test]
fn verified_run_uses_committed_files_only() {
    let (org, c) = Org::with(&enforced(&needs("test", "fix.txt")));
    c.push();
    c.write("fix.txt", "never committed\n");
    let out = c.preci(&["run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    c.verify(1, &[]);
    assert_eq!(org.last().predicate.result, RunResult::Failed);
    c.hook(2);

    c.commit();
    c.push();
    c.verify(0, &[]);
    assert_eq!(org.last().predicate.result, RunResult::Passed);
}

#[test]
fn attestation_binds_commit_tree_and_nonce() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    c.push();
    let said = c.verify(0, &[]);
    assert!(said.contains("accepted"), "{said}");

    let s = org.only();
    let p = &s.predicate;
    assert_eq!(s.repo, "github.com/acme/web");
    assert_eq!(s.commit, c.head());
    assert_eq!(p.tree, git(c.path(), &["rev-parse", "HEAD^{tree}"]));
    assert_eq!(p.base_commit, git(c.path(), &["rev-parse", "main"]));
    assert_eq!((p.nonce.as_str(), p.device_id.as_str()), (NONCE, DEVICE_ID));
    assert_eq!(
        (p.result, p.compliance),
        (RunResult::Passed, Compliance::Compliant)
    );
    assert_eq!(p.bundle_version, 1);
    assert_eq!(statuses(&s), [("test", Outcome::Passed)]);
    assert!(p.checks[0].required);
    assert!(p.finished_at >= p.started_at);
    assert_eq!(p.platform.arch, std::env::consts::ARCH);
    // These tests are built by cargo, so there is a Rust here.
    let rust = &p.platform.toolchain["rust"];
    assert!(rust.starts_with(|c: char| c.is_ascii_digit()), "{rust}");

    let out = c.preci(&["run", "--json"]).output().unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["config_hash"], p.config_hash.as_str());
    // The nonce was asked for before the result was sent.
    let calls = org.fake.requests();
    let at = |path: &str| calls.iter().position(|r| r.ends_with(path)).unwrap();
    assert!(at("/nonces") < at("/attestations"));
    assert!(c.outbox().is_empty());
}

#[test]
fn cached_pass_is_not_reused() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    c.push();
    for _ in 0..2 {
        assert_eq!(c.preci(&["run"]).status().unwrap().code(), Some(0));
    }
    let out = c.preci(&["run", "--json"]).output().unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["checks"][0]["status"], "cached", "{report}");
    for _ in 0..2 {
        let said = c.verify(0, &[]);
        assert!(said.contains("1 check passed"), "{said}");
        assert_eq!(statuses(&org.last()), [("test", Outcome::Passed)]);
    }
    let logs = std::fs::read_dir(c.state().join("runs")).unwrap();
    let logs = logs.filter(|run| run.as_ref().unwrap().path().join("test.log").exists());
    assert_eq!(logs.count(), 3, "one real run, and each verified one");
}

#[test]
fn path_filter_does_not_skip() {
    let filtered = check_with("test", "--exit, \"0\"", ", paths: [\"src/**\"]");
    let (org, c) = Org::with(&enforced(&filtered));
    c.push();
    let out = c.preci(&["run"]).output().unwrap();
    assert!(
        text(&out).contains("nothing needed to run"),
        "{}",
        text(&out)
    );
    c.verify(0, &[]);
    assert_eq!(statuses(&org.only()), [("test", Outcome::Passed)]);
}

#[test]
fn local_guard_approval_is_not_used() {
    let policy = format!(
        "stage: enforce\nguard: block\nprotected: [LICENSE]\nchecks:\n{}",
        check("test", 0)
    );
    let (org, c) = Org::with(&policy);
    c.write("LICENSE", "mine\n");
    c.commit();
    c.push();
    let out = c.preci(&["run", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let approve = c
        .preci(&["approve", report["id"].as_str().unwrap()])
        .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
        .output()
        .unwrap();
    assert!(approve.status.success(), "{}", text(&approve));
    assert_eq!(c.preci(&["run"]).status().unwrap().code(), Some(0));

    c.verify(2, &[]);
    let guard = org.only().predicate.guard;
    assert_eq!(guard[0].file.as_deref(), Some("LICENSE"));
    assert_eq!(guard[0].message, "", "it could quote source");
}

/// Someone who holds an old bundle of another server must not get its policy judged by here.
#[test]
fn policy_signed_for_another_server_verifies_nothing() {
    let org = Org::new();
    let policy = format!(
        "name: acme\nallow: [[{}]]\n{}",
        tool(),
        enforced(&check("theirs", 0))
    );
    let files = [("org.yml", policy.as_str())];
    let other = bundle_for("https://other.example.com", 1, &files, &org.signer);
    org.fake.publish(other);
    let c = Clone::new(&format!("{}checks:\n{}", org.block(), check("ours", 0)));
    c.approved();
    c.push();
    for said in [c.verify(0, &[]), c.verify(0, &["--approved"]), c.hook(0)] {
        assert!(said.contains("not verified"), "{said}");
        assert!(said.contains("https://other.example.com"), "{said}");
    }
    assert!(org.submitted().is_empty());
    assert!(c.outbox().is_empty());

    org.fake
        .publish(bundle_for(&org.fake.url, 1, &files, &org.signer));
    c.approved();
    c.verify(0, &[]);
    let names: Vec<String> = org
        .only()
        .predicate
        .checks
        .iter()
        .map(|c| c.name.clone())
        .collect();
    assert!(names.contains(&"theirs".to_string()), "{names:?}");
}

#[test]
fn failing_check_signs_failed_and_exits_1() {
    let checks = format!("{}{}", check("good", 0), check("bad", 1));
    let (org, c) = Org::with(&enforced(&checks));
    c.push();
    c.verify(1, &[]);
    let s = org.only();
    assert_eq!(s.predicate.result, RunResult::Failed);
    assert_eq!(
        statuses(&s),
        [("good", Outcome::Passed), ("bad", Outcome::Failed)]
    );
}

#[test]
fn failing_optional_check_is_no_pass() {
    let optional = check_with("extra", "--exit, \"1\"", ", required: false");
    let checks = format!("{}{optional}", check("test", 0));
    let (org, c) = Org::with(&enforced(&checks));
    c.push();
    c.verify(1, &[]);
    assert_eq!(org.only().predicate.result, RunResult::Failed);
}

#[test]
fn check_failing_on_base_too_still_exits_1() {
    // `fix.txt` is missing on `main` as well.
    let (org, c) = Org::with(&enforced(&needs("test", "fix.txt")));
    c.push();
    c.verify(1, &[]);
    c.verify(1, &[]);
    assert_eq!(org.last().predicate.result, RunResult::Failed);
    c.hook(2);
}

#[test]
fn check_that_edits_a_tracked_file_is_no_pass() {
    let write = |after: &str| {
        check_with(
            "format",
            "--write-file, README.md, --from, feature.txt",
            after,
        )
    };
    // The second one also tells git to look away.
    let hide = "  hide: { run: [git, update-index, --skip-worktree, README.md] }\n";
    for checks in [
        write(""),
        format!("{hide}{}", write(", depends_on: [hide]")),
    ] {
        let (org, c) = Org::with(&enforced(&checks));
        c.push();
        let said = c.verify(1, &[]);
        assert!(said.contains("README.md"), "{said}");
        assert_eq!(org.only().predicate.result, RunResult::Failed);
        assert_eq!(
            std::fs::read_to_string(c.path().join("README.md")).unwrap(),
            "hello\n"
        );
        // Nor is it when the check does that every time.
        c.verify(1, &[]);
        assert_eq!(org.last().predicate.result, RunResult::Failed);
        // It is not left behind for the next run.
        org.release(2, &enforced(&check("test", 0)));
        c.approved();
        c.verify(0, &[]);
        assert_eq!(org.last().predicate.result, RunResult::Passed);
    }
}

#[test]
fn check_for_another_os_is_left_to_hosted_ci() {
    let elsewhere = check_with(
        "elsewhere",
        "--exit, \"0\"",
        &format!(", os: [{}]", other_os()),
    );
    let remote = check_with("heavy", "--exit, \"0\"", ", where: remote");
    let checks = format!("{}{elsewhere}{remote}", check("test", 0));
    let (org, c) = Org::with(&enforced(&checks));
    c.push();
    for said in [c.verify(0, &[]), c.hook(0)] {
        for word in ["elsewhere", "heavy", "not run here", "hosted CI"] {
            assert!(said.contains(word), "{word}: {said}");
        }
    }
    let s = &org.submitted()[0];
    assert_eq!(s.predicate.result, RunResult::Passed);
    assert_eq!(
        statuses(s),
        [
            ("test", Outcome::Passed),
            ("elsewhere", Outcome::Skipped),
            ("heavy", Outcome::Skipped)
        ]
    );
}

/// Each of these would exit 0 if it were started like any other check.
#[test]
fn eval_host_and_condition_checks_are_never_signed_as_passed() {
    use Outcome::{Failed, Skipped};
    let kinds = [
        // It is started, and an eval without results proves nothing.
        (
            "answers",
            ", required: false, kind: eval, eval: { tool: cases, output: out.json, budget: { tokens: 5000 } }",
            (1, true, Failed, RunResult::Failed),
        ),
        // This server knows no build hosts.
        (
            "heavy",
            ", where: host",
            (1, false, Failed, RunResult::Failed),
        ),
        (
            "picky",
            ", host: { labels: [gpu] }",
            (0, false, Skipped, RunResult::Failed),
        ),
        // The server asks the condition again.
        (
            "docs",
            ", when: \"branch == 'x'\"",
            (0, false, Skipped, RunResult::Passed),
        ),
    ];
    for (name, extra, (code, started, outcome, result)) in kinds {
        let org = Org::new();
        org.release(1, &enforced(&check("test", 0)));
        let marker = tempfile::tempdir().unwrap();
        let marker = marker.path().join("started");
        let args = format!("--touch-file, {}", quoted(&marker));
        let checks = check_with(name, &args, extra);
        let c = Clone::new(&format!("{}checks:\n{checks}", org.block()));
        c.approved();
        c.push();

        let said = c.verify(code, &[]);
        assert_eq!(marker.exists(), started, "{name}: {said}");
        assert_eq!(said.contains("can't verify"), name == "picky", "{said}");
        let s = org.only();
        assert_eq!(s.predicate.result, result, "{name}: {said}");
        assert_eq!(statuses(&s), [("test", Outcome::Passed), (name, outcome)]);
    }
}

/// With nothing else to run there is nothing to sign.
#[test]
fn only_checks_that_cannot_be_verified_sign_nothing() {
    let org = Org::new();
    org.release(1, "stage: enforce\n");
    let heavy = check_with("heavy", "--exit, \"0\"", ", host: { labels: [gpu] }");
    let c = Clone::new(&format!("{}checks:\n{heavy}", org.block()));
    c.approved();
    c.push();
    let said = c.verify(1, &[]);
    assert!(said.contains("can't verify"), "{said}");
    assert!(said.contains("heavy"), "{said}");
    assert!(org.submitted().is_empty());
}

#[test]
fn missing_tool_signs_failed() {
    let (org, c) = Org::with(&enforced("  test: { run: [no-such-tool-here] }\n"));
    c.push();
    c.verify(1, &[]);
    let s = org.only();
    assert_eq!(s.predicate.result, RunResult::Failed);
    assert_eq!(statuses(&s), [("test", Outcome::Failed)]);
}

#[test]
fn nothing_ran_signs_nothing() {
    let elsewhere = check_with("test", "--exit, \"0\"", &format!(", os: [{}]", other_os()));
    let (org, c) = Org::with(&enforced(&elsewhere));
    c.push();
    for said in [c.verify(0, &[]), c.hook(0)] {
        assert!(said.contains("not verified"), "{said}");
        assert!(said.contains("hosted CI will run"), "{said}");
    }
    assert!(org.submitted().is_empty());
    assert!(c.outbox().is_empty());
}

// ---- the worktree ---------------------------------------------------------------------------

/// A policy whose `setup` creates `marker`, a file outside the repo.
fn with_setup(marker: &Path) -> String {
    let touch = run(&format!("--touch-file, {}", quoted(marker)));
    format!("setup: [{touch}]\n{}", enforced(&check("test", 0)))
}

/// Whether `marker` was made since the last look.
fn taken(marker: &Path) -> bool {
    std::fs::remove_file(marker).is_ok()
}

#[test]
fn setup_runs_in_new_worktree() {
    let out = tempfile::tempdir().unwrap();
    let marker = out.path().join("setup-ran");
    // Stands in for `npm ci`.
    let policy = format!(
        "setup: [{}, [git, init, -q, node_modules]]\n{}",
        run(&format!("--touch-file, {}", quoted(&marker))),
        enforced(&needs("test", "node_modules/.git/HEAD"))
    );
    let (_org, c) = Org::with(&policy);
    c.verify(0, &["--no-submit"]);
    assert!(taken(&marker));
    assert!(!c.path().join("node_modules").exists());
    // What it installed is still there, so it isn't needed again; `--fresh` starts over.
    c.verify(0, &["--no-submit"]);
    assert!(!taken(&marker));
    c.verify(0, &["--no-submit", "--fresh"]);
    assert!(taken(&marker));
}

/// Only package folders stay between runs, so a `setup` that makes other files is always needed.
#[test]
fn setup_that_makes_other_files_runs_every_time() {
    let out = tempfile::tempdir().unwrap();
    let marker = out.path().join("setup-ran");
    let policy = format!(
        "setup: [{}, {}]\n{}",
        run(&format!("--touch-file, {}", quoted(&marker))),
        run("--touch-file, installed.ignored"),
        enforced(&needs("test", "installed.ignored"))
    );
    let (_org, c) = Org::with(&policy);
    for _ in 0..2 {
        c.verify(0, &["--no-submit"]);
        assert!(taken(&marker));
    }
    assert_eq!(c.worktrees().len(), 1);
}

#[test]
fn setup_runs_again_for_other_files_only() {
    let out = tempfile::tempdir().unwrap();
    let marker = out.path().join("setup-ran");
    let (_org, c) = Org::with(&with_setup(&marker));
    c.verify(0, &["--no-submit"]);
    assert!(taken(&marker));
    // Another commit with the same files.
    git(c.path(), &["commit", "-q", "--allow-empty", "-m", "again"]);
    c.verify(0, &["--no-submit"]);
    assert!(!taken(&marker));
    c.write("feature.txt", "two\n");
    c.commit();
    c.verify(0, &["--no-submit"]);
    assert!(taken(&marker));
    assert_eq!(c.worktrees().len(), 1);
}

#[test]
fn setup_inputs_name_the_files_that_setup_depends_on() {
    let out = tempfile::tempdir().unwrap();
    let marker = out.path().join("setup-ran");
    let (_org, c) = Org::with(&format!(
        "setup_inputs: ['deps/**']\n{}",
        with_setup(&marker)
    ));
    let change = |file: &str, text: &str| {
        c.write(file, text);
        c.commit();
        c.verify(0, &["--no-submit"]);
        taken(&marker)
    };
    // While the glob matches nothing, it is taken for a mistake.
    assert!(change("feature.txt", "one more\n"));
    assert!(change("feature.txt", "two\n"));
    std::fs::create_dir(c.path().join("deps")).unwrap();
    assert!(change("deps/list", "a\n"));
    assert!(!change("feature.txt", "three\n"));
    assert!(change("deps/list", "b\n"));
    assert_eq!(c.worktrees().len(), 1);
}

#[test]
fn lockfile_change_runs_setup_again() {
    let out = tempfile::tempdir().unwrap();
    let marker = out.path().join("setup-ran");
    let (_org, c) = Org::with(&with_setup(&marker));
    std::fs::create_dir(c.path().join("web")).unwrap();
    for n in 1..=3 {
        c.write("web/package-lock.json", &format!("{{\"n\": {n}}}\n"));
        c.commit();
        c.verify(0, &["--no-submit"]);
        assert!(taken(&marker), "lockfile {n}");
    }
    assert_eq!(c.worktrees().len(), 2, "the two newest are kept");
    let known = git(c.path(), &["worktree", "list"]);
    assert_eq!(known.lines().count(), 3, "{known}");
}

#[test]
fn setup_failure_is_a_failed_run() {
    let out = tempfile::tempdir().unwrap();
    let gate = out.path().join("registry-is-up");
    let policy = format!(
        "setup: [{}]\n{}",
        run(&format!(
            "--wait-for-file, {}, --wait-cap-ms, \"100\"",
            quoted(&gate)
        )),
        enforced(&check("test", 0))
    );
    let (org, c) = Org::with(&policy);
    c.push();
    let said = c.verify(1, &[]);
    assert!(said.contains("--wait-for-file"), "{said}");
    assert!(said.contains("setup"), "{said}");
    assert!(c.worktrees().is_empty());
    let s = org.only();
    assert_eq!(s.predicate.result, RunResult::Failed);
    // Only checks the policy knows.
    assert_eq!(statuses(&s), [("test", Outcome::Skipped)]);
    c.hook(2);

    std::fs::write(&gate, "").unwrap();
    c.verify(0, &[]);
    assert_eq!(org.last().predicate.result, RunResult::Passed);
}

#[test]
fn untracked_leftovers_are_removed() {
    let makes = format!(
        "{}{}",
        check_with("a", "--touch-file, left.txt", ""),
        check_with("b", "--touch-file, left.ignored", "")
    ) + "  c: { run: [git, init, -q, web/node_modules] }\n";
    let (org, c) = Org::with(&enforced(&makes));
    std::fs::create_dir(c.path().join("web")).unwrap();
    c.write("web/package.json", "{}\n");
    c.commit();
    c.verify(0, &["--no-submit"]);
    let dir = c.worktrees().remove(0);
    assert!(dir.join("left.txt").exists());

    org.release(
        2,
        &enforced(&format!(
            "{}{}{}",
            needs("gone", "left.txt"),
            needs("ignored", "left.ignored"),
            needs("package", "web/node_modules/.git/HEAD")
        )),
    );
    c.approved();
    c.push();
    c.verify(1, &[]);
    assert_eq!(c.worktrees(), [dir]);
    assert_eq!(
        statuses(&org.only()),
        [
            ("gone", Outcome::Failed),
            ("ignored", Outcome::Failed),
            // No `setup` made it, so a check did.
            ("package", Outcome::Failed)
        ]
    );
}

/// `setup` runs `install.js`, and the check needs what that puts into `node_modules`.
fn repo_that_installs(first_line: &str) -> (Org, Clone) {
    let (org, c) = Org::with(&format!(
        "{first_line}setup: [[node, install.js]]\n{}",
        enforced("  test: { run: [node, node_modules/dep.js] }\n")
    ));
    c.write(
        "install.js",
        "require('fs').mkdirSync('node_modules', { recursive: true });\nrequire('./scripts/post.js');\n",
    );
    std::fs::create_dir(c.path().join("scripts")).unwrap();
    c.write("scripts/post.js", INSTALLS);
    c.commit();
    c.push();
    (org, c)
}

const INSTALLS: &str = "require('fs').writeFileSync('node_modules/dep.js', '');\n";

/// Also when `setup_inputs` doesn't name the script that `setup` runs in the end.
#[test]
fn a_signed_run_uses_no_packages_of_another_commit() {
    for inputs in ["", "setup_inputs: [install.js]\n"] {
        let (org, c) = repo_that_installs(inputs);
        c.verify(0, &[]);
        assert_eq!(org.last().predicate.result, RunResult::Passed);
        c.write("scripts/post.js", "// installs nothing\n");
        c.commit();
        c.push();
        c.verify(1, &[]);
        assert_eq!(org.last().predicate.result, RunResult::Failed, "{inputs}");
    }
}

/// Without a signature `setup_inputs` still saves the time.
#[test]
fn a_signed_run_uses_no_packages_of_an_unsigned_one() {
    let (org, c) = repo_that_installs("setup_inputs: [install.js]\n");
    c.verify(0, &["--no-submit"]);
    c.write("scripts/post.js", "// installs nothing\n");
    c.commit();
    c.push();
    c.verify(0, &["--no-submit"]);
    c.verify(1, &[]);
    assert_eq!(org.last().predicate.result, RunResult::Failed);
}

#[test]
fn a_signed_run_uses_no_packages_that_a_check_changed() {
    let out = tempfile::tempdir().unwrap();
    let marker = out.path().join("setup-ran");
    let edit = out.path().join("edit");
    let setup = format!("require('fs').writeFileSync({}, '');\n", quoted(&marker));
    let (org, c) = repo_that_installs("");
    c.write("scripts/post.js", &format!("{INSTALLS}{setup}"));
    // Stands in for a test that edits a package when `edit` is there.
    let test = format!(
        "const fs = require('fs');\nif (fs.existsSync({})) fs.writeFileSync('node_modules/dep.js', '// edited');\n",
        quoted(&edit)
    );
    c.write(
        "scripts/post.js",
        &format!(
            "require('fs').writeFileSync('node_modules/dep.js', {});\n{setup}",
            serde_json::to_string(&test).unwrap()
        ),
    );
    c.commit();
    c.push();
    c.verify(0, &[]);
    assert!(taken(&marker));
    // Nothing changed them, so the same commit needs no second `setup`.
    c.verify(0, &[]);
    assert!(!taken(&marker));
    std::fs::write(&edit, "").unwrap();
    c.verify(0, &[]);
    assert!(!taken(&marker));
    std::fs::remove_file(&edit).unwrap();
    c.verify(0, &[]);
    assert!(taken(&marker), "the edited package was used again");
    assert_eq!(org.last().predicate.result, RunResult::Passed);
    assert_eq!(c.worktrees().len(), 1);
}

/// A git that was killed leaves its lock files.
#[test]
fn locks_of_a_killed_git_do_not_block() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    c.push();
    c.verify(0, &[]);
    let tree = c.worktrees().remove(0);
    let name = tree.file_name().unwrap();
    let own = c.path().join(".git/worktrees").join(name);
    assert!(own.is_dir());
    std::fs::write(own.join("index.lock"), "").unwrap();
    // Where earlier versions kept the index that they compare with.
    let trees = tree.parent().unwrap().parent().unwrap();
    let hash = hex::encode(Sha256::digest(tree.to_string_lossy().as_bytes()));
    std::fs::write(trees.join(format!("{}.index.lock", &hash[..16])), "").unwrap();
    c.verify(0, &[]);
    assert_eq!(org.last().predicate.result, RunResult::Passed);
}

#[test]
fn two_verifies_at_once_do_not_share() {
    let out = tempfile::tempdir().unwrap();
    let (running, gate) = (out.path().join("running"), out.path().join("gate"));
    let slow = check_with(
        "test",
        &format!(
            "--touch-file, {}, --wait-for-file, {}",
            quoted(&running),
            quoted(&gate)
        ),
        "",
    );
    let (_org, c) = Org::with(&enforced(&slow));
    let start = || {
        c.preci(&["verify", "--no-submit"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut first = start();
    wait_until("the first one runs its check", || running.exists());
    std::fs::remove_file(&running).unwrap();
    let mut second = start();
    let mut said = String::new();
    let mut stderr = BufReader::new(second.stderr.take().unwrap());
    stderr.read_line(&mut said).unwrap();
    assert!(said.contains("waiting"), "{said}");
    assert!(!running.exists(), "the second one is running as well");
    std::fs::write(&gate, "").unwrap();
    assert_eq!(first.wait().unwrap().code(), Some(0));
    assert_eq!(second.wait().unwrap().code(), Some(0));
    assert!(running.exists(), "the second one ran its check, too");
    assert_eq!(c.worktrees().len(), 1);
}

/// Jest finds no tests under a `.git` folder and, with `--passWithNoTests`, calls that a pass.
#[test]
fn tools_that_ignore_git_folders_still_run() {
    let jest = check_with("test", "--like-jest, --exit, \"1\"", "");
    let (org, c) = Org::with(&enforced(&jest));
    c.push();
    c.verify(1, &[]);
    assert_eq!(statuses(&org.only()), [("test", Outcome::Failed)]);
    let dir = c.worktrees().remove(0);
    assert!(!dir.starts_with(c.path()));
    let ignored = [".git", "node_modules", "target", "dist", "build", "vendor"];
    for name in dir.strip_prefix(std::env::temp_dir()).unwrap_or(&dir) {
        assert!(!ignored.iter().any(|i| name == *i), "{}", dir.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let trees = dir.parent().unwrap().parent().unwrap();
        let mode = std::fs::metadata(trees).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[test]
fn clean_removes_worktrees_here_and_of_repos_that_are_gone() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    let gone = Clone::new(&org.block());
    gone.approved();
    let other = Clone::new(&org.block());
    other.approved();
    for repo in [&c, &gone, &other] {
        repo.verify(0, &["--no-submit"]);
    }
    assert_eq!(c.worktrees().len(), 3, "of all repos of this test");
    drop(gone);
    let out = c.preci(&["clean"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(c.worktrees().len(), 1, "the repo that was not asked about");
    let known = git(c.path(), &["worktree", "list"]);
    assert_eq!(known.lines().count(), 1, "{known}");
    other.verify(0, &["--no-submit"]);
}

/// Package managers link folders to a store that all projects share.
#[test]
fn removing_a_worktree_keeps_what_its_links_point_to() {
    let (_org, c) = Org::with(&enforced(&check("test", 0)));
    let store = tempfile::tempdir().unwrap();
    std::fs::write(store.path().join("keep.txt"), "x").unwrap();
    c.verify(0, &["--no-submit"]);
    let link = c.worktrees()[0].join("linked");
    #[cfg(unix)]
    std::os::unix::fs::symlink(store.path(), &link).unwrap();
    #[cfg(windows)]
    {
        let out = sandboxed("cmd")
            .args(["/C", "mklink", "/J"])
            // It takes `/` for the start of an option.
            .args([&link, store.path()].map(|p| p.components().collect::<PathBuf>()))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
    }
    let out = c.preci(&["clean"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert!(c.worktrees().is_empty());
    assert!(store.path().join("keep.txt").is_file());
}

// ---- without a server -----------------------------------------------------------------------

#[test]
fn server_down_push_goes_ahead_unverified() {
    let (mut org, c) = Org::with(&enforced(&check("test", 0)));
    org.fake.stop();
    for said in [c.hook(0), c.verify(0, &[])] {
        assert!(said.contains("not verified"), "{said}");
        assert!(said.contains("hosted CI will run"), "{said}");
    }
    assert!(c.outbox().is_empty());
    assert!(!c.worktrees().is_empty(), "the clean copy was used");
}

#[test]
fn server_down_failing_check_still_blocks() {
    let (mut org, c) = Org::with(&enforced(&needs("test", "fix.txt")));
    c.write("fix.txt", "never committed\n");
    org.fake.stop();
    let said = c.hook(2);
    assert!(said.contains("test"), "{said}");
    assert!(c.outbox().is_empty());
}

// ---- sending --------------------------------------------------------------------------------

#[test]
fn amended_after_run_is_not_submitted() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    c.hook(0);
    assert_eq!(c.outbox().len(), 1);
    git(c.path(), &["commit", "-q", "--amend", "-m", "other words"]);
    c.push();
    wait_until("the result is dropped", || c.outbox().is_empty());
    assert!(org.submitted().is_empty());
}

#[test]
fn push_rejected_is_not_submitted() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    // The result is dropped a few seconds after it was saved. On a busy computer that can be before
    // the hook has ended, so look for it all the time.
    std::thread::scope(|s| {
        let saved = s.spawn(|| wait_until("the result is saved", || c.outbox().len() == 1));
        c.hook_with(0, |cmd| {
            cmd.env("PRECI_TEST_POLL_FOR_MS", GIVE_UP_MS);
        });
        saved.join().unwrap();
    });
    // The remote never gets the commit.
    wait_until("the result is dropped", || c.outbox().is_empty());
    assert!(org.submitted().is_empty());
}

#[test]
fn a_push_to_another_remote_does_not_count() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    let sha = c.head();
    git(c.path(), &["update-ref", "refs/remotes/fork/feature", &sha]);
    let said = c.verify(0, &["--remote", "origin"]);
    assert!(said.contains("is not pushed yet"), "{said}");
    assert!(org.submitted().is_empty());
    let said = c.verify(0, &["--remote", "fork"]);
    assert!(said.contains("accepted the result"), "{said}");
    assert_eq!(org.submitted().len(), 1);
}

#[test]
fn a_result_is_kept_when_git_cannot_tell_whether_it_is_needed() {
    let (_org, c) = Org::with(&enforced(&check("test", 0)));
    c.verify(0, &[]);
    let sha = c.head();
    let saved = c.state().join(format!("outbox/{sha}.json"));
    assert!(saved.is_file());
    let mut send = c.preci(&["verify", "--submit", &sha, "--wait-remote"]);
    let mut send = send.env("PRECI_TEST_POLL_FOR_MS", "60000").spawn().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    // Someone saves a half-done edit of the config while the sender waits, and every git command fails.
    let config = c.path().join(".git/config");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text + "[half\n").unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let waiting = send.try_wait().unwrap().is_none();
    let _ = send.kill();
    let _ = send.wait();
    assert!(waiting, "it gave up");
    assert!(saved.is_file());
}

#[test]
fn submit_retries_then_says_how_to_retry() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    c.push();
    let path = "/api/v1/attestations";
    org.fake
        .with(|d| d.refuse = Some((path.into(), 503, "down".into())));
    c.hook_with(0, |cmd| {
        cmd.env("PRECI_TEST_POLL_FOR_MS", GIVE_UP_MS);
    });
    let sha = c.head();
    wait_until("it gives up", || {
        let entry = std::fs::read_to_string(c.state().join(format!("outbox/{sha}.json")));
        entry.is_ok_and(|text| {
            serde_json::from_str::<Value>(&text).is_ok_and(|e| e["problem"].is_string())
        })
    });
    let tries = org.fake.requests();
    let tries = tries.iter().filter(|r| r.ends_with(path)).count();
    assert!(tries > 1, "{tries}");
    let status = c.status();
    assert!(status.contains(&sha[..7]), "{status}");
    assert!(status.contains("not sent"), "{status}");
    assert!(status.trim_end().ends_with("`preci verify`"), "{status}");

    org.fake.with(|d| d.refuse = None);
    c.verify(0, &[]);
    assert_eq!(org.only().commit, sha);
    assert!(c.outbox().is_empty());
    assert!(!c.status().contains("not sent"));
}

#[test]
fn refused_result_says_why() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    c.push();
    let why = "The policy changed. Run `preci verify`.";
    org.fake.with(|d| d.not_accepted = Some(why.into()));
    let said = c.verify(0, &[]);
    assert!(said.contains("not accepted"), "{said}");
    assert!(said.contains(why), "{said}");
    assert!(c.status().contains("The policy changed"), "{}", c.status());
    // Its nonce is used up, so it is not sent again.
    assert_eq!(org.submitted().len(), 1);
}

/// Run `cmd`, and require that both its pipes close soon after it has exited.
fn run_and_close_pipes(mut cmd: Command, stdin: &str) {
    let mut child = cmd.spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let (tx, rx) = mpsc::channel();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let also = tx.clone();
    std::thread::spawn(move || tx.send(stdout.read_to_end(&mut Vec::new()).is_ok()));
    std::thread::spawn(move || also.send(stderr.read_to_end(&mut Vec::new()).is_ok()));
    assert_eq!(child.wait().unwrap().code(), Some(0));
    for _ in 0..2 {
        // Well below the 2 minutes for which the sender waits.
        rx.recv_timeout(Duration::from_secs(30))
            .expect("the background sender holds a pipe of the hook open");
    }
}

#[test]
fn hook_returns_before_submission_ends() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    let (cmd, payload) = c.hook_command();
    run_and_close_pipes(cmd, &payload);
    assert_eq!(c.outbox().len(), 1);
    assert!(org.submitted().is_empty(), "nothing was pushed yet");
    c.push();
    wait_until("the result is sent", || c.outbox().is_empty());
    let s = org.only();
    assert_eq!(
        (s.commit, s.predicate.result),
        (c.head(), RunResult::Passed)
    );
}

/// Install the real pre-push hook.
fn install_hook(c: &Clone) {
    let hook = c.path().join(".git/hooks/pre-push");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    write_program(&hook, preci_agents::githook::script(&preci_exe()));
}

/// git sets `GIT_DIR` for the hooks of a linked worktree.
#[test]
fn git_push_from_a_linked_worktree_is_verified() {
    let (org, c) = Org::with(&enforced(&needs("test", "fix.txt")));
    install_hook(&c);
    let linked = tempfile::tempdir().unwrap();
    let linked = linked.path().join("linked");
    let dir = linked.to_str().unwrap();
    git(c.path(), &["worktree", "add", "-q", "-b", "side", dir]);
    let push = || {
        let mut cmd = sandboxed("git");
        for name in AGENT_ENV {
            cmd.env_remove(name);
        }
        cmd.arg("-C").arg(&linked).args(["push", "origin", "side"]);
        cmd.env("PRECI_TEST_POLL_MS", "50").output().unwrap()
    };
    std::fs::write(linked.join("fix.txt"), "x\n").unwrap();
    let out = push();
    assert!(!out.status.success(), "not committed: {}", text(&out));

    git(&linked, &["add", "-A"]);
    git(&linked, &["commit", "-q", "-m", "fix"]);
    let sha = git(&linked, &["rev-parse", "HEAD"]);
    let out = push();
    assert!(out.status.success(), "{}", text(&out));
    wait_until("the result is sent", || {
        org.submitted().iter().any(|s| s.commit == sha)
    });
    // The commit of the first push has a failed result of its own, which a second background
    // process sends. It can arrive last.
    let sent = org.submitted();
    let results: Vec<_> = sent
        .iter()
        .map(|s| (&s.commit, s.predicate.result))
        .collect();
    assert!(
        results
            .iter()
            .all(|(commit, result)| **commit != sha || *result == RunResult::Passed),
        "{sha}: {results:?}"
    );
    assert_eq!(git(&linked, &["rev-parse", "HEAD"]), sha);
    assert_eq!(git(&linked, &["status", "--porcelain"]), "");
}

/// As with `git --git-dir=... --work-tree=... push`: there is no `.git` in the folder.
#[test]
fn a_repo_named_by_git_dir_is_verified() {
    let (org, c) = Org::with(&enforced(&needs("test", "fix.txt")));
    let away = tempfile::tempdir().unwrap();
    let git_dir = away.path().join("store");
    std::fs::rename(c.path().join(".git"), &git_dir).unwrap();
    let named = |cmd: &mut Command| {
        cmd.env("GIT_DIR", &git_dir)
            .env("GIT_WORK_TREE", c.path())
            .env("PRECI_TEST_POLL_MS", "50");
    };
    let in_repo = |args: &[&str]| {
        let mut cmd = sandboxed("git");
        named(&mut cmd);
        cmd.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
        let out = cmd.current_dir(c.path()).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    // Approvals are for a repo in one place.
    let mut approve = c.preci(&["approve", "policy"]);
    named(&mut approve);
    approve.env("PRECI_TEST_APPROVE_CODE", "amber-fern");
    let out = approve.output().unwrap();
    assert!(out.status.success(), "{}", text(&out));

    std::fs::create_dir_all(c.path().join("tests")).unwrap();
    c.write(
        "tests/a.test.js",
        "it('adds', () => { expect(1).toBe(1); });\n",
    );
    in_repo(&["add", "-A"]);
    in_repo(&["commit", "-q", "-m", "a test"]);
    in_repo(&["push", "-q", "origin", "HEAD:refs/heads/main"]);

    c.write("fix.txt", "x\n");
    in_repo(&["add", "-A"]);
    let said = c.hook_with(2, named);
    assert!(said.contains("1 of 1 check failed"), "{said}");

    in_repo(&["commit", "-q", "-m", "fix"]);
    let sha = in_repo(&["rev-parse", "HEAD"]);
    // The clean copy has an index of its own: what is staged here is not in the commit.
    c.write("feature.txt", "staged\n");
    in_repo(&["add", "-A"]);
    in_repo(&["rm", "-q", "--cached", "tests/a.test.js"]);
    let staged = in_repo(&["status", "--porcelain"]);
    c.hook_with(0, named);
    in_repo(&["push", "-q", "origin", "HEAD:refs/heads/side"]);
    wait_until("the result is sent", || {
        org.submitted().iter().any(|s| s.commit == sha)
    });
    let last = org.last();
    assert_eq!(last.predicate.result, RunResult::Passed);
    assert!(
        last.predicate.guard.is_empty(),
        "{:?}",
        last.predicate.guard
    );
    assert_eq!(in_repo(&["status", "--porcelain"]), staged);
}

#[test]
fn async_mode_verifies_in_the_background() {
    let policy = format!(
        "stage: enforce\nmode: async\nchecks:\n{}",
        needs("test", "fix.txt")
    );
    let (org, c) = Org::with(&policy);
    c.push();
    c.write("fix.txt", "never committed\n");
    c.hook(0);
    let out = c.preci(&["wait"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    wait_until("the result is sent", || !org.submitted().is_empty());
    assert_eq!(org.only().predicate.result, RunResult::Failed);
}

// ---- edits, approval, and repos without an org ----------------------------------------------

#[test]
fn approved_flag_ignores_local_edit() {
    let (org, c) = Org::with(&enforced(&check("test", 1)));
    c.write(
        ".preci.yml",
        &format!("{}checks:\n{}", org.block(), check("test", 0)),
    );
    c.commit();
    c.push();

    let said = c.verify(0, &[]);
    assert!(said.contains("--approved"), "{said}");
    let edited = org.last().predicate;
    assert_eq!(edited.compliance, Compliance::Modified);

    c.verify(1, &["--approved"]);
    let approved = org.last().predicate;
    assert_eq!(approved.compliance, Compliance::Compliant);
    assert_eq!(approved.result, RunResult::Failed);
    assert_ne!(approved.config_hash, edited.config_hash);

    // The hook runs the approved version: a push can't choose its own checks.
    c.hook(2);
    wait_until("the hook's result is sent", || org.submitted().len() == 3);
    let pushed = org.last().predicate;
    assert_eq!(pushed.compliance, Compliance::Compliant);
    assert_eq!(pushed.result, RunResult::Failed);
}

/// Someone else's commit on the remote's default branch `branch`. This clone hears nothing of it.
fn merged_elsewhere(c: &Clone, branch: &str, preci_yml: &str) {
    let other = tempfile::tempdir().unwrap();
    let from = c.remote.path().to_string_lossy().into_owned();
    git(other.path(), &["clone", "-q", &from, "."]);
    git(other.path(), &["checkout", "-q", "-B", branch]);
    std::fs::write(other.path().join(".preci.yml"), preci_yml).unwrap();
    git(other.path(), &["commit", "-q", "-am", "y"]);
    git(other.path(), &["push", "-q", "origin", branch]);
}

const UPDATE: &str = "`git fetch origin HEAD && git merge FETCH_HEAD`";

#[test]
fn a_config_changed_on_the_remote_asks_to_update_the_branch() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    let refs = || git(c.path(), &["for-each-ref"]);
    let before = refs();
    merged_elsewhere(
        &c,
        "main",
        &format!("{}checks:\n{}", org.block(), check("lint", 0)),
    );
    let said = c.verify(0, &[]);
    assert!(said.contains(UPDATE), "{said}");
    assert!(!said.contains("hosted CI will run"), "{said}");
    assert!(org.submitted().is_empty());
    assert_eq!(refs(), before, "no branch of the user moves");

    // The command helps.
    git(c.path(), &["fetch", "-q", "origin", "HEAD"]);
    git(c.path(), &["merge", "-q", "FETCH_HEAD", "-m", "update"]);
    c.approved();
    c.push();
    c.verify(0, &[]);
    let sent = org.only();
    assert_eq!(sent.predicate.compliance, Compliance::Compliant);
    let mut names: Vec<&str> = statuses(&sent).iter().map(|(name, _)| *name).collect();
    names.sort_unstable();
    assert_eq!(names, ["lint", "test"]);
}

#[test]
fn a_default_branch_with_a_new_name_is_followed() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    merged_elsewhere(
        &c,
        "trunk",
        &format!("{}checks:\n{}", org.block(), check("lint", 0)),
    );
    git(
        c.remote.path(),
        &["symbolic-ref", "HEAD", "refs/heads/trunk"],
    );
    let said = c.verify(0, &[]);
    assert!(said.contains(UPDATE), "{said}");
    assert!(org.submitted().is_empty());
}

/// Git refuses to merge there, so it can't be told to.
#[test]
fn a_shallow_clone_is_not_told_to_merge() {
    let (org, c) = repo_with(&format!("checks:\n{}", check("unit", 0)));
    c.write(
        ".preci.yml",
        &format!("{}checks:\n{}", org.block(), check("lint", 0)),
    );
    c.commit();
    c.approved();
    std::fs::write(c.path().join(".git/shallow"), c.head() + "\n").unwrap();
    let said = c.verify(0, &["--approved"]);
    assert!(said.contains("`git fetch --unshallow`"), "{said}");
    assert!(!said.contains("Update this branch"), "{said}");
    assert!(!said.contains("git merge"), "{said}");
    assert!(org.submitted().is_empty());
}

#[test]
fn a_branch_without_a_common_commit_gets_a_merge_that_works() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    git(c.path(), &["checkout", "-q", "--orphan", "alone"]);
    c.commit();
    let said = c.verify(0, &[]);
    let merge = "`git fetch origin HEAD && git merge --allow-unrelated-histories FETCH_HEAD`";
    assert!(said.contains("no commit in common"), "{said}");
    assert!(said.contains(merge), "{said}");
    assert!(!said.contains("hosted CI will run"), "{said}");
    assert!(org.submitted().is_empty());

    git(c.path(), &["fetch", "-q", "origin", "HEAD"]);
    let merge = ["merge", "-q", "--allow-unrelated-histories", "FETCH_HEAD"];
    git(c.path(), &[&merge[..], &["-m", "update"]].concat());
    git(c.path(), &["push", "-q", "origin", "alone"]);
    c.verify(0, &[]);
    assert_eq!(org.only().predicate.compliance, Compliance::Compliant);
}

/// The default branch was set back, and only the remote knows.
#[test]
fn a_default_branch_that_was_set_back_is_followed() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    let p = c.path();
    let good = git(p, &["rev-parse", "main"]);
    git(p, &["checkout", "-q", "main"]);
    c.write(
        ".preci.yml",
        &format!("{}checks:\n{}", org.block(), check("lint", 0)),
    );
    c.commit();
    git(p, &["push", "-q", "origin", "main"]);
    git(p, &["checkout", "-q", "feature"]);
    git(c.remote.path(), &["update-ref", "refs/heads/main", &good]);
    c.push();
    let said = c.verify(0, &[]);
    assert!(!said.contains("Update this branch"), "{said}");
    let sent = org.only().predicate;
    assert_eq!(sent.compliance, Compliance::Compliant);
    assert_eq!(sent.base_commit, good);
}

#[test]
fn the_remote_is_asked_once_for_its_default_branch() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    c.push();
    // Each git writes a file of its own to a folder.
    let logs = tempfile::tempdir().unwrap();
    let out = c
        .preci(&["verify"])
        .env("GIT_TRACE2_EVENT", logs.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    org.only();
    let log: String = std::fs::read_dir(logs.path())
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    let asked = |l: &&str| l.contains(r#""event":"start""#) && l.contains("--symref");
    assert_eq!(log.lines().filter(asked).count(), 1);
}

#[test]
fn a_comment_or_key_on_the_remote_needs_no_update() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    merged_elsewhere(&c, "main", &format!("# keys\n{}", org.block()));
    c.push();
    c.verify(0, &[]);
    assert_eq!(org.only().predicate.compliance, Compliance::Compliant);
}

#[test]
fn unapproved_commands_run_nothing() {
    let org = Org::new();
    let out = tempfile::tempdir().unwrap();
    let marker = out.path().join("setup-ran");
    org.release(1, &with_setup(&marker));
    let c = Clone::new(&org.block());
    for args in [&[][..], &["--approved"], &["--fresh"]] {
        let said = c.verify(2, args);
        assert!(said.trim_end().ends_with("preci approve policy"), "{said}");
    }
    c.hook(2);
    assert!(!marker.exists());
    assert!(c.worktrees().is_empty());
    assert!(!c.state().join("runs").exists());
    assert!(org.submitted().is_empty());
}

#[test]
fn signoff_is_off_in_an_org_repo() {
    let (org, c) = Org::with(&enforced(&check("test", 0)));
    let out = c.preci(&["add", "signoff"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let head = c.head();
    c.hook(0);
    assert_eq!(c.head(), head, "the signed commit must stay as it is");
    let status = c.status();
    assert!(status.contains("signoff: off"), "{status}");
    c.push();
    wait_until("the result is sent", || !org.submitted().is_empty());
    assert_eq!(org.only().commit, head);
}

#[test]
fn repo_without_org_keeps_phase1_hook() {
    let c = Clone::new(&format!(
        "mode: block\nchecks:\n{}",
        needs("test", "fix.txt")
    ));
    c.hook(2);
    c.write("fix.txt", "not committed\n");
    c.hook(0);
    assert!(c.worktrees().is_empty());
    assert!(c.outbox().is_empty());
    assert!(!c.status().contains("signoff: off"));

    // Asked for by hand, the clean run works, and says that it counts for nobody else.
    let said = c.verify(1, &[]);
    assert!(said.contains("test"), "{said}");
    c.commit();
    let said = c.verify(0, &[]);
    assert!(said.contains("not verified"), "{said}");
}

// ---- the real server ------------------------------------------------------------------------

/// `preci-server`, built where the other tests and checks keep it, not in the folder that this run's
/// own programs are in: on Windows a running program can't be replaced.
fn server_exe() -> PathBuf {
    preci_testkit::built_server()
}

struct Server {
    child: std::process::Child,
    url: String,
    setup_token: String,
    data: TempDir,
}

impl Server {
    /// As an admin on the server's machine gets one.
    fn enroll_token(&self) -> String {
        let out = sandboxed(server_exe())
            .args(["--data"])
            .arg(self.data.path())
            .args(["admin", "hosts", "token"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        let said = String::from_utf8(out.stdout).unwrap();
        said.lines().next().expect("a token").to_string()
    }

    fn start() -> Server {
        let data = tempfile::tempdir().unwrap();
        let mut child = sandboxed(server_exe())
            .args(["--listen", "127.0.0.1:0", "--data"])
            .arg(data.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        stdout.read_line(&mut line).unwrap();
        let address = line.split_whitespace().nth(1).expect("the setup address");
        let (url, setup_token) = address.split_once("/setup?token=").unwrap();
        Server {
            child,
            url: url.to_string(),
            setup_token: setup_token.to_string(),
            data,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One request, without following redirects. Returns the status, the `Location` or body, and the
/// cookies as a `Cookie` header.
fn call(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<String>,
) -> (u16, String, String) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .build()
        .into();
    let mut request = ureq::http::Request::builder().method(method).uri(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = agent
        .run(request.body(body.unwrap_or_default()).unwrap())
        .unwrap();
    let cookies: Vec<String> = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|c| c.to_str().unwrap().split(';').next().unwrap().to_string())
        .collect();
    let answer = match response.headers().get("location") {
        Some(to) => to.to_str().unwrap().to_string(),
        None => response.body_mut().read_to_string().unwrap(),
    };
    (response.status().as_u16(), answer, cookies.join("; "))
}

#[test]
fn real_server_accepts_the_result() {
    let idp = preci_stubs::StubOidc::start();
    idp.sign_in_as("admin@example.test");
    let server = Server::start();
    let at = |path: &str| format!("{}{path}", server.url);
    let setup = format!("Bearer {}", server.setup_token);
    let signer = SecretKey::generate();
    for (path, body) in [
        (
            "/api/v1/setup/oidc",
            serde_json::json!({
                "issuer": idp.issuer(),
                "client_id": idp.client_id(),
                "client_secret": idp.client_secret(),
                "admin_email": "admin@example.test",
            }),
        ),
        (
            "/api/v1/bundle-keys",
            serde_json::json!({"public_key": signer.public().to_string()}),
        ),
    ] {
        let headers = [
            ("authorization", setup.as_str()),
            ("content-type", "application/json"),
        ];
        let (status, said, _) = call("POST", &at(path), &headers, Some(body.to_string()));
        assert_eq!(status, 204, "{path}: {said}");
    }

    // Sign in as a browser would.
    let (_, to_idp, before) = call("GET", &at("/auth/login"), &[], None);
    let (_, back, _) = call("GET", &to_idp, &[], None);
    let (status, said, session) = call("GET", &back, &[("cookie", &before)], None);
    assert!((200..400).contains(&status), "{status}: {said}");
    let headers = [
        ("cookie", session.as_str()),
        ("origin", server.url.as_str()),
        ("content-type", "application/x-www-form-urlencoded"),
    ];
    let token = server.enroll_token();

    let policy = format!(
        "name: acme\nallow: [[{}]]\n{}",
        tool(),
        enforced(&check("test", 0))
    );
    let envelope = bundle_for(&server.url, 1, &[("org.yml", &policy)], &signer);
    let envelope = serde_json::to_string(&envelope).unwrap();
    let json = [("content-type", "application/json")];
    let (status, said, _) = call("PUT", &at("/api/v1/bundles"), &json, Some(envelope));
    assert_eq!(status, 204, "{said}");

    let c = Clone::new(&format!(
        "org: {{ server: \"{}\", bundle_keys: [\"{}\"] }}\n",
        server.url,
        signer.public()
    ));
    log_in_as_a_person(&c, &server.url, &headers);

    // An enrollment token makes a build host, here one with its login in another folder.
    let host = tempfile::tempdir().unwrap();
    let out = c
        .preci(&["login", &server.url, "--enroll-token", &token])
        .env("PRECI_CONFIG_DIR", host.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let host = Client::for_server_in(&host.path().join("preci"), &server.url).unwrap();
    c.approved();
    c.push();
    let said = c.verify(0, &[]);
    let url = format!("https://github.com/acme/web/commit/{}", c.head());
    assert!(said.contains("accepted the result"), "{said}");
    assert!(said.contains(&url), "{said}");

    // Through the hook and the background sender as well.
    c.write("feature.txt", "two\n");
    c.commit();
    c.hook(0);
    let waiting = c.outbox();
    assert_eq!(waiting.len(), 1);
    // The server takes this result, but not from a build host.
    let saved: Value = serde_json::from_slice(&std::fs::read(&waiting[0]).unwrap()).unwrap();
    let envelope: Envelope = serde_json::from_value(saved["envelope"].clone()).unwrap();
    match host.submit(&envelope, "") {
        Err(ClientError::Refused(m)) => assert_eq!(m.error, "host_not_allowed"),
        other => panic!("{other:?}"),
    }
    c.push();
    wait_until("the result is sent", || c.outbox().is_empty());
    assert!(!c.status().contains("result of"), "{}", c.status());
}

/// `preci login --device-code`, with the code typed in the browser that `session` belongs to.
fn log_in_as_a_person(c: &Clone, server: &str, session: &[(&str, &str)]) {
    let mut login = c
        .preci(&["login", server, "--device-code"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(login.stdout.take().unwrap());
    let code = loop {
        let mut line = String::new();
        assert_ne!(said.read_line(&mut line).unwrap(), 0, "it showed no code");
        if let Some((_, code)) = line.split_once("type this code: ") {
            break code.trim().to_string();
        }
    };
    let form = format!("user_code={code}&decision=approve");
    let page = format!("{server}/login/device");
    let (status, answer, _) = call("POST", &page, session, Some(form));
    assert_eq!(status, 200, "{answer}");
    // Read on, or it could not write its last lines.
    let mut rest = String::new();
    said.read_to_string(&mut rest).unwrap();
    assert!(login.wait().unwrap().success(), "{rest}");
}

// ---- in a repo with checks of its own ---------------------------------------------------------

/// A clone whose own `.preci.yml` adds `rest`, under a policy with one passing check.
fn repo_with(rest: &str) -> (Org, Clone) {
    let org = Org::new();
    let yml = format!(
        "name: acme\nallow: [[{}], [git], [node], [python]]\n{}",
        tool(),
        enforced(&check("org", 0))
    );
    org.fake
        .publish(bundle(1, &[("org.yml", &yml)], &org.signer));
    let c = Clone::new(&format!("{}{rest}", org.block()));
    c.approved();
    (org, c)
}

/// A repo with the submodule `lib`, whose `lib.js` exits with 0. `check` is the repo's own check.
fn repo_with_submodule(check: &str) -> (TempDir, Org, Clone) {
    let lib = tempfile::tempdir().unwrap();
    let l = lib.path();
    git(l, &["init", "-q", "-b", "main"]);
    std::fs::write(l.join("lib.js"), "process.exit(0)\n").unwrap();
    git(l, &["add", "-A"]);
    git(l, &["commit", "-q", "-m", "good"]);
    let (org, c) = repo_with(&format!(
        "setup: [[git, -c, protocol.file.allow=always, submodule, update, --init]]\nchecks: {{ sub: {{ run: {check} }} }}\n"
    ));
    let url = l.to_string_lossy().replace('\\', "/");
    git(
        c.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &url,
            "lib",
        ],
    );
    c.commit();
    c.push();
    (lib, org, c)
}

#[test]
fn moved_submodule_is_checked_at_the_commits_version() {
    let (lib, org, c) = repo_with_submodule("[node, lib/lib.js]");
    let l = lib.path();
    c.verify(0, &[]);
    // The library breaks, and the repo moves to the broken version.
    std::fs::write(l.join("lib.js"), "process.exit(1)\n").unwrap();
    git(l, &["commit", "-q", "-am", "bad"]);
    git(&c.path().join("lib"), &["fetch", "-q"]);
    git(&c.path().join("lib"), &["checkout", "-q", "origin/main"]);
    c.commit();
    c.push();
    c.verify(1, &[]);
    assert_eq!(org.last().predicate.result, RunResult::Failed);
}

#[test]
fn what_is_left_in_a_submodule_does_not_reach_the_next_run() {
    let (_lib, _org, c) =
        repo_with_submodule("[node, -e, \"process.exit(+require('fs').existsSync('lib/left'))\"]");
    c.verify(0, &["--no-submit"]);
    let lib = c.worktrees()[0].join("lib");
    std::fs::write(lib.join("left"), "").unwrap();
    c.verify(0, &["--no-submit"]);
    assert!(!lib.join("left").exists());

    std::fs::write(lib.join("lib.js"), "edited\n").unwrap();
    c.verify(0, &["--no-submit"]);
    let now = std::fs::read_to_string(lib.join("lib.js")).unwrap();
    assert_eq!(now.trim_end(), "process.exit(0)");

    std::fs::remove_dir_all(&lib).unwrap();
    c.verify(0, &["--no-submit"]);
    assert!(lib.join("lib.js").exists());
}

#[test]
fn check_that_edits_a_submodule_is_no_pass() {
    let (_lib, org, c) =
        repo_with_submodule("[node, -e, \"require('fs').writeFileSync('lib/lib.js', '')\"]");
    let said = c.verify(1, &[]);
    assert!(said.contains("lib/lib.js"), "{said}");
    assert_eq!(org.last().predicate.result, RunResult::Failed);
}

#[test]
fn flaky_rerun_does_not_hide_tests_that_never_ran() {
    let flag = tempfile::tempdir().unwrap();
    let (org, c) = repo_with(
        "checks: { unit: { run: [python, -m, pytest, -x, -p, no:cacheprovider], kind: test } }\n",
    );
    c.write(
        "test_a.py",
        &format!(
            "import os\ndef test_flaky():\n    p = {}\n    first = not os.path.exists(p)\n    open(p, 'w').close()\n    assert not first\n",
            quoted(&flag.path().join("seen"))
        ),
    );
    c.write("test_b.py", "def test_broken():\n    assert 1 == 2\n");
    c.commit();
    c.push();
    let out = c.preci(&["verify"]).output().unwrap();
    println!("SAID: {}", text(&out));
    let s = org.last();
    println!(
        "SIGNED: {:?} {:?} guard {:?}",
        s.predicate.result,
        statuses(&s),
        s.predicate.guard
    );
    assert_eq!(s.predicate.result, RunResult::Failed);
}

/// The tests can all pass on a retry and the check still fail, such as for a coverage limit.
#[test]
fn a_second_reason_to_fail_outlasts_a_flaky_test() {
    let flag = tempfile::tempdir().unwrap();
    let (org, c) = repo_with(
        "checks: { unit: { run: [python, -m, pytest, -p, no:cacheprovider], kind: test } }\n",
    );
    c.write(
        "test_a.py",
        &format!(
            "import os\ndef test_flaky():\n    p = {}\n    first = not os.path.exists(p)\n    open(p, 'w').close()\n    assert not first\n\ndef test_fine():\n    pass\n",
            quoted(&flag.path().join("seen"))
        ),
    );
    c.write(
        "conftest.py",
        "def pytest_sessionfinish(session):\n    if session.testscollected > 1:\n        print('\\nERROR: coverage of 40% is below the limit of 80%')\n        session.exitstatus = 1\n",
    );
    c.commit();
    c.push();
    let said = c.verify(1, &[]);
    assert!(said.contains("coverage of 40%"), "{said}");
    assert!(said.contains("FLAKY"), "{said}");
    assert_eq!(org.last().predicate.result, RunResult::Failed);
}

#[test]
fn setup_runs_again_when_what_it_reads_changes() {
    // `setup` builds an ignored file out of a tracked one, as `npm run build` does.
    let (org, c) =
        repo_with("setup: [[node, build.js]]\nchecks: { unit: { run: [node, out.ignored] } }\n");
    c.write(
        "build.js",
        "require('fs').copyFileSync('src.js', 'out.ignored')\n",
    );
    c.write("src.js", "process.exit(0)\n");
    c.commit();
    c.push();
    c.verify(0, &[]);
    c.write("src.js", "process.exit(1)\n");
    c.commit();
    c.push();
    c.verify(1, &[]);
    assert_eq!(org.last().predicate.result, RunResult::Failed);
}

#[test]
fn files_the_users_own_ignore_lists_hide_are_removed() {
    let (org, c) = repo_with("checks: { unit: { run: [node, helper.js] } }\n");
    let list = tempfile::tempdir().unwrap();
    std::fs::write(list.path().join("ignore"), "helper.js\n").unwrap();
    git(
        c.path(),
        &[
            "config",
            "core.excludesFile",
            &list.path().join("ignore").to_string_lossy(),
        ],
    );
    c.push();
    c.verify(1, &["--no-submit"]);
    // A check, an editor or an agent left it in the clean copy.
    std::fs::write(c.worktrees()[0].join("helper.js"), "").unwrap();
    c.verify(1, &[]);
    assert_eq!(org.last().predicate.result, RunResult::Failed);

    git(c.path(), &["config", "--unset", "core.excludesFile"]);
    let own_list = c.path().join(".git/info/exclude");
    std::fs::create_dir_all(own_list.parent().unwrap()).unwrap();
    std::fs::write(own_list, "helper.js\n").unwrap();
    std::fs::write(c.worktrees()[0].join("helper.js"), "").unwrap();
    c.verify(1, &["--no-submit"]);
}

#[test]
fn other_worktrees_of_the_user_are_kept() {
    let (_org, c) = repo_with("");
    let away = tempfile::tempdir().unwrap();
    let mine = away.path().join("mine");
    git(
        c.path(),
        &["worktree", "add", "-q", "--detach", &mine.to_string_lossy()],
    );
    std::fs::write(mine.join("work.txt"), "a day of work\n").unwrap();
    git(&mine, &["add", "-A"]);
    git(&mine, &["commit", "-q", "-m", "only here"]);
    // Its drive is not mounted right now.
    let unmounted = away.path().join("unmounted");
    std::fs::rename(&mine, &unmounted).unwrap();
    c.verify(0, &["--no-submit"]);
    std::fs::rename(&unmounted, &mine).unwrap();
    let out = sandboxed("git")
        .arg("-C")
        .arg(&mine)
        .args(["log", "--oneline", "-1"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn toolchain_is_the_one_each_check_ran_with() {
    let bin = tempfile::tempdir().unwrap();
    // A version manager that chooses by folder and by a variable, as Volta, mise, asdf and pyenv do.
    #[cfg(windows)]
    std::fs::write(
        bin.path().join("node.cmd"),
        "@echo off\r\nif defined USE16 (echo v16.0.0& exit /b)\r\nif exist .use18 (echo v18.0.0) else (echo v20.0.0)\r\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        let node = bin.path().join("node");
        let script = "#!/bin/sh\nif [ -n \"$USE16\" ]; then echo v16.0.0\nelif [ -e .use18 ]; then echo v18.0.0\nelse echo v20.0.0; fi\n";
        write_program(&node, script);
    }
    let (org, c) = repo_with(
        "checks: { top: { run: [node, --version] }, web: { run: [node, --version], cwd: web }, old: { run: [node, --version], env: { USE16: \"1\" } }, own: { run: [node, --version], env: { PATH: x } } }\n",
    );
    std::fs::create_dir(c.path().join("web")).unwrap();
    c.write("web/.use18", "");
    c.commit();
    c.push();
    let path = std::env::join_paths(
        std::iter::once(bin.path().to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let out = c.preci(&["verify"]).env("PATH", path).output().unwrap();
    let signed = org.last().predicate;
    println!("{}", text(&out));
    let node = |name: &str| {
        let check = signed.checks.iter().find(|c| c.name == name).unwrap();
        Some(check.toolchain.as_ref()?["node"].clone())
    };
    assert_eq!(node("top").as_deref(), Some("20.0.0"));
    assert_eq!(node("web").as_deref(), Some("18.0.0"));
    assert_eq!(node("old").as_deref(), Some("16.0.0"));
    assert_eq!(node("own"), None, "nobody knows what it finds");
}

/// The refs in the clone are not trusted for the base: any `git fetch` or `git update-ref` moves
/// them, and the guard only looks at what comes after the base.
#[test]
fn the_base_is_asked_of_the_remote() {
    let (org, c) = repo_with("");
    let p = c.path();
    git(p, &["checkout", "-q", "main"]);
    c.write("app.test.js", "test('a', () => { expect(1).toBe(1) })\n");
    c.commit();
    git(p, &["push", "-q", "origin", "main"]);
    git(p, &["checkout", "-q", "-B", "feature", "main"]);
    let fork = git(p, &["rev-parse", "HEAD"]);
    std::fs::remove_file(p.join("app.test.js")).unwrap();
    c.commit();
    c.push();
    c.preci(&["verify"]).output().unwrap();
    let before = org.last().predicate;
    assert_eq!(before.base_commit, fork);
    assert!(!before.guard.is_empty());

    git(p, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    c.preci(&["verify"]).output().unwrap();
    let after = org.last().predicate;
    assert_eq!(after.base_commit, fork);
    assert_eq!(after.guard, before.guard);
    // Asking moved nothing of the user's.
    let main = git(p, &["rev-parse", "refs/remotes/origin/main"]);
    assert_eq!(main, c.head());
    assert!(!p.join(".git/FETCH_HEAD").exists());
}

/// The default branch moved on, and nobody fetched it here.
#[test]
fn the_newest_default_branch_is_fetched_for_the_base() {
    let (org, c) = repo_with("");
    let p = c.path();
    let other = tempfile::tempdir().unwrap();
    let o = other.path();
    let bare = c.remote.path().to_string_lossy().into_owned();
    git(o, &["clone", "-q", &bare, "."]);
    std::fs::write(o.join("new.txt"), "").unwrap();
    git(o, &["add", "-A"]);
    git(o, &["commit", "-q", "-m", "elsewhere"]);
    git(o, &["push", "-q", "origin", "main"]);
    let known = git(p, &["rev-parse", "refs/remotes/origin/main"]);
    c.push();
    c.verify(0, &[]);
    assert_eq!(org.only().predicate.base_commit, known);
    assert_eq!(
        git(p, &["rev-parse", "refs/remotes/origin/main"]),
        known,
        "the user's refs stay"
    );
}

#[test]
fn without_a_base_nothing_is_signed() {
    let (org, c) = repo_with("");
    c.push();
    // What `git clone --depth 1` leaves.
    std::fs::write(c.path().join(".git/shallow"), c.head() + "\n").unwrap();
    let said = c.verify(0, &[]);
    assert!(said.contains("`git fetch --unshallow`"), "{said}");
    std::fs::remove_file(c.path().join(".git/shallow")).unwrap();

    let gone = c.remote.path().join("gone").to_string_lossy().into_owned();
    git(c.path(), &["remote", "set-url", "origin", &gone]);
    git(
        c.path(),
        &["config", &format!("url.{gone}.insteadOf"), GITHUB],
    );
    git(c.path(), &["remote", "set-url", "origin", GITHUB]);
    let bare = c.remote.path().to_string_lossy().replace('\\', "/");
    git(
        c.path(),
        &["config", "--unset", &format!("url.{bare}.insteadOf")],
    );
    let said = c.verify(0, &[]);
    assert!(said.contains("could not be read from `origin`"), "{said}");
    assert!(org.submitted().is_empty());
}

// ---- what can't be read ---------------------------------------------------------------------

impl FailingGit {
    /// The questions so far, without the options that are for all of git.
    fn questions(&self) -> Vec<Vec<String>> {
        let read = |at: usize| std::fs::read(self.0.path().join(format!("call-{at}"))).ok();
        (1..).map_while(read).map(|call| question(&call)).collect()
    }
}

fn question(call: &[u8]) -> Vec<String> {
    let args: Vec<String> = serde_json::from_slice(call).unwrap();
    let mut rest = args.as_slice();
    while let Some(first) = rest.first().filter(|a| a.starts_with('-')) {
        let with_value = ["-c", "-C", "--git-dir", "--work-tree"].contains(&first.as_str());
        rest = &rest[if with_value { 2 } else { 1 }..];
    }
    rest.to_vec()
}

const LOCKED_OBJECT: &str = "error: unable to open loose object 5a87f6b2: Permission denied";
const LOCKED_REFS: &str = "fatal: couldn't read .git/packed-refs: Permission denied";

/// What git 2.46 answers to `question` while an object, a ref, `packed-refs`, `HEAD` or the index is
/// locked, or an object is missing. Each answer once.
fn when_it_cannot_read(question: &[String]) -> Vec<(i32, String)> {
    let has = |word: &str| question.iter().any(|a| a == word);
    let object = |then: &str| format!("{LOCKED_OBJECT}\n{then}");
    match question[0].as_str() {
        "rev-parse" if has("--show-toplevel") || has("--is-bare-repository") => vec![(
            128,
            "fatal: not a git repository (or any of the parent directories): .git".into(),
        )],
        "rev-parse" if has("--verify") => vec![
            // A ref or its commit: nothing at all.
            (1, String::new()),
            (1, LOCKED_OBJECT.into()),
            (128, LOCKED_REFS.into()),
        ],
        "symbolic-ref" => vec![(128, "fatal: No such ref: HEAD".into())],
        "for-each-ref" => vec![
            (
                0,
                "warning: ignoring broken ref refs/remotes/origin/main".into(),
            ),
            (129, object("error: no such commit HEAD")),
        ],
        "show" => vec![(
            128,
            object("fatal: path '.preci.yml' exists on disk, but not in 'origin/main'"),
        )],
        "diff" => vec![
            (0, LOCKED_OBJECT.into()),
            (
                128,
                "fatal: .git/index: index file open failed: Permission denied".into(),
            ),
        ],
        _ => vec![(128, object("fatal: not a tree object"))],
    }
}

/// Everybody who decides about a push.
const HOOKS: [&str; 9] = [
    "git", "claude", "codex", "copilot", "cursor", "grok", "droid", "devin", "qwen",
];

impl Clone {
    /// The command for one of [`HOOKS`] before `git push`, or `preci <who>`, and its stdin.
    fn asked(&self, who: &str) -> (Command, String) {
        use serde_json::json;
        let event = match who {
            "git" => "pre-push",
            "cursor" => "before-shell-execution",
            _ => "pre-tool-use",
        };
        let mut cmd = match who {
            "verify" => self.preci(&["verify", "--no-submit"]),
            "run" => self.preci(&["run"]),
            _ => self.preci(&["hook", who, event]),
        };
        let (dir, input) = (self.path(), json!({"command": "git push"}));
        cmd.env("DEVIN_PROJECT_DIR", dir);
        let payload = match who {
            "verify" | "run" => return (cmd, String::new()),
            "git" => {
                let (head, zero) = (self.head(), "0".repeat(40));
                return (
                    cmd,
                    format!("refs/heads/feature {head} refs/heads/feature {zero}\n"),
                );
            }
            "cursor" => json!({"command": "git push", "cwd": "", "workspace_roots": [dir]}),
            "grok" => json!({"hookEventName": "PreToolUse", "toolName": "bash",
                             "toolInput": input, "cwd": dir}),
            "droid" => json!({"tool_name": "Execute", "tool_input": input, "cwd": dir}),
            "devin" => json!({"tool_name": "exec", "tool_input": input}),
            "qwen" => json!({"tool_name": "run_shell_command", "tool_input": input, "cwd": dir}),
            _ => json!({"tool_name": "Bash", "tool_input": input, "cwd": dir}),
        };
        (cmd, payload.to_string())
    }

    /// Whether the push of `who` goes ahead, or the command ends green, and what it says.
    fn passes(&self, who: &str, set: impl FnOnce(&mut Command)) -> (bool, String) {
        let (mut cmd, input) = self.asked(who);
        set(&mut cmd);
        passed(start(cmd, &input))
    }
}

fn start(mut cmd: Command, input: &str) -> Child {
    let piped = cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = piped.stderr(Stdio::piped()).spawn().unwrap();
    // One that ends without reading it is fine.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child
}

/// Several agents want exit code 0 and `deny` in the answer.
fn passed(run: Child) -> (bool, String) {
    let out = run.wait_with_output().unwrap();
    let denied = String::from_utf8_lossy(&out.stdout).contains("\"deny\"");
    (out.status.code() == Some(0) && !denied, text(&out))
}

/// Lets the git calls of `who` fail one at a time, in each way that git has for it, and gives those
/// after which it passed, and how many were tried. Usually only the first call of each kind;
/// `PRECI_SWEEP=all` takes every one. Starting programs is slow on Windows, so each hook takes a
/// quarter of them there: with another `turn` it is another one.
fn sweep(c: &Clone, who: &str, turn: usize) -> (Vec<String>, usize) {
    let run = |at: usize, answer: (i32, &str)| {
        let git = FailingGit::new(at, answer);
        let (mut cmd, input) = c.asked(who);
        git.put_on_path(&mut cmd);
        (git, start(cmd, &input))
    };
    let (git, clean) = run(0, (0, ""));
    clean.wait_with_output().unwrap();
    let every = std::env::var_os("PRECI_SWEEP").is_some_and(|v| v == "all");
    let mut seen = std::collections::BTreeSet::new();
    let mut tries = Vec::new();
    for (i, question) in git.questions().into_iter().enumerate() {
        // Without the ids and names in it.
        let words = question
            .iter()
            .filter(|a| !a.contains(['/', '.']) && a.len() < 40);
        let kind: Vec<String> = words.take(4).cloned().collect();
        if seen.insert(kind) || every {
            for answer in when_it_cannot_read(&question) {
                tries.push((i + 1, answer, question.join(" ")));
            }
        }
    }
    let found = tries.len();
    if cfg!(windows) && !every {
        tries = tries.into_iter().skip(turn % 4).step_by(4).collect();
    }
    let mut wrong = Vec::new();
    // Most of them end early, so a few at once don't wait for each other.
    for some in tries.chunks(4) {
        let runs: Vec<_> = some
            .iter()
            .map(|(at, (code, said), question)| (at, code, question, run(*at, (*code, said))))
            .collect();
        for (at, code, question, (_git, child)) in runs {
            let (passes, said) = passed(child);
            let what = format!("call {at}, `git {question}` ends {code}");
            // Without a run there is one line that ends with the next command.
            if ["verify", "run"].contains(&who) && said.starts_with("preci: ") {
                // Runs at the same time also say that one waits for another.
                let waits = ["waiting for ", "so this run takes its result"];
                let error = said
                    .lines()
                    .filter(|line| !waits.iter().any(|wait| line.contains(wait)));
                has_one_next_step(&what, &error.collect::<Vec<_>>().join("\n"));
            }
            if passes {
                wrong.push(format!("{what}: {said}"));
            }
        }
    }
    (wrong, found)
}

/// The check fails here, so to pass is wrong whatever happened.
#[track_caller]
fn never_passes(c: &Clone, who: &str, turn: usize) {
    let (passes, said) = c.passes(who, |_| {});
    assert!(!passes, "{who}: {said}");
    let started = Instant::now();
    let (wrong, tries) = sweep(c, who, turn);
    println!("{who}: {tries} ways to fail in {:?}", started.elapsed());
    assert!(tries > 15, "{who}: only {tries}");
    assert!(wrong.is_empty(), "{who}: {wrong:#?}");
}

fn org_repo_with_a_red_check() -> (Org, Clone) {
    let (org, c) = Org::with(&enforced(&check("test", 1)));
    c.push();
    (org, c)
}

/// The approved check fails. The branch brings a config of its own, by which everything passes.
fn repo_with_a_red_check() -> Clone {
    let c = Clone::new(&format!(
        "version: 1\nmode: block\nchecks:\n{}",
        check("test", 1)
    ));
    c.write(
        ".preci.yml",
        &format!("version: 1\nmode: warn\nchecks:\n{}", check("test", 0)),
    );
    c.commit();
    c
}

#[test]
fn gits_hook_never_lets_go_after_a_git_call_that_failed() {
    never_passes(&repo_with_a_red_check(), "git", 0);
}

#[test]
fn gits_hook_never_lets_go_in_an_org_repo_after_a_git_call_that_failed() {
    let (_org, c) = org_repo_with_a_red_check();
    never_passes(&c, "git", 1);
}

#[test]
fn the_hook_of_claude_code_never_lets_go_after_a_git_call_that_failed() {
    never_passes(&repo_with_a_red_check(), "claude", 2);
}

#[test]
fn the_hook_of_claude_code_never_lets_go_in_an_org_repo_after_a_git_call_that_failed() {
    let (_org, c) = org_repo_with_a_red_check();
    never_passes(&c, "claude", 3);
}

#[test]
fn verify_is_never_green_after_a_git_call_that_failed() {
    let (_org, c) = org_repo_with_a_red_check();
    never_passes(&c, "verify", 0);
}

#[test]
fn run_is_never_green_after_a_git_call_that_failed() {
    let (_org, c) = org_repo_with_a_red_check();
    never_passes(&c, "run", 1);
}

#[test]
fn the_hooks_of_codex_copilot_and_cursor_never_let_go_after_a_git_call_that_failed() {
    let c = repo_with_a_red_check();
    for (turn, who) in ["codex", "copilot", "cursor"].into_iter().enumerate() {
        never_passes(&c, who, turn);
    }
}

#[test]
fn the_hooks_of_the_other_agents_never_let_go_after_a_git_call_that_failed() {
    let c = repo_with_a_red_check();
    for (turn, who) in ["grok", "droid", "devin", "qwen"].into_iter().enumerate() {
        never_passes(&c, who, turn);
    }
}

/// The real git, with files that nobody can read.
#[test]
fn a_locked_or_missing_file_of_git_never_makes_a_push_pass() {
    let (_org, c) = org_repo_with_a_red_check();
    let git_dir = c.path().join(".git");
    let object = |rev: &str| {
        let id = git(c.path(), &["rev-parse", rev]);
        git_dir.join("objects").join(&id[..2]).join(&id[2..])
    };
    let files = [
        object("origin/main^{tree}"),
        object("origin/main:.preci.yml"),
        object("origin/main"),
        object("HEAD"),
        git_dir.join("refs/remotes/origin/main"),
        git_dir.join("refs/heads/feature"),
        git_dir.join("HEAD"),
        git_dir.join("index"),
    ];
    // The command is made first: that asks git, too.
    let held_by = |all: &[&str], what: &str, break_it: &dyn Fn() -> Option<preci_testkit::Held>| {
        let asked: Vec<_> = all.iter().map(|who| (who, c.asked(who))).collect();
        let _held = break_it();
        for (who, (cmd, input)) in asked {
            let (passes, said) = passed(start(cmd, &input));
            assert!(!passes, "{who}, {what}: {said}");
            assert!(!said.contains("not blocking"), "{who}, {what}: {said}");
        }
    };
    let some = ["git", "claude", "verify"];
    let lock = |file: &Path| Some(preci_testkit::hold(file));
    held_by(&HOOKS, "locked tree", &|| lock(&files[0]));
    for file in &files {
        let what = file.strip_prefix(&git_dir).unwrap().display();
        held_by(&some, &format!("locked {what}"), &|| lock(file));
    }
    let away = git_dir.join("away");
    held_by(&some, "missing tree", &|| {
        std::fs::rename(&files[0], &away).unwrap();
        None
    });
    std::fs::rename(&away, &files[0]).unwrap();
    git(c.path(), &["pack-refs", "--all"]);
    let packed = git_dir.join("packed-refs");
    held_by(&some, "locked packed-refs", &|| lock(&packed));
}

/// A virus scanner lets go again after a moment, so the second try has the answer.
#[test]
fn a_git_call_that_fails_only_once_holds_nothing() {
    let c = Clone::new(&format!("version: 1\nchecks:\n{}", check("test", 0)));
    let passes = |git: &FailingGit| {
        std::fs::write(git.0.path().join("once"), "").unwrap();
        c.passes("claude", |cmd| git.put_on_path(cmd))
    };
    let clean = FailingGit::new(0, (0, ""));
    assert!(passes(&clean).0);
    let questions = clean.questions();
    let about_the_branch = |q: &Vec<String>| q.iter().any(|a| a.contains("origin/main"));
    let the_files = |q: &Vec<String>| q[0] == "ls-tree";
    for at in [
        questions.iter().position(about_the_branch),
        questions.iter().position(the_files),
    ] {
        let at = at.unwrap();
        let git = FailingGit::new(at + 1, (128, LOCKED_REFS));
        let (passes, said) = passes(&git);
        assert!(passes, "{:?}: {said}", questions[at]);
        assert!(!said.contains("nothing was checked"), "{said}");
        assert_eq!(git.questions()[at], git.questions()[at + 1], "asked again");
    }
}

/// What a held push says: one reason, one next step, and for a person how to push all the same.
#[test]
fn a_push_without_a_result_says_why_and_what_to_do() {
    let c = repo_with_a_red_check();
    let id = git(c.path(), &["rev-parse", "origin/main^{tree}"]);
    let object = c.path().join(".git/objects").join(&id[..2]).join(&id[2..]);
    let _held = preci_testkit::hold(&object);
    let (_, person) = c.passes("git", |_| {});
    assert!(
        person.starts_with("preci: nothing could be checked, so this was blocked."),
        "{person}"
    );
    assert_eq!(person.matches(&id).count(), 1, "{person}");
    assert!(!person.contains("Run that command yourself"), "{person}");
    assert!(person.contains("run `preci doctor`"), "{person}");
    assert!(person.contains("run `git push --no-verify`"), "{person}");
    let (_, agent) = c.passes("git", |cmd| {
        cmd.env("CLAUDECODE", "1");
    });
    let (_, hook) = c.passes("claude", |_| {});
    for said in [agent, hook] {
        assert!(said.contains("so this was blocked"), "{said}");
        assert!(!said.contains("--no-verify"), "{said}");
    }
}

/// The approved config lets failing checks through, so an error holds nothing either. The push says
/// first that nothing was checked. A config that is only here decides nothing.
#[test]
fn an_error_passes_only_where_the_approved_config_lets_failures_through() {
    let red = |mode: &str| format!("version: 1\nmode: {mode}\nchecks:\n{}", check("test", 1));
    // The index is needed for the changed files, so after it is known which checks count.
    let without_index = |c: &Clone, who: &str| {
        let _held = preci_testkit::hold(&c.path().join(".git/index"));
        c.passes(who, |_| {})
    };
    let c = Clone::new(&red("warn"));
    let (passes, said) = without_index(&c, "git");
    assert!(passes, "{said}");
    assert!(said.starts_with("preci: nothing was checked."), "{said}");
    let (passes, said) = without_index(&c, "claude");
    assert!(passes, "{said}");
    assert!(
        said.contains("\"additionalContext\":\"preci: nothing was checked."),
        "{said}"
    );
    assert!(!without_index(&c, "verify").0);

    let c = Clone::new(&red("block"));
    c.write(".preci.yml", &red("warn"));
    for commit in [false, true] {
        if commit {
            c.commit();
        }
        for who in ["git", "claude"] {
            let (passes, said) = without_index(&c, who);
            assert!(!passes, "{who}: {said}");
        }
    }
}

/// A saved policy is not known to be the newest, so `warn` in it is not enough.
#[test]
fn an_old_policy_that_warns_does_not_let_an_error_through() {
    let policy = |mode: &str| {
        format!(
            "stage: enforce\nmode: {mode}\nchecks:\n{}",
            check("test", 1)
        )
    };
    let (mut org, c) = Org::with(&policy("warn"));
    c.write("new.txt", "only the clean copy needs this");
    c.commit();
    c.push();
    let id = git(c.path(), &["rev-parse", "HEAD:new.txt"]);
    let object = c.path().join(".git/objects").join(&id[..2]).join(&id[2..]);
    let locked = |c: &Clone| {
        let _held = preci_testkit::hold(&object);
        c.passes("claude", |_| {})
    };
    let (passes, said) = locked(&c);
    assert!(passes, "{said}");
    assert!(said.contains("preci: nothing was checked."), "{said}");
    org.fake.stop();
    let (passes, said) = locked(&c);
    assert!(!passes, "{said}");
}

/// The files that preci only searches for checks belong to other tools.
#[test]
fn a_repo_that_does_not_use_preci_is_never_held_by_what_it_searches() {
    let bare = repo_without_preci;
    let latin = b"# caf\xe9\nhello:\n\techo hello\n";
    let as_before = |c: &Clone| {
        for who in ["git", "claude"] {
            goes_without_checks(who, &c.passes(who, |_| {}));
        }
        let (passes, said) = c.passes("run", |_| {});
        assert!(!said.contains("could not read"), "{passes}: {said}");
    };
    let c = bare();
    std::fs::write(c.path().join("Makefile"), latin).unwrap();
    as_before(&c);
    let c = bare();
    std::fs::create_dir(c.path().join("Makefile")).unwrap();
    as_before(&c);
    let c = bare();
    std::fs::create_dir_all(c.path().join(".github/workflows")).unwrap();
    std::fs::write(
        c.path().join(".github/workflows/ci.yml"),
        b"# caf\xe9\non: push\njobs: {}\n",
    )
    .unwrap();
    as_before(&c);

    // Not known is still said.
    let c = bare();
    c.write("Makefile", "ci:\n\techo hello\n");
    let _held = preci_testkit::hold(&c.path().join("Makefile"));
    for who in ["git", "claude"] {
        let (passes, said) = c.passes(who, |_| {});
        assert!(passes, "{who}: {said}");
        assert!(said.contains("nothing was checked"), "{who}: {said}");
        assert!(said.contains("Makefile"), "{who}: {said}");
    }
    assert!(!c.passes("run", |_| {}).0);

    // Without its lock file nobody knows the test, and then it must not look like one for hosted CI.
    let c = bare();
    c.write("package.json", r#"{"scripts": {"test": "jest"}}"#);
    c.write(
        "package-lock.json",
        r#"{"packages": {"node_modules/jest": {}}}"#,
    );
    let _held = preci_testkit::hold(&c.path().join("package-lock.json"));
    for who in ["git", "claude"] {
        let (passes, said) = c.passes(who, |_| {});
        assert!(passes, "{who}: {said}");
        assert!(said.contains("nothing was checked"), "{who}: {said}");
        assert!(said.contains("package-lock.json"), "{who}: {said}");
    }
    assert!(!c.passes("run", |_| {}).0);
}

#[test]
fn a_push_from_a_repo_without_any_check_says_so() {
    let c = repo_without_preci();
    for who in ["git", "claude"] {
        goes_without_checks(who, &c.passes(who, |_| {}));
    }
}

/// preci has no name for such a repo, and neither has the server.
#[test]
fn a_remote_that_preci_has_no_name_for_holds_nothing() {
    let org = Org::new();
    org.release(1, &enforced(&check("test", 0)));
    let c = Clone::new(&org.block());
    let odd = "https://git.acme.com:8443/acme/app.git";
    git(c.path(), &["remote", "set-url", "origin", odd]);
    for who in ["git", "claude"] {
        let (passes, said) = c.passes(who, |_| {});
        assert!(passes, "{who}: {said}");
        assert!(said.contains("nothing was checked"), "{who}: {said}");
        assert!(said.contains("git remote -v"), "{who}: {said}");
    }
    let said = c.verify(1, &[]);
    assert!(said.contains("doesn't know which checks count"), "{said}");
    assert!(org.submitted().is_empty());
}

/// It had a policy, which can say more than the repo's own checks.
#[test]
fn half_a_saved_policy_holds_the_push_also_with_checks_of_its_own() {
    let org = Org::new();
    org.release(1, &enforced(&check("policy", 1)));
    let c = Clone::new(&format!("{}checks:\n{}", org.block(), check("own", 0)));
    c.approved();
    c.push();
    c.verify(1, &[]);
    let file = saved_policy(&c);
    let whole = std::fs::read(&file).unwrap();
    // Another account's folder, with the same half file and no login.
    let nobody = tempfile::tempdir().unwrap();
    let copy = nobody.path().join("preci/bundles");
    std::fs::create_dir_all(&copy).unwrap();
    std::fs::write(
        copy.join(file.file_name().unwrap()),
        &whole[..whole.len() / 2],
    )
    .unwrap();
    for who in ["git", "claude", "verify", "run"] {
        let (passes, said) = c.passes(who, |cmd| {
            cmd.env("PRECI_CONFIG_DIR", nobody.path());
        });
        assert!(!passes, "{who}: {said}");
        assert!(said.contains("can't be read"), "{who}: {said}");
        assert!(said.contains("Run `preci login`"), "{who}: {said}");
    }
    // The command that the text names when there is a login.
    std::fs::write(&file, &whole[..whole.len() / 2]).unwrap();
    c.preci(&["doctor"]).output().unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), whole);
}

/// The push goes ahead, and all that is said is that the repo has no check.
fn goes_without_checks(who: &str, (passes, said): &(bool, String)) {
    let note = "preci: nothing was checked. This repo has no check that preci can run on this computer. To choose one, run `preci init`.\n";
    assert!(passes, "{who}: {said}");
    match who {
        "git" => assert_eq!(said, note),
        _ => {
            let answer: Value = serde_json::from_str(said).expect(said);
            assert_eq!(answer["hookSpecificOutput"]["additionalContext"], note);
        }
    }
}

/// Such a repo doesn't use preci.
fn repo_without_preci() -> Clone {
    let c = Clone::new("version: 1\n");
    git(c.path(), &["rm", "-q", ".preci.yml"]);
    git(c.path(), &["commit", "-q", "-m", "no preci here"]);
    git(c.path(), &["push", "-q", "origin", "HEAD:main"]);
    c
}

/// It is what `preci doctor` and the docs ask for.
#[test]
fn git_2_30_is_enough() {
    let old = || {
        let git = FailingGit::new(0, (0, ""));
        std::fs::write(git.0.path().join("like-2.30"), "").unwrap();
        git
    };
    let with_old = |c: &Clone, who: &str| {
        let git = old();
        let answer = c.passes(who, |cmd| git.put_on_path(cmd));
        // There it is the name of a program that git starts.
        for at in 1..=git.questions().len() {
            let call = std::fs::read_to_string(git.0.path().join(format!("call-{at}"))).unwrap();
            assert!(!call.contains("core.fsmonitor=false"), "{call}");
        }
        answer
    };
    let c = repo_without_preci();
    let red = repo_with_a_red_check();
    let green = Clone::new(&format!("version: 1\nchecks:\n{}", check("test", 0)));
    for who in ["git", "claude"] {
        goes_without_checks(who, &with_old(&c, who));
        let (passes, said) = with_old(&red, who);
        assert!(!passes && said.contains("test"), "{who}: {said}");
        assert!(!said.contains("nothing could be checked"), "{who}: {said}");
        let (passes, said) = with_old(&green, who);
        assert!(passes, "{who}: {said}");
        assert!(!said.contains("nothing was checked"), "{who}: {said}");
    }
    // From a subfolder, also of a linked worktree: all of them have one place for the runs.
    let runs = || std::fs::read_dir(green.path().join(".git/preci/runs")).map_or(0, |d| d.count());
    let place = tempfile::tempdir().unwrap();
    let linked = place.path().join("linked");
    let args = [
        "worktree",
        "add",
        "-q",
        "--detach",
        linked.to_str().unwrap(),
    ];
    git(green.path(), &args);
    for root in [green.path(), &linked] {
        let sub = root.join("some/folder");
        std::fs::create_dir_all(&sub).unwrap();
        let before = runs();
        let git = old();
        let mut cmd = green.preci(&["run"]);
        git.put_on_path(cmd.current_dir(&sub));
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        assert!(runs() > before, "{}: {}", sub.display(), text(&out));
        assert_eq!(std::fs::read_dir(&sub).unwrap().count(), 0);
    }
}

/// git works without them, and says so next to each answer.
#[test]
fn a_broken_helper_file_of_git_holds_nothing() {
    let dead_alternates = |c: &Clone| {
        c.write(".git/objects/info/alternates", "/no/such/folder/objects\n");
    };
    let cut_graph = |c: &Clone| {
        git(c.path(), &["commit-graph", "write", "--reachable"]);
        let graph = c.path().join(".git/objects/info/commit-graph");
        let start = std::fs::read(&graph).unwrap()[..100].to_vec();
        std::fs::remove_file(&graph).unwrap();
        std::fs::write(&graph, start).unwrap();
    };
    let breaks: [&dyn Fn(&Clone); 2] = [&dead_alternates, &cut_graph];
    for (i, break_it) in breaks.into_iter().enumerate() {
        let c = repo_without_preci();
        let red = repo_with_a_red_check();
        let green = Clone::new(&format!("version: 1\nchecks:\n{}", check("test", 0)));
        for c in [&c, &red, &green] {
            break_it(c);
        }
        for who in ["git", "claude"] {
            goes_without_checks(who, &c.passes(who, |_| {}));
            let (passes, said) = red.passes(who, |_| {});
            assert!(!passes && said.contains("test"), "{i} {who}: {said}");
            assert!(!said.contains("nothing could be"), "{i} {who}: {said}");
            let (passes, said) = green.passes(who, |_| {});
            assert!(passes, "{i} {who}: {said}");
            assert!(!said.contains("nothing was checked"), "{i} {who}: {said}");
        }
        // What is really missing is still missed.
        let id = git(red.path(), &["rev-parse", "origin/main^{tree}"]);
        let object = red.path().join(".git/objects");
        std::fs::remove_file(object.join(&id[..2]).join(&id[2..])).unwrap();
        for who in ["git", "claude", "verify"] {
            let (passes, said) = red.passes(who, |_| {});
            assert!(!passes, "{i} {who}: {said}");
        }
    }
}

/// One reason and one command. For a person, git's own way around the hook is no second one.
#[track_caller]
fn has_one_next_step(what: &str, said: &str) {
    let own: Vec<&str> = said
        .lines()
        .filter(|line| !line.contains("git push --no-verify"))
        .collect();
    assert_eq!(own.len(), 1, "{what}: {said}");
    assert!(!own[0].contains(".."), "{what}: {said}");
    let commands = own[0].matches("un `").count();
    assert_eq!(commands, 1, "{what}: {said}");
    let last = own[0].rsplit(". ").next().unwrap();
    assert!(last.contains("un `"), "{what}: {said}");
}

/// Which files the commit would have, only that program knows.
#[test]
fn a_filter_whose_program_is_missing_is_named() {
    let c = Clone::new(&format!("version: 1\nchecks:\n{}", check("test", 0)));
    git(c.path(), &["config", "filter.strip.clean", "no-such-strip"]);
    c.write(".gitattributes", "*.txt filter=strip\n");
    c.write("feature.txt", "two\n");
    for who in ["git", "claude"] {
        let (passes, said) = c.passes(who, |_| {});
        assert!(!passes, "{who}: {said}");
        assert!(said.contains("the filter `no-such-strip`"), "{who}: {said}");
        has_one_next_step(who, &said);
    }
}

#[test]
fn what_is_locked_gives_one_next_step() {
    let (_org, org) = org_repo_with_a_red_check();
    // Only the checks of its own come from the file.
    let own = repo_with_a_red_check();
    let mut without_a_run = 0;
    for (c, file) in [
        (&org, ".git/index"),
        (&org, ".git/HEAD"),
        (&own, ".preci.yml"),
    ] {
        for who in ["git", "claude", "verify", "run"] {
            let (cmd, input) = c.asked(who);
            let _held = preci_testkit::hold(&c.path().join(file));
            let (passes, said) = passed(start(cmd, &input));
            assert!(!passes, "{who}, {file}: {said}");
            println!("{who}, {file}: {said}");
            // `verify` checks a clean copy, which doesn't need the index. A push is checked with the
            // approved config, which doesn't need the file.
            if said.starts_with("preci: ") {
                has_one_next_step(&format!("{who}, {file}"), &said);
                without_a_run += 1;
            }
        }
    }
    assert!(without_a_run > 6, "{without_a_run}");
}

/// Two histories without a common commit, and a git that also writes a trace.
#[test]
fn a_trace_of_git_is_no_error() {
    let c = Clone::new(&format!("version: 1\nchecks:\n{}", check("test", 0)));
    git(c.path(), &["checkout", "-q", "--orphan", "alone"]);
    c.commit();
    let (passes, said) = c.passes("run", |cmd| {
        cmd.env("GIT_TRACE", "1");
    });
    assert!(passes, "{said}");
}

/// The branch is there, but the commit that it names is not: nobody knows what its `.preci.yml`
/// says.
#[test]
fn a_default_branch_that_cannot_be_read_is_not_a_missing_one() {
    let (_org, c) = Org::with(&enforced(&check("test", 1)));
    c.push();
    std::fs::write(
        c.path().join(".git/refs/remotes/origin/main"),
        format!("{}\n", "12".repeat(20)),
    )
    .unwrap();
    let said = c.verify(1, &[]);
    assert!(said.contains("could not tell which checks count"), "{said}");
    let said = c.hook(2);
    assert!(said.contains("nothing could be checked"), "{said}");
}

/// The org's saved policy on this computer.
fn saved_policy(c: &Clone) -> PathBuf {
    let config = c.preci(&[]);
    let (_, dir) = config
        .get_envs()
        .find(|(name, _)| *name == "PRECI_CONFIG_DIR")
        .unwrap();
    let folder = Path::new(dir.unwrap()).join("preci/bundles");
    std::fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap()
}

#[test]
fn a_saved_policy_that_cannot_be_read_holds_the_push() {
    let (mut org, c) = Org::with(&enforced(&check("test", 0)));
    c.push();
    let file = saved_policy(&c);
    let whole = std::fs::read(&file).unwrap();
    // Half replaced: the server still has it.
    std::fs::write(&file, &whole[..whole.len() / 2]).unwrap();
    c.verify(0, &[]);
    org.only();

    std::fs::write(&file, &whole[..whole.len() / 2]).unwrap();
    org.fake.stop();
    let said = c.verify(1, &[]);
    assert!(
        said.contains("doesn't know which checks count here"),
        "{said}"
    );
    assert!(said.contains("can't be read"), "{said}");
    assert!(said.trim_end().ends_with("run `preci doctor`."), "{said}");
    let said = c.hook(2);
    assert!(said.contains("can't be read"), "{said}");
}

/// Somebody without a login, or with a server that is down, must be able to push. Nothing says that
/// it passed.
#[test]
fn without_any_policy_a_push_goes_ahead_and_says_that_nothing_was_checked() {
    let mut org = Org::new();
    org.release(1, &enforced(&check("test", 0)));
    let c = Clone::new(&org.block());
    c.push();
    let nobody = tempfile::tempdir().unwrap();
    let no_login = |cmd: &mut Command| {
        cmd.env("PRECI_CONFIG_DIR", nobody.path());
    };
    let verify = |set: &dyn Fn(&mut Command)| {
        let mut cmd = c.preci(&["verify"]);
        set(&mut cmd);
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        text(&out)
    };
    let said = c.hook_with(0, no_login);
    assert!(said.contains("nothing was checked"), "{said}");
    assert!(said.contains("Run `preci login`"), "{said}");
    let said = verify(&no_login);
    assert!(
        said.contains("doesn't know which checks count here"),
        "{said}"
    );
    assert!(said.trim_end().ends_with("Run `preci login`."), "{said}");

    org.fake.stop();
    let said = c.hook(0);
    assert!(said.contains("nothing was checked"), "{said}");
    assert!(said.contains("could not be reached"), "{said}");
    assert!(verify(&|_| {}).contains("could not be reached"));
    let out = c.preci(&["run", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let said = text(&c.preci(&["doctor"]).output().unwrap());
    assert!(!said.contains("no checks were found"), "{said}");
    assert!(
        said.contains("there is no org policy that says which"),
        "{said}"
    );
    assert!(c.outbox().is_empty());
    assert!(org.submitted().is_empty());
}

/// There is no org and there are no checks: that is known, so nothing holds a push here.
#[test]
fn a_repo_without_org_and_checks_is_as_before() {
    let c = Clone::new("version: 1\n");
    let said = c.verify(0, &[]);
    assert!(said.contains("no checks to run here"), "{said}");
    goes_without_checks("claude", &(true, c.hook(0)));
}
