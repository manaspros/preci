//! A new check on the default branch waits for a person's approval. Until then it does not run, and
//! the others go on.
//!
//! `PRECI_TEST_APPROVE_CODE` stands in for the person. Only debug builds know it.
#![cfg(debug_assertions)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use preci_testkit::{fake_tool_path, preci_command, sandboxed};
use serde_json::{Value, json};
use tempfile::TempDir;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

/// Ends the message, so that nobody has to look for it.
const APPROVE: &str = "preci approve policy";

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// `  <name>: { run: [fake-tool, --exit, <code>]<more> }`
fn check(name: &str, exit: i32, more: &str) -> String {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    let tool = serde_json::to_string(&tool).unwrap();
    format!("  {name}: {{ run: [{tool}, \"--exit\", \"{exit}\"]{more} }}\n")
}

/// The same command from everybody's `.preci.yml` on `origin/main`, and work on a branch of it.
struct World {
    dir: TempDir,
    _config: TempDir,
}

impl World {
    /// `lint` is what a run has already seen here, so its command counts as approved.
    fn new() -> World {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
            _config: tempfile::tempdir().unwrap(),
        };
        w.git(&["init", "-q", "-b", "main"]);
        w.git(&["config", "core.autocrlf", "false"]);
        w.git(&["remote", "add", "origin", "https://github.com/acme/app"]);
        w.merged(&check("lint", 0, ""));
        let out = w.agent(&["run", "--agent"]);
        assert!(out.status.success(), "{}", text(&out));
        w
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, args: &[&str]) {
        let out = sandboxed("git")
            .arg("-C")
            .arg(self.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out));
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path().join(name), text).unwrap();
    }

    /// `.preci.yml` with these checks came to the default branch, and this branch started from it.
    fn merged(&self, checks: &str) {
        self.merged_file(&format!("version: 1\nchecks:\n{checks}"));
    }

    fn merged_file(&self, yml: &str) {
        self.git(&["checkout", "-q", "-B", "main"]);
        self.write(".preci.yml", yml);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "checks"]);
        self.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        self.git(&["checkout", "-q", "-B", "work"]);
        self.write("work.txt", yml);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "work"]);
    }

    fn head(&self, branch: &str) -> String {
        let out = sandboxed("git")
            .arg("-C")
            .arg(self.path())
            .args(["rev-parse", branch])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn preci(&self) -> Command {
        let mut cmd = preci_command();
        cmd.current_dir(self.path())
            .env("PRECI_CONFIG_DIR", self._config.path());
        for name in AGENT_ENV {
            cmd.env_remove(name);
        }
        cmd.env_remove("PRECI_TEST_APPROVE_CODE");
        cmd
    }

    fn agent(&self, args: &[&str]) -> Output {
        self.preci().args(args).output().unwrap()
    }

    fn hook(&self, sub: &str) -> Output {
        let payload = json!({
            "tool_name": "Bash", "tool_input": {"command": "git push"},
            "cwd": self.path().to_string_lossy(),
        });
        let mut child = self
            .preci()
            .args(["hook", "claude", sub])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(payload.to_string().as_bytes()).unwrap();
        drop(pipe);
        child.wait_with_output().unwrap()
    }

    fn approve(&self) {
        let mut cmd = self.preci();
        cmd.args(["approve", "policy"])
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern");
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
    }

    /// Name and status of each check in the last run.
    fn last(&self) -> Vec<(String, Value)> {
        let out = self.agent(&["digest", "--json"]);
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let checks = report["checks"].as_array().unwrap().iter();
        checks
            .map(|c| (c["name"].as_str().unwrap().to_string(), c["status"].clone()))
            .collect()
    }

    fn logs_of(&self, check: &str) -> Vec<PathBuf> {
        let runs = std::fs::read_dir(self.path().join(".git/preci/runs")).unwrap();
        runs.flatten()
            .map(|run| run.path().join(format!("{check}.log")))
            .filter(|log| log.exists())
            .collect()
    }
}

