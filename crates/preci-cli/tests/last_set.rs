//! While newer checks on the default branch wait for a person, the last set that a person approved
//! here, or the baseline, runs as a whole and decides about the push.
//!
//! `PRECI_TEST_APPROVE_CODE` stands in for the person. Only debug builds know it.
#![cfg(debug_assertions)]

mod failing_git;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use failing_git::FailingGit;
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
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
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
        self.hook_of(sub, "git push")
    }

    fn hook_of(&self, sub: &str, command: &str) -> Output {
        let payload = json!({
            "tool_name": "Bash", "tool_input": {"command": command},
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
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
    }

    /// Name and status of each check in the last run.
    fn last(&self) -> Vec<(String, Value)> {
        let out = self.agent(&["digest", "--json"]);
        let report: Value = preci_testkit::json_of(&out);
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

/// A check that passes, with a command of its own: nobody has approved it yet.
fn unseen(name: &str) -> String {
    check(name, 0, "").replace("\"--exit\"", &format!("\"--say\", \"{name}\", \"--exit\""))
}

/// The one line about what waits.
const NEWER: &str = "newer checks from origin/main wait";

impl World {
    /// The names of the checks of the last run.
    fn ran(&self) -> Vec<String> {
        self.last().into_iter().map(|(name, _)| name).collect()
    }

    fn tip(&self) -> String {
        self.rev("refs/remotes/origin/main")
    }

    fn rev(&self, name: &str) -> String {
        let out = sandboxed("git")
            .arg("-C")
            .arg(self.path())
            .args(["rev-parse", name])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn trust(&self) -> (PathBuf, Value) {
        let path = self._config.path().join("preci/trusted-commands.json");
        let text = std::fs::read(&path).unwrap();
        (path, serde_json::from_slice(&text).unwrap())
    }

    /// Change each recorded approval.
    fn edit_approvals(&self, edit: impl Fn(&mut Value)) {
        let (path, mut file) = self.trust();
        for sets in file["repos"].as_object_mut().unwrap().values_mut() {
            sets.as_object_mut().unwrap().values_mut().for_each(&edit);
        }
        std::fs::write(path, serde_json::to_vec(&file).unwrap()).unwrap();
    }

    #[track_caller]
    fn holds(&self) -> String {
        let out = self.hook("pre-tool-use");
        let said = text(&out);
        assert_eq!(out.status.code(), Some(2), "{said}");
        assert!(said.contains(APPROVE), "{said}");
        said
    }

    #[track_caller]
    fn goes(&self) -> String {
        let out = self.hook("pre-tool-use");
        let said = text(&out);
        assert_eq!(out.status.code(), Some(0), "{said}");
        said
    }
}

#[test]
fn the_last_approved_set_runs_as_a_whole_and_the_new_one_waits() {
    let w = World::new();
    // It would fail, so a push that goes ahead proves that it did not run.
    w.merged(&(check("lint", 0, "") + &check("new", 7, "")));
    let said = w.goes();
    let line = said
        .split("\\n")
        .find(|line| line.contains(NEWER))
        .unwrap_or_else(|| panic!("{said}"));
    assert!(line.contains("`new`") && line.contains(APPROVE), "{line}");
    assert_eq!(w.ran(), ["lint"]);
    assert!(w.logs_of("new").is_empty());

    let out = w.agent(&["run", "--agent"]);
    assert!(text(&out).contains(NEWER), "{}", text(&out));
    assert!(w.logs_of("new").is_empty());

    w.approve();
    let out = w.hook("pre-tool-use");
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(!text(&out).contains(NEWER), "{}", text(&out));
    assert_eq!(w.ran(), ["lint", "new"]);
}

#[test]
fn nothing_of_the_new_file_is_mixed_into_the_approved_set() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("unit", 1, "")));
    w.approve();
    // Main takes `unit` away and brings a new one. Until a person approves, `unit` still counts.
    w.merged(&(check("lint", 0, ", paths: [\"nothing/**\"]") + &unseen("new")));
    w.holds();
    assert_eq!(w.ran(), ["lint", "unit"]);
    let status = &w.last()[0].1;
    assert!(status == "passed" || status == "cached", "{status}");
}

#[test]
fn an_old_check_that_is_switched_off_or_renamed_still_holds() {
    for newer in [
        // Switched off, and a copy under a new name.
        "disabled:\n  - { check: unit, reason: moved }\n".to_string()
            + "checks:\n"
            + &check("lint", 0, "")
            + &unseen("tests"),
        // Renamed and reworded, while another check has the same command as the old one.
        "checks:\n".to_string()
            + &check("lint", 0, "")
            + &unseen("tests")
            + &check("other", 1, ", paths: [\"x/**\"]"),
    ] {
        let w = World::new();
        w.merged(&(check("lint", 0, "") + &check("unit", 1, "")));
        w.approve();
        w.merged_file(&format!("version: 1\n{newer}"));
        w.holds();
        assert!(w.ran().contains(&"unit".to_string()), "{newer}");
    }
}

#[test]
fn an_approval_that_this_preci_cannot_read_holds_the_push() {
    for edit in [
        |entry: &mut Value| entry["how"] = json!("a_newer_way"),
        |entry: &mut Value| entry["commands"] = json!([]),
    ] {
        let w = World::new();
        w.merged(&(check("lint", 0, "") + &check("new", 7, "")));
        w.goes();
        w.edit_approvals(edit);
        w.holds();
    }
}

#[test]
fn without_an_approved_set_nothing_runs() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("new", 7, "")));
    // As after a damaged file was replaced.
    std::fs::write(w.trust().0, r#"{"lost_entries":true,"repos":{}}"#).unwrap();
    w.holds();
    assert!(w.logs_of("new").is_empty());
}

