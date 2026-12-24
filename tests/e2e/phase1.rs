//! The Phase 1 exit test (design spec §10), with the built `preci` driven only as a subprocess.
//!
//! "Installing" means copying the binary into a temp `bin` on PATH. Everything a subprocess can
//! write to (home, config dirs, global git config) is inside one temp dir, and `claude` is a
//! stub that records its arguments.
//!
//! Run it with `cargo test -p preci-e2e -- --include-ignored`. It needs node and npm.

#[path = "support/machine.rs"]
mod machine;

use std::fs;
use std::path::Path;
use std::time::Instant;

use machine::Machine;
use preci_testkit::{FixtureRepo, fixture};
use serde_json::{Value, json};

/// A user's own settings: other hooks, odd indentation and a trailing newline, so "byte for
/// byte" after `remove` means something.
const USER_SETTINGS: &str = "{\n\t\"theme\": \"dark\",\n      \"permissions\": {\"allow\": [\"Bash(ls:*)\"]},\n  \"hooks\": {\n\t\t\"PreToolUse\": [\n   {\"matcher\":\"Edit\",\"hooks\":[{\"type\":\"command\",\"command\":\"fmt-check\"}]}\n  ],\n      \"Stop\": [ {\"hooks\": [{\"type\": \"command\", \"command\": \"notify-done\"}]} ]\n  }\n}\n";

const CHECKS: &str = "version: 1\nmode: block\nchecks:\n  test:\n    run: [npm, test]\n    kind: test\n  lint:\n    run: [npm, run, lint]\n    kind: lint\n";

/// The fixture's `main` is red on purpose (`billing › rounds cents`) and other tests rely on
/// that. preci blocks on any failing check, so the main flow needs a green `main`: it gets this
/// correct rounding in the seeded copy only.
const ROUNDING_FIXED: &str = "// Rounds a dollar amount to whole cents.\nexport function roundCents(amount: number): number {\n  return Number(Math.round(Number(`${amount}e2`)) + \"e-2\");\n}\n\nexport function total(prices: number[]): number {\n  return roundCents(prices.reduce((a, b) => a + b, 0));\n}\n";

/// What only this test asks of the machine.
impl Machine {
    fn claude_calls(&self) -> String {
        fs::read_to_string(self.root.path().join("bin/claude-calls.txt")).unwrap_or_default()
    }

    /// The agent's `git push`: the hooks first, and git only if none of them blocked.
    fn agent_push(&self, repo: &Path) -> Option<String> {
        let blocked = self.pre_tool_use(repo, "git push origin feat");
        if blocked.is_none() {
            self.git_ok(repo, &["push", "-q", "origin", "feat"]);
        }
        blocked
    }
}

/// The user's project: `node-vitest` with `.preci.yml` on `main`, a bare remote and a `feat`
/// branch that carries the broken change.
struct Project {
    fx: FixtureRepo,
    remote: tempfile::TempDir,
}

impl Project {
    fn new(machine: &Machine, green_main: bool) -> Project {
        Project::with_checks(machine, green_main, Some(CHECKS))
    }