fn waits() -> Value {
    json!({"skipped": "not_approved"})
}

#[test]
fn the_approved_checks_run_the_new_one_waits_and_the_push_goes_ahead() {
    let w = World::new();
    // It would fail, so a push that goes ahead proves that it did not run.
    w.merged(&(check("lint", 0, "") + &check("new", 7, "")));
    let out = w.hook("pre-tool-use");
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(!said.contains("internal error"), "{said}");
    let line = said
        .split("\\n")
        .find(|line| line.contains(APPROVE))
        .unwrap_or_else(|| panic!("{said}"));
    assert!(line.contains("not run") && line.contains("new"), "{line}");
    assert!(!said.contains('✓'), "never green: {said}");
    let last = w.last();
    assert_eq!(last[1], ("new".to_string(), waits()));
    assert!(last[0].1 == "passed" || last[0].1 == "cached", "{last:?}");
    assert!(w.logs_of("new").is_empty());

    // The same for a run by hand, whose exit code is no pass.
    let out = w.agent(&["run", "--agent"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains(APPROVE), "{}", text(&out));
    assert!(w.logs_of("new").is_empty());

    // Whoever is asked to approve reads where the command comes from.
    let from = "`.preci.yml` on the default branch";
    for args in [&["run", "--agent"][..], &["status"], &["explain", "new"]] {
        let said = text(&w.agent(args));
        assert!(said.contains(from), "preci {args:?} says no source: {said}");
    }

    // Nor does the agent get asked for another run that can't change it.
    let out = w.hook("stop");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    w.approve();
    let out = w.hook("pre-tool-use");
    assert_eq!(out.status.code(), Some(2), "it runs now: {}", text(&out));
}

#[test]
fn a_failure_of_an_approved_check_still_holds_the_push() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("unit", 1, "")));
    w.approve();
    w.merged(&(check("lint", 0, "") + &check("unit", 1, "") + &check("new", 7, "")));
    let out = w.hook("pre-tool-use");
    let said = text(&out);
    assert_eq!(out.status.code(), Some(2), "{said}");
    assert!(said.contains(APPROVE), "{said}");
    assert!(w.logs_of("new").is_empty());
}

/// Without what the new one makes, it would fail for no reason of the change.
#[test]
fn a_check_that_needs_the_new_one_waits_as_well() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("unit", 0, "")));
    w.approve();
    w.merged(
        &(check("lint", 0, "") + &check("unit", 0, ", depends_on: [new]") + &check("new", 7, "")),
    );
    // `unit` was approved and only needs something new: that holds the push.
    held_for(&w, "unit");
    let last = w.last();
    assert_eq!(last[1], ("unit".to_string(), waits()));
    assert_eq!(last[2], ("new".to_string(), waits()));
}

/// A person approves commands together, so only those of one approval run together.
#[test]
fn commands_from_two_approvals_do_not_add_up() {
    let w = World::new();
    w.merged(&(check("a", 11, "") + &check("b", 12, "")));
    w.approve();
    w.merged(&(check("lint", 0, "") + &check("a", 11, "") + &check("b", 12, "")));
    let out = w.agent(&["run", "--agent"]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out));
    let last = w.last();
    assert_eq!(last[0], ("lint".to_string(), waits()));
    // `lint` was approved: it waits, and that holds the push.
    held_for(&w, "lint");
    assert_eq!(last[1].1, "failed");
    assert_eq!(last[2].1, "failed");
}

/// The push is held, and the agent reads what for and what a person does about it.
#[track_caller]
fn held_for(w: &World, check: &str) {
    let out = w.hook("pre-tool-use");
    let said = text(&out);
    assert_eq!(out.status.code(), Some(2), "{said}");
    let line = format!("The push is held until a person approves what waits for `{check}`");
    assert!(said.contains(&line), "{said}");
    assert!(said.contains(APPROVE), "{said}");
    assert!(w.logs_of(check).is_empty() || w.last().iter().any(|c| c.0 == check && c.1 == waits()));
}