#[test]
fn a_set_that_the_default_branch_no_longer_has_holds_the_push() {
    let w = World::new();
    // The default branch is rewritten: what was approved here was never part of it.
    w.git(&["checkout", "-q", "--orphan", "other"]);
    w.write(
        ".preci.yml",
        &format!("version: 1\nchecks:\n{}", unseen("new")),
    );
    w.git(&["add", "-A"]);
    w.git(&["commit", "-q", "-m", "rewritten"]);
    w.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    w.git(&["checkout", "-q", "-B", "work"]);
    w.write("work.txt", "again");
    w.git(&["add", "-A"]);
    w.git(&["commit", "-q", "-m", "work"]);
    w.holds();
}

#[test]
fn after_seven_days_the_push_holds_until_a_person_approved() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &unseen("new")));
    w.goes();
    let (path, mut file) = w.trust();
    for since in file["waiting_since"].as_object_mut().unwrap().values_mut() {
        *since = json!(since.as_i64().unwrap() - 7 * 24 * 60 * 60);
    }
    std::fs::write(path, serde_json::to_vec(&file).unwrap()).unwrap();
    w.holds();
    w.approve();
    w.goes();
}

#[test]
fn an_approval_given_on_an_older_commit_does_not_replace_a_newer_one() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &unseen("build")));
    let older = w.tip();
    w.merged(&(check("lint", 0, "") + &check("unit", 1, "")));
    let newer = w.tip();
    w.approve();
    // A person approves while the older commit is what this computer knows of the default branch.
    w.git(&["update-ref", "refs/remotes/origin/main", &older]);
    w.approve();
    w.git(&["update-ref", "refs/remotes/origin/main", &newer]);
    w.merged(&(check("lint", 0, "") + &unseen("build") + &unseen("tests")));
    w.holds();
    assert_eq!(w.ran(), ["lint", "unit"]);
}

#[test]
fn sets_from_two_lines_of_history_hold_the_push() {
    let w = World::new();
    let first = w.tip();
    w.merged(&(check("lint", 0, "") + &unseen("one")));
    let one = w.tip();
    w.approve();
    w.git(&["checkout", "-q", "-B", "side", &first]);
    w.write(
        ".preci.yml",
        &format!("version: 1\nchecks:\n{}", unseen("two")),
    );
    w.git(&["commit", "-q", "-am", "two"]);
    w.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let (path, before) = w.trust();
    w.approve();
    // An approval on the newest main drops the other line: put it back, as an older preci left it.
    let (_, mut file) = w.trust();
    for (key, sets) in before["repos"].as_object().unwrap() {
        for (hash, entry) in sets.as_object().unwrap() {
            file["repos"][key][hash] = entry.clone();
        }
    }
    std::fs::write(path, serde_json::to_vec(&file).unwrap()).unwrap();
    w.git(&["merge", "-q", "-s", "ours", "-m", "both", &one]);
    w.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    w.merged(&(check("lint", 0, "") + &unseen("three")));
    w.holds();
}