    /// `checks` is the `.preci.yml` on `main`; `None` leaves the repo without one.
    fn with_checks(machine: &Machine, green_main: bool, checks: Option<&str>) -> Project {
        let fx = fixture("node-vitest");
        assert!(
            fx.npm_install(),
            "node and npm are required for the exit test: install Node 22, then run it again"
        );
        let dir = fx.dir.path();
        if green_main {
            fx.write("src/billing/cents.ts", ROUNDING_FIXED);
        }
        if let Some(checks) = checks {
            fx.write(".preci.yml", checks);
        }
        // On Unix the linked `node_modules` is a symlink, which `node_modules/` in the
        // fixture's .gitignore does not match.
        fx.write(".git/info/exclude", "node_modules\n");
        machine.git_ok(dir, &["add", "-A"]);
        machine.git_ok(dir, &["commit", "-q", "-m", "checks"]);

        let remote = tempfile::tempdir().expect("temp dir");
        machine.git_ok(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        let url = remote.path().to_string_lossy().into_owned();
        machine.git_ok(dir, &["remote", "add", "origin", &url]);
        machine.git_ok(dir, &["push", "-q", "origin", "main"]);
        machine.git_ok(dir, &["checkout", "-q", "-b", "feat"]);
        fx.apply_break(true);
        Project { fx, remote }
    }

    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    /// The commit `feat` points to on the remote, or an empty string.
    fn pushed(&self, machine: &Machine) -> String {
        let line = machine.git_ok(self.remote.path(), &["for-each-ref", "refs/heads/feat"]);
        line.split_whitespace().next().unwrap_or("").to_string()
    }
}

/// The product's budget rule: `ceil(chars / 4)`.
fn tokens(digest: &str) -> usize {
    digest.trim_end().chars().count().div_ceil(4)
}

/// The manifest after `remove`: gone, or listing nothing.
fn assert_manifest_empty(machine: &Machine) {
    let path = machine.root.path().join("config/preci/installed.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    let manifest: Value = serde_json::from_str(&text).expect("manifest is JSON");
    assert_eq!(manifest["entries"], json!([]), "{text}");
}

#[test]
#[ignore = "slow, needs node: cargo test -p preci-e2e -- --include-ignored"]
fn phase1_exit_test() {
    let total = Instant::now();

    // 1. Nothing to installed.
    let (machine, copy_time) = Machine::install();
    fs::write(machine.settings(), USER_SETTINGS).expect("seed settings");
    let adding = Instant::now();
    machine.add_claude();
    // Reported, never asserted: the under-2-minutes exit criterion is about a person.
    let installed_in = copy_time + adding.elapsed();
    let wired = fs::read_to_string(machine.settings()).expect("settings");
    assert_ne!(wired, USER_SETTINGS);
    for theirs in ["\"dark\"", "Bash(ls:*)", "fmt-check", "notify-done"] {
        assert!(wired.contains(theirs), "lost the user's {theirs}:\n{wired}");
    }
    let calls = machine.claude_calls();
    assert!(
        calls.contains("mcp add") && calls.contains("preci"),
        "{calls}"
    );

    // 2. The agent commits a change with a failing test (and a deleted one) and pushes.
    let project = Project::new(&machine, true);

    // 3 and 4. The push is blocked with a short digest that warns about the deleted test.
    let checking = Instant::now();
    let digest = machine
        .agent_push(project.dir())
        .expect("the push of a failing test must be blocked");
    let blocked_in = checking.elapsed();
    eprintln!("{digest}");
    assert_eq!(project.pushed(&machine), "", "a blocked push reached git");
    assert!(
        tokens(&digest) <= 400,
        "{} tokens:\n{digest}",
        tokens(&digest)
    );
    // Enough to fix it without reading a raw log: the test, where it is and what it got.
    for needed in [
        "NEW  auth › rejects expired token",
        "src/auth/login.test.ts:58",
        "expected 401, received 200",
    ] {
        assert!(digest.contains(needed), "missing {needed:?}:\n{digest}");
    }
    let guard = digest
        .lines()
        .find(|l| l.starts_with("⚠ guard:"))
        .unwrap_or_else(|| panic!("no guard line:\n{digest}"));
    assert!(
        guard.contains("test file src/util/slug.test.ts was deleted"),
        "{guard}"
    );

    // The agent fixes it and the same push goes through.
    project.fx.apply_fix(true);
    let checking = Instant::now();
    let second = machine.agent_push(project.dir());
    let passed_in = checking.elapsed();
    assert_eq!(second, None, "the fixed push was blocked");
    assert_eq!(
        project.pushed(&machine),
        machine.git_ok(project.dir(), &["rev-parse", "HEAD"])
    );

    // 5. Removing preci puts the settings back byte for byte.
    machine.preci(&["remove", "claude"]);
    assert_eq!(
        fs::read(machine.settings()).expect("settings"),
        USER_SETTINGS.as_bytes()
    );
    assert!(
        !machine
            .root
            .path()
            .join("home/.claude/skills/preci/SKILL.md")
            .exists()
    );
    assert!(machine.claude_calls().contains("mcp remove preci"));
    assert_manifest_empty(&machine);

    eprintln!(
        "phase 1 exit timing: installed in {installed_in:?}, blocked push {blocked_in:?}, \
         fixed push {passed_in:?}, whole flow {:?}",
        total.elapsed()
    );
}

#[test]
fn remove_leaves_no_settings_file_where_there_was_none() {
    let (machine, _) = Machine::install();
    machine.add_claude();
    assert!(machine.settings().is_file());
    machine.preci(&["remove", "claude"]);
    assert!(!machine.settings().exists());
    assert_manifest_empty(&machine);
}

/// Pins today's behaviour (DECISIONS.md): a failure that already exists on base still blocks.
#[test]
#[ignore = "slow, needs node: cargo test -p preci-e2e -- --include-ignored"]
fn a_failure_already_on_base_is_labelled_and_still_blocks() {
    let (machine, _) = Machine::install();
    machine.add_claude();
    let project = Project::new(&machine, false);
    project.fx.apply_fix(true);

    let digest = machine
        .agent_push(project.dir())
        .expect("a red main still blocks the push");
    assert!(
        digest.contains("BASE-FAILING  billing › rounds cents"),
        "{digest}"
    );
    assert!(!digest.contains("NEW"), "{digest}");
    assert!(
        digest.starts_with("preci ✗ 1 of 2 checks failed"),
        "{digest}"
    );
    assert!(tokens(&digest) <= 400, "{digest}");
    assert_eq!(project.pushed(&machine), "");
}

/// The true default: no `.preci.yml` and nothing but `preci add claude`. The other scenarios
/// write `mode: block` themselves, which once hid that the defaults blocked nothing.
#[test]
#[ignore = "slow, needs node: cargo test -p preci-e2e -- --include-ignored"]
fn a_failing_push_is_blocked_with_no_config_at_all() {
    let (machine, _) = Machine::install();
    machine.add_claude();
    let project = Project::with_checks(&machine, true, None);
    assert!(!project.dir().join(".preci.yml").exists());

    let digest = machine
        .agent_push(project.dir())
        .expect("a failing test must block the push with the default settings");
    assert!(
        digest.contains("NEW  auth › rejects expired token"),
        "{digest}"
    );
    assert!(tokens(&digest) <= 400, "{digest}");
    assert_eq!(project.pushed(&machine), "", "a blocked push reached git");

    project.fx.apply_fix(true);
    assert_eq!(machine.agent_push(project.dir()), None);
    assert_eq!(
        project.pushed(&machine),
        machine.git_ok(project.dir(), &["rev-parse", "HEAD"])
    );
}