/// A command of `unit`'s own: with the same as `lint`'s, there would be nothing to approve.
const OWN: &str = ", env: { OF: unit }";

/// `lint` and `unit` have both been approved. `unit` fails once it is reworded.
fn approved_two() -> (World, String) {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("unit", 0, OWN)));
    w.approve();
    let reworded = check("lint", 0, "") + &check("unit", 7, OWN);
    (w, reworded)
}

/// Before the first push the base is the local branch, and so `HEAD` itself. Nothing says that
/// anybody else has seen it.
#[test]
fn a_reworded_check_without_a_remote_branch_is_held() {
    let (w, reworded) = approved_two();
    w.git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    w.git(&["checkout", "-q", "main"]);
    w.write(".preci.yml", &format!("version: 1\nchecks:\n{reworded}"));
    w.git(&["commit", "-q", "-am", "reworded"]);
    held_for(&w, "unit");
    let out = w.hook("pre-tool-use");
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
}

/// Nor is a check new only because no remote has the base.
#[test]
fn without_a_remote_branch_no_check_is_proven_new() {
    let w = World::new();
    w.git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    w.git(&["checkout", "-q", "main"]);
    let yml = check("lint", 0, "") + &check("new", 7, "");
    w.write(".preci.yml", &format!("version: 1\nchecks:\n{yml}"));
    w.git(&["commit", "-q", "-am", "new"]);
    held_for(&w, "new");
}

#[test]
fn a_reworded_check_on_the_default_branch_is_held() {
    let (w, reworded) = approved_two();
    w.merged(&reworded);
    held_for(&w, "unit");
}

/// A branch chooses its base: an older commit has a wording that nobody approved here.
#[test]
fn an_older_base_with_a_wording_never_approved_is_held() {
    let w = World::new();
    let lint = check("lint", 0, "");
    w.merged(&(lint.clone() + &check("unit", 7, OWN)));
    let older = w.head("main");
    w.merged(&(lint + &check("unit", 0, OWN)));
    w.approve();
    w.git(&["checkout", "-q", "-B", "old-work", &older]);
    w.write("work.txt", "old\n");
    w.git(&["commit", "-q", "-am", "old work"]);
    held_for(&w, "unit");
}

/// An approved check that now needs something new waits, and it is not new.
#[test]
fn an_approved_check_that_needs_a_new_one_is_held() {
    let (w, _) = approved_two();
    let unit = check("unit", 0, &format!("{OWN}, depends_on: [new]"));
    w.merged(&(check("lint", 0, "") + &unit + &check("new", 7, "")));
    held_for(&w, "unit");
}

#[test]
fn a_check_renamed_together_with_its_command_is_held() {
    let (w, _) = approved_two();
    w.merged(&(check("lint", 0, "") + &check("tests", 7, "")));
    held_for(&w, "tests");
}

/// An approval from before preci noted the names can't say that a check is new.
#[test]
fn an_approval_without_names_proves_no_check_new() {
    let (w, _) = approved_two();
    let file = w._config.path().join("preci/trusted-commands.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    for sets in saved["repos"].as_object_mut().unwrap().values_mut() {
        for set in sets.as_object_mut().unwrap().values_mut() {
            set.as_object_mut().unwrap().remove("checks");
        }
    }
    std::fs::write(&file, saved.to_string()).unwrap();
    let all = check("lint", 0, "") + &check("unit", 0, OWN) + &check("new", 7, "");
    w.merged(&all);
    held_for(&w, "new");
}

/// A check for another system can't run, so nothing would be checked.
#[test]
fn a_push_that_no_check_can_run_for_is_held() {
    let other = if cfg!(target_os = "linux") {
        "windows"
    } else {
        "linux"
    };
    let w = World::new();
    let lint = check("lint", 0, &format!(", os: [{other}]"));
    w.merged(&(lint + &check("new", 7, "")));
    held_for(&w, "new");
}