#[test]
fn a_run_of_the_approved_set_earns_no_mark() {
    let w = World::new();
    assert_eq!(w.agent(&["add", "signoff"]).status.code(), Some(0));
    w.merged(&(check("lint", 0, "") + &check("new", 7, "")));
    w.goes();
    for args in [&["signoff", "--post"][..], &["verify"]] {
        let out = w.agent(args);
        assert!(!out.status.success(), "{args:?}: {}", text(&out));
        assert!(text(&out).contains("approv"), "{args:?}: {}", text(&out));
    }
}

impl World {
    /// The commit that the approval of the set with this many commands names.
    fn commit_of_set(&self, commands: usize) -> String {
        let (_, file) = self.trust();
        let sets = file["repos"].as_object().unwrap().values();
        let mut entries = sets.flat_map(|sets| sets.as_object().unwrap().values());
        let entry = entries.find(|e| e["commands"].as_array().unwrap().len() == commands);
        entry.unwrap()["commit"].as_str().unwrap().to_string()
    }

    /// The checkout goes back to `commit`, with work of its own.
    fn work_on(&self, commit: &str) {
        self.git(&["checkout", "-q", "-B", "work", commit]);
        self.write("work.txt", "older");
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "older work"]);
    }

    fn set_waiting_since(&self, to: impl Fn(i64) -> i64) {
        let (path, mut file) = self.trust();
        for since in file["waiting_since"].as_object_mut().unwrap().values_mut() {
            *since = json!(to(since.as_i64().unwrap()));
        }
        std::fs::write(path, serde_json::to_vec(&file).unwrap()).unwrap();
    }
}

#[test]
fn a_set_without_checks_is_no_set() {
    let w = World {
        dir: tempfile::tempdir().unwrap(),
        _config: tempfile::tempdir().unwrap(),
    };
    w.git(&["init", "-q", "-b", "main"]);
    w.git(&["config", "core.autocrlf", "false"]);
    w.git(&["remote", "add", "origin", "https://github.com/acme/app"]);
    w.merged_file("version: 1\nguard: block\n");
    let start = w.tip();
    w.merged(&check("unit", 7, ""));
    w.work_on(&start);
    w.holds();
    w.holds();
}

#[test]
fn rules_that_counted_go_on_counting_while_a_new_check_waits() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("unit", 1, ", paths: [\"nothing/**\"]")));
    w.approve();
    // The same commands, and now `unit` is about every file.
    w.merged(&(check("lint", 0, "") + &check("unit", 1, "")));
    let out = w.hook("pre-tool-use");
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    w.merged(&(check("lint", 0, "") + &check("unit", 1, "") + &unseen("new")));
    w.holds();
    assert_eq!(w.ran(), ["lint", "unit"]);
}

#[test]
fn an_approval_moves_a_set_forward_also_when_its_entry_cannot_be_read() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("unit", 1, ", paths: [\"nothing/**\"]")));
    w.approve();
    w.edit_approvals(|entry| entry["how"] = json!("a_newer_way"));
    w.merged(&(check("lint", 0, "") + &check("unit", 1, "")));
    w.approve();
    assert_eq!(w.commit_of_set(2), w.tip());
}

#[test]
fn a_time_in_the_future_holds_the_push() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &unseen("new")));
    w.goes();
    w.set_waiting_since(|since| since + 400 * 24 * 60 * 60);
    w.holds();
}

#[test]
fn the_seven_days_start_again_after_nothing_waited() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &unseen("new")));
    w.goes();
    w.set_waiting_since(|since| since - 30 * 24 * 60 * 60);
    w.merged(&check("lint", 0, ""));
    w.goes();
    w.merged(&(check("lint", 0, "") + &unseen("other")));
    w.goes();
}

#[test]
fn an_approval_on_a_rewritten_default_branch_is_the_one_set() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &unseen("one")));
    w.approve();
    w.git(&["checkout", "-q", "--orphan", "other"]);
    w.write(
        ".preci.yml",
        &format!("version: 1\nchecks:\n{}", unseen("two")),
    );
    w.git(&["add", "-A"]);
    w.git(&["commit", "-q", "-m", "rewritten"]);
    w.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    w.git(&["checkout", "-q", "-B", "work"]);
    w.approve();
    w.merged(&(unseen("two") + &unseen("three")));
    w.goes();
    assert_eq!(w.ran(), ["two"]);
}

/// The first push outlasts the agent's patience and runs on. After the approval, its result is not
/// the answer for the next one: it ran the earlier set.
#[test]
fn a_run_of_the_earlier_set_is_not_taken_for_the_approved_one() {
    let w = World::new();
    let slow = check("lint", 0, "").replace("\"--exit\"", "\"--sleep-ms\", \"8000\", \"--exit\"");
    w.merged(&slow);
    w.approve();
    w.merged(&(slow.clone() + &check("new", 7, "")));
    let head = w.rev("HEAD");
    let push = || {
        let mut cmd = w.preci();
        cmd.args(["hook", "git", "pre-push", "origin", "x"])
            .env("CLAUDECODE", "1")
            .env("PRECI_AGENT_TIMEOUT", "4s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let refs = format!(
            "refs/heads/work {head} refs/heads/work {}\n",
            "0".repeat(40)
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(refs.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let out = push();
    assert!(
        text(&out).contains("goes on in the background"),
        "{}",
        text(&out)
    );
    w.agent(&["wait"]);
    w.approve();
    let out = push();
    // Either it says that the new check failed, or it runs on and holds the push.
    assert!(!out.status.success(), "{}", text(&out));
}

/// A world whose first and only approved set comes from this `.preci.yml`.
fn approved_from(yml: &str) -> World {
    let w = World {
        dir: tempfile::tempdir().unwrap(),
        _config: tempfile::tempdir().unwrap(),
    };
    w.git(&["init", "-q", "-b", "main"]);
    w.git(&["config", "core.autocrlf", "false"]);
    w.git(&["remote", "add", "origin", "https://github.com/acme/app"]);
    w.merged_file(yml);
    w.agent(&["run", "--agent"]);
    w
}

#[test]
fn a_set_that_runs_on_no_push_holds_the_push_while_newer_checks_wait() {
    let lint = check("lint", 7, "");
    let w = approved_from(&format!("version: 1\ntriggers: [pr]\nchecks:\n{lint}"));
    // Nothing on a push before and after: it goes as it would without anything waiting.
    w.merged_file(&format!(
        "version: 1\ntriggers: [pr]\nchecks:\n{lint}{}",
        unseen("first")
    ));
    w.goes();
    w.merged(&(lint.clone() + &unseen("new")));
    w.holds();
    let out = w.agent(&["hook", "git", "pre-push", "origin", "x"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains(APPROVE), "{}", text(&out));
}

#[test]
fn a_set_that_runs_on_no_pull_request_holds_one_while_newer_checks_wait() {
    let lint = check("lint", 0, "");
    let w = approved_from(&format!("version: 1\ntriggers: [push]\nchecks:\n{lint}"));
    let pr = || w.hook_of("pre-tool-use", "gh pr create --fill");
    // Nothing on a pull request before and after: it goes as it would without anything waiting.
    w.merged_file(&format!(
        "version: 1\ntriggers: [push]\nchecks:\n{lint}{}",
        unseen("first")
    ));
    let out = pr();
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    w.merged(&(lint.clone() + &unseen("new")));
    let out = pr();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains(APPROVE), "{}", text(&out));
    w.goes();
}

#[test]
fn a_file_that_cannot_be_read_names_no_approved_set() {
    let w = World::new();
    w.merged_file("version: 1\nchecks: [\n");
    // The branch repairs it with what is approved already.
    let lint = check("lint", 0, "");
    let yml = |more: &str| format!("version: 1\nguard: warn\nchecks:\n{lint}{more}");
    w.merged_on_the_branch(&yml(""));
    w.goes();
    // The newest file waits, and the set from before the mistake stands in.
    w.merged_file(&yml(&unseen("new")));
    w.goes();
    assert_eq!(w.ran(), ["lint"]);
}

#[test]
fn a_run_that_began_before_an_approval_is_not_left_for_gits_hook() {
    let w = World::new();
    let (started, go) = (
        w._config.path().join("started"),
        w._config.path().join("go"),
    );
    let arg = |path: &Path| serde_json::to_string(&path.to_string_lossy()).unwrap();
    let held = check("lint", 1, "").replace(
        "\"--exit\"",
        &format!(
            "\"--touch-file\", {}, \"--wait-for-file\", {}, \"--exit\"",
            arg(&started),
            arg(&go)
        ),
    );
    let yml = |more: &str| format!("version: 1\nmode: warn\nchecks:\n{held}{more}");
    w.merged_file(&yml(""));
    w.approve();
    w.merged_file(&yml(&unseen("new")));
    std::thread::scope(|scope| {
        let first = scope.spawn(|| w.goes());
        while !started.exists() {
            assert!(!first.is_finished(), "{}", first.join().unwrap());
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        w.approve();
        std::fs::write(&go, "").unwrap();
        first.join().unwrap();
    });
    let out = w.agent(&["hook", "git", "pre-push", "origin", "x"]);
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    assert_eq!(w.ran(), ["lint", "new"], "{}", text(&out));
}

impl World {
    /// This `.preci.yml` on the branch only.
    fn merged_on_the_branch(&self, yml: &str) {
        self.write(".preci.yml", yml);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "repair"]);
    }
}

/// The approved set fails here and newer checks wait, while the branch's own file would pass. An
/// error of git must not read as "nothing waits", so both hooks hold the push whichever call fails.
#[test]
fn no_git_call_that_fails_lets_a_push_go_while_newer_checks_wait() {
    let w = World::new();
    w.merged(&(check("lint", 0, "") + &check("unit", 1, "")));
    w.approve();
    w.merged(&(check("lint", 0, "") + &unseen("new")));
    w.write(
        ".preci.yml",
        &format!("version: 1\nchecks:\n{}", check("lint", 0, "")),
    );
    w.git(&["commit", "-q", "-a", "-m", "fewer checks here"]);
    w.holds();
    assert_eq!(w.ran(), ["lint", "unit"]);
    let head = w.rev("HEAD");
    let refs = format!(
        "refs/heads/work {head} refs/heads/work {}\n",
        "0".repeat(40)
    );
    for hook in [["claude", "pre-tool-use"], ["git", "pre-push"]] {
        let push = |git: &FailingGit| {
            let mut cmd = w.preci();
            git.put_on_path(&mut cmd);
            let input = match hook[0] {
                "git" => refs.clone(),
                _ => json!({
                    "tool_name": "Bash", "tool_input": {"command": "git push"},
                    "cwd": w.path().to_string_lossy(),
                })
                .to_string(),
            };
            let mut child = cmd
                .args(["hook"])
                .args(hook)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut pipe = child.stdin.take().unwrap();
            pipe.write_all(input.as_bytes()).unwrap();
            drop(pipe);
            child.wait_with_output().unwrap()
        };
        let clean = FailingGit::new(0, (0, ""));
        let out = push(&clean);
        assert!(!out.status.success(), "{hook:?}: {}", text(&out));
        let mut kinds = std::collections::BTreeSet::new();
        let mut wrong = Vec::new();
        // Up to the change that is pushed: what follows is the run of the approved set, which the
        // sweeps in `verify.rs` cover, and each of its calls takes a whole run.
        let calls = clean.questions().into_iter().enumerate();
        for (at, question) in calls.take_while(|(_, q)| q[0] != "diff-tree") {
            // Where the push goes, which is asked after the run.
            if question[0] == "remote" || question.get(1).is_some_and(|a| a.starts_with("--get")) {
                continue;
            }
            // Without the ids and names in it: the first call of each kind.
            let words = question
                .iter()
                .filter(|a| !a.contains(['/', '.']) && a.len() < 40);
            if !kinds.insert(words.take(4).cloned().collect::<Vec<_>>()) {
                continue;
            }
            let out = push(&FailingGit::new(at + 1, (128, "fatal: unable to read")));
            if out.status.success() {
                wrong.push(format!("`git {}`: {}", question.join(" "), text(&out)));
            }
        }
        assert!(kinds.len() > 8, "{hook:?}: only {kinds:?}");
        assert!(wrong.is_empty(), "{hook:?}: {wrong:#?}");
    }
}