/// One that the changed files don't need is no reason to hold: the line says what was not checked.
#[test]
fn a_new_check_beside_one_that_is_not_needed_does_not_hold() {
    let w = World::new();
    let lint = check("lint", 0, ", paths: [\"nowhere/**\"]");
    w.merged(&(lint + &check("new", 7, "")));
    let out = w.hook("pre-tool-use");
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(
        said.contains("not run, a person has to approve it first: new"),
        "{said}"
    );
}

/// A check that came with an approved command was never asked about, and its name counts too.
#[test]
fn a_check_that_ran_with_an_approved_command_is_not_new_later() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("again", 0, "")));
    let out = w.agent(&["run", "--agent"]);
    assert!(out.status.success(), "{}", text(&out));
    w.merged(&(check("lint", 0, "") + &check("again", 7, "")));
    held_for(&w, "again");
}

/// Commands of two approvals don't run together, and what has to wait for that was approved.
#[test]
fn an_approved_check_waiting_for_the_other_approval_is_held() {
    let w = World::new();
    let others = check("a", 0, ", env: { OF: a }") + &check("b", 0, ", env: { OF: b }");
    w.merged(&others);
    w.approve();
    w.merged(&(check("lint", 0, "") + &others));
    held_for(&w, "lint");
}

/// The other checks may need it, so none of them can say anything without it.
#[test]
fn a_new_setup_command_stops_everything_as_before() {
    let w = World::new();
    w.merged_file(&format!(
        "version: 1\nsetup: [[npm, ci]]\nchecks:\n{}",
        check("lint", 0, "")
    ));
    let before = w.logs_of("lint").len();
    for out in [w.hook("pre-tool-use"), w.agent(&["run", "--agent"])] {
        let said = text(&out);
        assert_eq!(out.status.code(), Some(2), "{said}");
        assert!(said.contains("npm ci") && said.contains(APPROVE), "{said}");
    }
    assert_eq!(w.logs_of("lint").len(), before);
}

/// While something waits, an edit here is no way around it.
#[test]
fn an_edit_of_the_new_check_does_not_run_it() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("new", 7, "")));
    w.write(
        ".preci.yml",
        &format!(
            "version: 1\nchecks:\n{}{}",
            check("lint", 0, ""),
            check("new", 8, "")
        ),
    );
    let out = w.agent(&["run", "--agent"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(w.logs_of("new").is_empty());
}

#[test]
fn status_shows_what_waits() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("new", 7, "")));
    let said = text(&w.agent(&["status"]));
    let line = said.lines().find(|l| l.contains("approval"));
    let line = line.unwrap_or_else(|| panic!("{said}"));
    assert!(line.contains("`new`"), "{line}");
    assert!(said.contains(APPROVE), "{said}");
    let json: Value = serde_json::from_slice(&w.agent(&["status", "--json"]).stdout).unwrap();
    assert_eq!(json["checks_waiting"], json!(["new"]), "{json}");
}

/// An approved fix goes on, and one that nobody has seen doesn't.
#[test]
fn only_approved_fixes_run_while_something_waits() {
    let w = World::new();
    let on = w.agent(&["add", "fix"]);
    assert!(on.status.success(), "{}", text(&on));
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    let fix = |file: &str| format!(", fix: [\"{tool}\", \"--touch-file\", {file}]");
    w.merged(&(check("lint", 0, "") + &check("fmt", 1, &fix("fixed.txt"))));
    w.approve();
    w.merged(
        &(check("lint", 0, "")
            + &check("fmt", 1, &fix("fixed.txt"))
            + &check("new", 3, &fix("other.txt"))),
    );
    let said = text(&w.agent(&["fix", "new"]));
    assert!(said.contains(APPROVE), "{said}");
    assert!(!w.path().join("other.txt").exists());
    let said = text(&w.agent(&["fix", "fmt"]));
    assert!(!said.contains(APPROVE), "{said}");
    assert!(w.path().join("fixed.txt").exists(), "{said}");
}
