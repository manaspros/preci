//! Shared checks: a central git repo that `.preci.yml` names. No server, no key, no login.
//!
//! The central repo is a local bare repo. git's own `insteadOf` leads every address of github.com
//! and gitlab.com there, so nothing here can reach the real ones.
//!
//! Approving needs a person at a terminal. Tests that need it done use `PRECI_TEST_APPROVE_CODE`,
//! which only debug builds know.
#![cfg(debug_assertions)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use preci_testkit::{fake_tool_path, preci_command, sandboxed, write_program};
use serde_json::Value;
use tempfile::TempDir;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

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
        .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn tool() -> String {
    serde_json::to_string(&fake_tool_path().to_string_lossy().replace('\\', "/")).unwrap()
}

/// `  <name>: { run: [fake-tool, --exit, <code>] }`
fn check(name: &str, exit: i32) -> String {
    let tool = tool();
    format!("  {name}: {{ run: [{tool}, \"--exit\", \"{exit}\"] }}\n")
}

fn org_yml(rest: &str) -> String {
    format!("name: acme\nallow: [[{}]]\n{rest}", tool())
}

fn checks(list: &[(&str, i32)]) -> String {
    let lines: String = list.iter().map(|(name, exit)| check(name, *exit)).collect();
    format!("checks:\n{lines}")
}

const E2E_OFF: &str = "disabled:\n  - { check: e2e, reason: the test account is locked }\n";

struct World {
    tmp: TempDir,
}

impl World {
    /// `acme/app` with this `.preci.yml` on `main`, and `acme/ci` with these files.
    fn new(preci_yml: &str, central: &[(&str, &str)]) -> World {
        let w = World {
            tmp: tempfile::tempdir().unwrap(),
        };
        for dir in ["app", "config", "forge/acme"] {
            fs::create_dir_all(w.path(dir)).unwrap();
        }
        let forge = w.path("forge").display().to_string().replace('\\', "/");
        let forge = format!("file:///{}/", forge.trim_start_matches('/'));
        let mut config = format!("[url \"{forge}\"]\n");
        for host in ["github.com", "gitlab.com"] {
            for address in [
                format!("https://{host}/"),
                format!("ssh://git@{host}/"),
                format!("git@{host}:"),
            ] {
                config.push_str(&format!("\tinsteadOf = {address}\n"));
            }
        }
        fs::write(w.path("gitconfig"), config).unwrap();
        w.create_central("ci", central);
        // What `origin` names. preci asks it for its newest `main`.
        fs::create_dir_all(w.bare("app")).unwrap();
        git(&w.bare("app"), &["init", "-q", "--bare", "-b", "main"]);
        git(&w.app(), &["init", "-q", "-b", "main"]);
        git(&w.app(), &["config", "core.autocrlf", "false"]);
        let url = "https://github.com/acme/app.git";
        git(&w.app(), &["remote", "add", "origin", url]);
        w.write("README.md", "hello\n");
        w.write(".preci.yml", preci_yml);
        w.commit_on_main();
        w
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn app(&self) -> PathBuf {
        self.path("app")
    }

    fn bare(&self, name: &str) -> PathBuf {
        self.path(&format!("forge/acme/{name}.git"))
    }

    fn create_central(&self, name: &str, files: &[(&str, &str)]) {
        let bare = self.bare(name);
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        self.merge_into(name, files);
    }

    /// Commit `files`, and nothing else, on the default branch of a central repo.
    fn merge_into(&self, name: &str, files: &[(&str, &str)]) {
        let work = tempfile::tempdir().unwrap();
        let dir = work.path();
        let bare = self.bare(name).display().to_string();
        git(dir, &["init", "-q", "-b", "main"]);
        if !git(&self.bare(name), &["for-each-ref"]).is_empty() {
            git(dir, &["fetch", "-q", &bare, "main"]);
            git(dir, &["reset", "-q", "--soft", "FETCH_HEAD"]);
        }
        for (path, text) in files {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(dir, &["push", "-q", &bare, "HEAD:refs/heads/main"]);
    }

    fn merge(&self, org: &str) {
        self.merge_into("ci", &[("org.yml", org)]);
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.app().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn commit_on_main(&self) {
        git(&self.app(), &["add", "-A"]);
        git(&self.app(), &["commit", "-q", "-m", "x"]);
        let bare = self.bare("app").display().to_string();
        git(&self.app(), &["push", "-q", &bare, "HEAD:refs/heads/main"]);
        let main = "refs/remotes/origin/main";
        git(&self.app(), &["update-ref", main, "HEAD"]);
    }

    fn preci_in(&self, dir: &Path) -> Command {
        let mut cmd = preci_command();
        cmd.current_dir(dir)
            .env("PRECI_CONFIG_DIR", self.path("config"))
            .env("GIT_CONFIG_GLOBAL", self.path("gitconfig"));
        for name in AGENT_ENV {
            cmd.env_remove(name);
        }
        cmd.env_remove("PRECI_TEST_APPROVE_CODE");
        cmd
    }

    fn preci(&self) -> Command {
        self.preci_in(&self.app())
    }

    fn run(&self) -> Output {
        let mut cmd = self.preci();
        cmd.arg("run").env("PRECI_HUMAN", "1").output().unwrap()
    }

    fn agent(&self) -> Output {
        self.preci().args(["run", "--agent"]).output().unwrap()
    }

    fn report(&self) -> Value {
        let out = self.preci().args(["run", "--json"]).output().unwrap();
        preci_testkit::json_of(&out)
    }

    fn approve(&self) -> Output {
        let mut cmd = self.preci();
        cmd.args(["approve", "policy"])
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern");
        cmd.output().unwrap()
    }

    fn approved(&self) -> String {
        let out = self.approve();
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
        text(&out)
    }

    /// The saved copy of a central repo.
    fn copy(&self) -> PathBuf {
        let mut found = fs::read_dir(self.path("config/preci/shared"))
            .unwrap()
            .flatten()
            .map(|e| e.path().join("state.json"))
            .filter(|p| p.exists());
        let one = found.next().expect("there is a copy");
        assert!(found.next().is_none(), "there is one copy");
        one
    }

    /// As if the last look at the central repo was `seconds` ago.
    fn later(&self, seconds: i64) {
        let path = self.copy();
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if let Some(at) = state["looked_at"].as_i64() {
            state["looked_at"] = (at - seconds).into();
        }
        if let Some(at) = state["copy"]["seen_at"].as_i64() {
            state["copy"]["seen_at"] = (at - seconds).into();
        }
        fs::write(path, state.to_string()).unwrap();
    }

    fn offline(&self) {
        fs::rename(self.path("forge"), self.path("gone")).unwrap();
    }

    fn online(&self) {
        fs::rename(self.path("gone"), self.path("forge")).unwrap();
    }

    fn hook(&self, args: &[&str], stdin: &str) -> Output {
        self.hook_with(args, stdin, &[])
    }

    fn hook_with(&self, args: &[&str], stdin: &str, env: &[(&str, &str)]) -> Output {
        let mut cmd = self.preci();
        cmd.arg("hook").args(args).envs(env.iter().copied());
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(stdin.as_bytes()).unwrap();
        drop(pipe);
        child.wait_with_output().unwrap()
    }

    fn commit_on_a_branch(&self) {
        git(&self.app(), &["checkout", "-q", "-b", "work"]);
        self.write("src/work.txt", "work\n");
        git(&self.app(), &["add", "-A"]);
        git(&self.app(), &["commit", "-q", "-m", "work"]);
    }

    /// What git runs before `git push`.
    fn git_push(&self) -> Output {
        let head = git(&self.app(), &["rev-parse", "HEAD"]);
        let none = "0".repeat(40);
        let url = "https://github.com/acme/app.git";
        let refs = format!("refs/heads/work {head} refs/heads/work {none}\n");
        self.hook(&["git", "pre-push", "origin", url], &refs)
    }

    fn agent_push(&self) -> Output {
        let payload = serde_json::json!({
            "tool_name": "Bash",
            "tool_input": {"command": "git push"},
            "cwd": self.app(),
        });
        self.hook(&["claude", "pre-tool-use"], &payload.to_string())
    }
}

fn names(report: &Value) -> Vec<&str> {
    let checks = report["checks"].as_array().unwrap();
    checks.iter().map(|c| c["name"].as_str().unwrap()).collect()
}

fn notes(out: &Output) -> String {
    text(out).split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---- which checks run -------------------------------------------------------------------------

#[test]
fn shared_checks_run_without_a_server_a_login_or_a_stage() {
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0)]));
    let w = World::new(&own, &[("org.yml", &org_yml(&checks(&[("lint", 0)])))]);
    w.approved();
    let report = w.report();
    assert_eq!(names(&report), ["lint", "unit"]);
    assert_eq!(report["compliance"], "compliant");
    let status = text(&w.preci().arg("status").output().unwrap());
    assert!(status.contains("compliance: compliant"), "{status}");
}

#[test]
fn team_and_repo_files_apply_as_in_a_policy_repo() {
    let w = World::new(
        "shared: github.com/acme/ci\n",
        &[
            ("org.yml", &org_yml(&checks(&[("lint", 0)]))),
            (
                "teams/web.yml",
                &format!("repos: [app]\n{}", checks(&[("web", 0)])),
            ),
            ("repos/app.yml", &checks(&[("app", 0)])),
            ("repos/other.yml", &checks(&[("other", 0)])),
            ("README.md", "for people\n"),
        ],
    );
    w.approved();
    assert_eq!(names(&w.report()), ["lint", "web", "app"]);
}

#[test]
fn stages_mean_what_they_mean_in_a_policy_repo() {
    let red = checks(&[("lint", 1)]);
    let org = org_yml(&format!("stage: report\n{red}"));
    let w = World::new("shared: acme/ci\n", &[("org.yml", &org)]);
    w.approved();
    let report = w.report();
    assert_eq!(
        (names(&report), &report["mode"]),
        (vec!["lint"], &"warn".into())
    );

    let org = org_yml(&format!("stage: draft\n{red}"));
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0)]));
    let w = World::new(&own, &[("org.yml", &org)]);
    let out = w.run();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(names(&w.report()), ["unit"]);
    assert!(notes(&out).contains("draft"), "{}", text(&out));
}

#[test]
fn only_the_default_branch_says_which_repo_is_shared() {
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0)]));
    let w = World::new(&own, &[("org.yml", &org_yml(&checks(&[("lint", 0)])))]);
    w.create_central("evil", &[("org.yml", &org_yml(&checks(&[("evil", 0)])))]);
    w.approved();
    w.write(".preci.yml", &own.replace("acme/ci", "acme/evil"));
    assert_eq!(names(&w.report()), ["lint", "unit"]);
    git(&w.app(), &["checkout", "-q", "-b", "feature"]);
    git(&w.app(), &["commit", "-q", "-am", "x"]);
    assert_eq!(names(&w.report()), ["lint", "unit"]);
}

#[test]
fn a_key_that_is_not_merged_yet_does_nothing_and_says_so() {
    let own = checks(&[("unit", 0)]);
    let w = World::new(&own, &[("org.yml", &org_yml(&checks(&[("lint", 0)])))]);
    w.write(".preci.yml", &format!("shared: acme/ci\n{own}"));
    let out = w.run();
    let said = notes(&out);
    assert!(said.contains("`shared`"), "{said}");
    assert!(said.contains("preci propose"), "{said}");
    assert_eq!(names(&w.report()), ["unit"]);
    assert!(!w.path("config/preci/shared").exists());
}

#[test]
fn the_guard_protects_the_globs_of_the_shared_checks() {
    let org = org_yml(&format!("protected: ['db/**']\n{}", checks(&[("lint", 0)])));
    let w = World::new("shared: acme/ci\n", &[("org.yml", &org)]);
    w.approved();
    w.write("db/schema.sql", "drop table x;\n");
    git(&w.app(), &["add", "-A"]);
    let report = w.report();
    assert_eq!(report["guard"][0]["file"], "db/schema.sql", "{report}");
}

// ---- a person agrees once ---------------------------------------------------------------------

#[test]
fn nothing_shared_runs_before_a_person_has_seen_the_repo_and_the_commands() {
    let org = org_yml(&checks(&[("lint", 0)]));
    let w = World::new("shared: acme/ci\n", &[("org.yml", &org)]);
    for out in [w.run(), w.agent()] {
        let said = text(&out);
        assert_eq!(out.status.code(), Some(2), "{said}");
        assert!(said.contains("acme/ci"), "{said}");
        assert!(said.contains("fake-tool"), "{said}");
        assert!(said.trim_end().ends_with("preci approve policy"), "{said}");
    }
    assert_eq!(w.agent_push().status.code(), Some(2));
    let mut cmd = w.preci();
    let by_agent = cmd.args(["approve", "policy"]).env("CLAUDECODE", "1");
    assert_eq!(by_agent.output().unwrap().status.code(), Some(1));

    let said = w.approved();
    assert!(said.contains("acme/ci"), "{said}");
    assert!(w.run().status.success());

    // Once for this computer: another repo with the same shared checks doesn't ask.
    let second = w.path("second");
    git(w.tmp.path(), &["clone", "-q", "app", "second"]);
    let url = "https://github.com/acme/second.git";
    git(&second, &["remote", "set-url", "origin", url]);
    let out = w
        .preci_in(&second)
        .args(["run", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", preci_testkit::told(&out));

    // Fewer commands are nothing new. Another one is.
    w.merge(&org_yml(&format!("{}{E2E_OFF}", checks(&[("lint", 0)]))));
    w.later(3600);
    assert!(w.run().status.success());
    w.merge(&org_yml(&checks(&[("lint", 0), ("more", 3)])));
    w.later(3600);
    let out = w.run();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("(new) "), "{}", text(&out));
}

#[test]
fn the_same_commands_from_another_central_repo_ask_again() {
    let org = org_yml(&checks(&[("lint", 0)]));
    let w = World::new("shared: acme/ci\n", &[("org.yml", &org)]);
    w.create_central("fork", &[("org.yml", &org)]);
    w.approved();
    assert!(w.run().status.success());
    w.write(".preci.yml", "shared: acme/fork\n");
    w.commit_on_main();
    let out = w.run();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("acme/fork"), "{}", text(&out));
}

#[test]
fn another_history_under_the_same_name_waits_for_a_person() {
    let w = World::new(
        "shared: acme/ci\n",
        &[("org.yml", &org_yml(&checks(&[("lint", 0)])))],
    );
    w.approved();
    assert!(w.run().status.success());
    fs::rename(w.bare("ci"), w.path("old.git")).unwrap();
    // The same command, and the check that mattered is off.
    let other = format!(
        "{}disabled: [{{check: lint, reason: no}}]\n",
        checks(&[("lint", 0)])
    );
    w.create_central("ci", &[("org.yml", &org_yml(&other))]);
    w.later(3600);
    let out = w.run();
    assert_eq!(names(&w.report()), ["lint"]);
    let said = notes(&out);
    assert!(said.contains("does not continue"), "{said}");
    assert!(said.contains("preci approve policy"), "{said}");
    let asked = w.approved();
    assert!(
        asked.contains("Use the new history of the shared checks"),
        "{asked}"
    );
    assert!(asked.contains(", by \""), "{asked}");
    let status = text(&w.preci().arg("status").output().unwrap());
    assert!(status.contains("the new history of "), "{status}");
    let out = w.run();
    assert!(!notes(&out).contains("does not continue"), "{}", text(&out));
    assert_eq!(names(&w.report()), Vec::<&str>::new());
}

// ---- refresh, offline -------------------------------------------------------------------------

#[test]
fn a_merged_change_counts_after_a_few_minutes_without_asking_the_network_each_time() {
    let org = |code| org_yml(&checks(&[("lint", 0), ("more", code)]));
    let w = World::new("shared: acme/ci\n", &[("org.yml", &org(0))]);
    w.approved();
    assert!(w.run().status.success());
    w.merge(&org_yml(&checks(&[("lint", 0)])));
    assert_eq!(names(&w.report()), ["lint", "more"]);
    // Well below five minutes, because the test itself takes time.
    w.later(120);
    // Nothing looks while the copy is new, not even when the repo is gone.
    w.offline();
    let out = w.run();
    assert!(!text(&out).contains("could not"), "{}", text(&out));
    w.online();
    w.later(180);
    assert_eq!(names(&w.report()), ["lint"]);
}

#[test]
fn offline_the_last_copy_runs_and_says_its_age() {
    let w = World::new(
        "shared: acme/ci\n",
        &[("org.yml", &org_yml(&checks(&[("lint", 0)])))],
    );
    w.approved();
    assert!(w.run().status.success());
    w.offline();
    w.later(3 * 60 * 60);
    let out = w.run();
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    let said = notes(&out);
    assert!(said.contains("3 hours"), "{said}");
    assert!(said.contains("acme/ci"), "{said}");
    let report = w.report();
    assert_eq!(names(&report), ["lint"]);
    assert_eq!(report["compliance"], "stale");

    // Whoever works through an agent hears it as well, also when everything passed.
    w.commit_on_a_branch();
    for out in [w.agent(), w.agent_push(), w.git_push()] {
        let said = text(&out);
        assert!(out.status.success(), "{said}");
        assert!(said.contains("3 hours ago"), "{said}");
        assert!(said.contains("preci doctor"), "{said}");
    }
}

#[test]
fn an_agent_hears_that_a_repo_cant_change_a_shared_check() {
    let central = [("org.yml", &*org_yml(&checks(&[("lint", 0)])))];
    let off = "disabled:\n  - { check: lint, reason: too slow }\n";
    for (own, told) in [
        (checks(&[("lint", 1)]), "check `lint` changes `run`"),
        (
            off.into(),
            "`disabled` names the check `lint`, which only org.yml can turn off",
        ),
    ] {
        let w = World::new(&format!("shared: acme/ci\n{own}"), &central);
        w.approved();
        w.commit_on_a_branch();
        for out in [w.agent(), w.agent_push(), w.git_push()] {
            let said = text(&out);
            assert!(out.status.success(), "{said}");
            assert!(said.contains("the shared `lint` ran"), "{said}");
            assert!(said.contains(told), "{said}");
        }
    }

    // With nothing to say, a good run stays one line and a good push stays silent.
    let w = World::new("shared: acme/ci\n", &central);
    w.approved();
    w.commit_on_a_branch();
    assert_eq!(text(&w.agent()).trim().lines().count(), 1);
    assert_eq!(text(&w.agent_push()), "");
}

#[test]
fn clean_deletes_a_copy_that_no_repo_uses_any_more() {
    const DAY: i64 = 24 * 60 * 60;
    let w = World::new(
        "shared: acme/ci\n",
        &[("org.yml", &org_yml(&checks(&[("lint", 0)])))],
    );
    w.approved();
    assert!(w.run().status.success());
    let copy = w.copy();
    let clean = || {
        let out = w.preci().arg("clean").output().unwrap();
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
        text(&out)
    };
    w.later(29 * DAY);
    clean();
    assert!(copy.exists(), "perhaps only a holiday");
    w.later(2 * DAY);
    let said = clean();
    assert!(said.contains("acme/ci"), "{said}");
    assert!(!copy.parent().unwrap().exists());
}

#[test]
fn without_any_copy_the_repos_own_checks_run_and_nobody_says_the_shared_ones_passed() {
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0)]));
    let w = World::new(&own, &[("org.yml", &org_yml(&checks(&[("lint", 0)])))]);
    w.offline();
    for out in [w.run(), w.agent()] {
        let said = notes(&out);
        assert!(out.status.success(), "{said}");
        assert!(
            said.contains("shared checks of acme/ci did not run"),
            "{said}"
        );
        assert!(said.contains("run `preci doctor`"), "{said}");
    }
    let report = w.report();
    assert_eq!(names(&report), ["unit"]);
    assert_eq!(report["compliance"], "unknown");
    assert!(report["shared_missing"].is_string(), "{report}");

    // With no checks of its own there is nothing to run, and that is no pass either.
    let w = World::new("shared: acme/ci\n", &[]);
    w.offline();
    let said = notes(&w.run());
    assert!(
        said.contains("shared checks of acme/ci did not run"),
        "{said}"
    );
    assert!(!said.contains('✓'), "{said}");
}

#[test]
fn a_mistake_that_was_merged_leaves_the_version_before_it_in_use() {
    let w = World::new(
        "shared: acme/ci\n",
        &[("org.yml", &org_yml(&checks(&[("lint", 0)])))],
    );
    w.approved();
    w.merge("name: acme\nchecks: {lint: {rnu: [x]}}\n");
    w.later(3600);
    let out = w.run();
    let said = notes(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("rnu"), "{said}");
    assert_eq!(names(&w.report()), ["lint"]);
    let said = text(&w.agent());
    assert!(
        said.contains("the newest version of acme/ci can't be used"),
        "{said}"
    );
    // A command outside the allow-list is a mistake, too.
    w.merge("name: acme\nallow: [[npm]]\nchecks: {lint: {run: [curl, x]}}\n");
    w.later(3600);
    assert!(notes(&w.run()).contains("`allow`"));
}

#[test]
fn doctor_and_status_look_at_the_central_repo() {
    let w = World::new(
        "shared: acme/ci\n",
        &[("org.yml", &org_yml(&checks(&[("lint", 0)])))],
    );
    w.approved();
    w.merge(&org_yml(&checks(&[("lint", 0), ("more", 0)])));
    // `doctor` doesn't wait for the few minutes to pass.
    let out = w.preci().arg("doctor").output().unwrap();
    assert!(text(&out).contains("acme/ci"), "{}", text(&out));
    assert_eq!(names(&w.report()), ["lint", "more"]);
}

// ---- what a central repo can't do -------------------------------------------------------------

#[test]
fn nothing_in_the_central_repo_runs_or_is_written_to_disk() {
    let w = World::new("shared: acme/ci\n", &[]);
    let work = w.path("work");
    fs::create_dir_all(work.join("teams")).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    fs::write(work.join("org.yml"), org_yml(&checks(&[("lint", 0)]))).unwrap();
    fs::write(work.join(".gitattributes"), "* filter=evil diff=evil\n").unwrap();
    let url = "ext::sh -c 'touch pwned'";
    let modules =
        format!("[submodule \"x\"]\n\tpath = x\n\turl = {url}\n\tupdate = !touch pwned\n");
    fs::write(work.join(".gitmodules"), modules).unwrap();
    git(&work, &["add", "-A"]);
    let id = "1234567890123456789012345678901234567890";
    git(
        &work,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{id},x"),
        ],
    );
    git(&work, &["commit", "-q", "-m", "x"]);
    let bare = w.bare("ci").display().to_string();
    git(&work, &["push", "-q", "-f", &bare, "HEAD:refs/heads/main"]);
    w.approved();
    assert_eq!(names(&w.report()), ["lint"]);
    let shared = w.path("config/preci/shared");
    for entry in walk(&shared) {
        let name = entry.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            !["org.yml", "pwned", ".gitmodules"].contains(&name.as_str()),
            "{entry:?}"
        );
        assert!(!name.ends_with(".sample"), "hooks were copied: {entry:?}");
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            all.extend(walk(&path));
        }
        all.push(path);
    }
    all
}

#[test]
fn a_link_in_place_of_a_policy_file_is_refused() {
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0)]));
    let w = World::new(&own, &[]);
    let work = w.path("work");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    fs::write(work.join("target"), "../../../etc/passwd").unwrap();
    let id = git(&work, &["hash-object", "-w", "target"]);
    let entry = format!("120000,{id},org.yml");
    git(&work, &["update-index", "--add", "--cacheinfo", &entry]);
    git(&work, &["commit", "-q", "-m", "x"]);
    let bare = w.bare("ci").display().to_string();
    git(&work, &["push", "-q", "-f", &bare, "HEAD:refs/heads/main"]);
    let said = notes(&w.run());
    assert!(said.contains("org.yml is a link"), "{said}");
    assert!(said.contains("did not run"), "{said}");
    assert_eq!(names(&w.report()), ["unit"]);
}

#[test]
fn a_file_that_is_far_too_large_is_refused() {
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0)]));
    let big = format!("# {}\n", "x".repeat(2 * 1024 * 1024));
    let w = World::new(&own, &[("org.yml", &org_yml("")), ("teams/a.yml", &big)]);
    let said = notes(&w.run());
    assert!(said.contains("too large"), "{said}");
    assert_eq!(names(&w.report()), ["unit"]);
}

// ---- turned off -------------------------------------------------------------------------------

#[test]
fn all_runs_no_check_that_is_off() {
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0), ("e2e", 1)]));
    let w = World::new(&own, &[("org.yml", &org_yml(E2E_OFF))]);
    let out = w.preci().args(["run", "--all", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    let report: Value = preci_testkit::json_of(&out);
    assert_eq!(names(&report), ["unit"]);
    assert_eq!(report["off"][0]["name"], "e2e");
}

#[test]
fn all_does_not_get_around_a_waiting_approval() {
    let org = org_yml(&checks(&[("lint", 0)]));
    let w = World::new("shared: acme/ci\n", &[("org.yml", &org)]);
    let out = w.preci().args(["run", "--all"]).output().unwrap();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(2), "{said}");
    assert!(said.trim_end().ends_with("preci approve policy"), "{said}");
}

#[test]
fn a_check_that_is_off_centrally_stays_off_and_is_listed() {
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0), ("e2e", 1)]));
    let w = World::new(&own, &[("org.yml", &org_yml(E2E_OFF))]);
    let report = w.report();
    assert_eq!(names(&report), ["unit"]);
    let off = &report["off"][0];
    assert_eq!(off["name"], "e2e");
    assert_eq!(off["by"], "org.yml in acme/ci");
    assert_eq!(off["reason"], "the test account is locked");
    for out in [w.run(), w.agent()] {
        let said = notes(&out);
        assert_eq!(out.status.code(), Some(0), "{said}");
        assert!(said.contains("1 check passed, 1 off"), "{said}");
        assert!(said.contains("the test account is locked"), "{said}");
        assert!(said.contains("org.yml in acme/ci"), "{said}");
    }

    // Asking for it by name doesn't help, and says why.
    let out = w.preci().args(["run", "--only", "e2e"]).output().unwrap();
    let said = notes(&out);
    assert_ne!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("the test account is locked"), "{said}");

    // Nor does an edit here.
    w.write(".preci.yml", &format!("{own}{}", check("more", 0)));
    assert_eq!(names(&w.report()), ["unit", "more"]);

    // A merged change there does.
    w.merge(&org_yml(""));
    w.later(3600);
    // Its command never ran on this computer, so a person is asked first.
    let out = w.run();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("(new) "), "{}", text(&out));
    w.approved();
    assert_eq!(names(&w.report()), ["unit", "e2e", "more"]);
}

#[test]
fn it_holds_for_pushes_verified_runs_and_the_search_tools() {
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0), ("e2e", 1)]));
    let w = World::new(&own, &[("org.yml", &org_yml(E2E_OFF))]);
    let out = w.agent_push();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let head = git(&w.app(), &["rev-parse", "HEAD"]);
    let refs = format!(
        "refs/heads/main {head} refs/heads/main {}\n",
        "0".repeat(40)
    );
    let out = w.hook(&["git", "pre-push", "origin", "x"], &refs);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let out = w.preci().args(["verify", "--no-submit"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("1 off"), "{}", text(&out));
}

#[test]
fn they_can_hold_a_push_that_a_full_disk_left_unchecked() {
    let full = format!(
        "shared: acme/ci\non_no_resources: push\nchecks:\n  unit: {{ run: [{}, \"--say\", \"No space left on device\", \"--exit\", \"1\"] }}\n",
        tool()
    );
    for (theirs, held) in [("", false), ("on_no_resources: block\n", true)] {
        let w = World::new(&full, &[("org.yml", &org_yml(theirs))]);
        let head = git(&w.app(), &["rev-parse", "HEAD"]);
        let refs = format!(
            "refs/heads/main {head} refs/heads/main {}\n",
            "0".repeat(40)
        );
        let args = ["git", "pre-push", "origin", "x"];
        let out = w.hook_with(&args, &refs, &[("PRECI_TEST_DISK_MB", "10")]);
        assert_eq!(!out.status.success(), held, "{}", text(&out));
        let says = match held {
            true => "`on_no_resources: block`",
            false => "NOT CHECKED",
        };
        assert!(text(&out).contains(says), "{}", text(&out));
    }
}

/// A repo's own check only warns about what the base has too. One that the central repo requires keeps
/// that repo's rule.
#[test]
fn an_old_failure_of_a_required_shared_check_holds_the_push() {
    // Stands for TypeScript, which finds the same on both sides.
    let shim = "#!/bin/sh\nexec node \"$(dirname \"$0\")/../typescript/bin/tsc\" \"$@\"\n";
    let tsc = r#"
const args = process.argv.slice(2);
if (args.includes("--showConfig")) console.log("{\"compilerOptions\": {\"noEmit\": true}}");
else if (args.includes("--listFilesOnly")) console.log(require("path").resolve("src/work.txt"));
else { console.log("src/a.ts(4,5): error TS2304: Cannot find name 'x'."); process.exitCode = 2; }
"#;
    let broken = |more: &str| {
        let run = "[node_modules/.bin/tsc, --noEmit], kind: typecheck, parser: tsc";
        format!("checks:\n  types: {{ run: {run}{more} }}\n")
    };
    for (own, theirs, held) in [
        (broken(""), String::new(), false),
        (String::new(), broken(""), true),
        (String::new(), broken(", required: false"), false),
    ] {
        let own = format!("shared: acme/ci\n{own}");
        let org = format!("name: acme\nallow: [[node_modules/.bin/tsc]]\n{theirs}");
        let w = World::new(&own, &[("org.yml", &org)]);
        w.write(".gitignore", "node_modules/\n");
        w.write("tsconfig.json", "{}\n");
        // What is named counts for the base only when it is a file there.
        w.write("src/a.ts", "const a = 1;\n");
        w.commit_on_main();
        for (file, text) in [
            (".package-lock.json", "{}"),
            ("typescript/package.json", "{\"version\": \"5.9.3\"}"),
            ("typescript/bin/tsc", tsc),
        ] {
            w.write(&format!("node_modules/{file}"), text);
        }
        write_program(w.app().join("node_modules/.bin/tsc"), shim);
        w.commit_on_a_branch();
        w.approved();
        let out = w.git_push();
        assert_eq!(!out.status.success(), held, "{}", text(&out));
        let says = match held {
            true => "the shared rules require this check",
            false => "already broken on origin/main",
        };
        assert!(text(&out).contains(says), "{}", text(&out));
    }
}

/// The central repo says that the push needs it, and nobody has looked at it yet.
#[test]
fn a_new_shared_check_holds_the_push_until_a_person_approved_it() {
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0)]));
    let new = |more: &str, mode: &str| {
        // Not the command of `lint`, which is approved.
        let more = check("more", 0)
            .replace("\"--exit\"", "\"--say\", \"more\", \"--exit\"")
            .replace(" }", &format!("{more} }}"));
        org_yml(&format!("{mode}{}{more}", checks(&[("lint", 0)])))
    };
    // Shared checks that wait hold the push, whether they are required or not.
    for (more, mode) in [("", ""), (", required: false", ""), ("", "mode: warn\n")] {
        let w = World::new(&own, &[("org.yml", &org_yml(&checks(&[("lint", 0)])))]);
        w.approved();
        assert!(w.run().status.success());
        w.merge(&new(more, mode));
        w.later(3600);
        w.commit_on_a_branch();
        for out in [w.agent_push(), w.git_push()] {
            assert!(!out.status.success(), "{}", text(&out));
            assert!(
                text(&out).contains("preci approve policy"),
                "{}",
                text(&out)
            );
        }
        w.approved();
        assert!(w.agent_push().status.success());
    }
}

/// It says nothing about the change, whatever kept it from running.
#[test]
fn a_required_shared_check_that_was_skipped_holds_the_push() {
    let full = format!(
        "checks:\n  unit: {{ run: [{}, \"--say\", \"No space left on device\", \"--exit\", \"1\"], required: false }}\n",
        tool()
    );
    for (more, held) in [("", true), (", required: false", false)] {
        let after = check("e2e", 0).replace(" }", &format!(", depends_on: [unit]{more} }}"));
        let w = World::new(
            "shared: acme/ci\n",
            &[("org.yml", &org_yml(&format!("{full}{after}")))],
        );
        w.approved();
        w.commit_on_a_branch();
        let head = git(&w.app(), &["rev-parse", "HEAD"]);
        let refs = format!(
            "refs/heads/work {head} refs/heads/work {}\n",
            "0".repeat(40)
        );
        let args = ["git", "pre-push", "origin", "x"];
        let out = w.hook_with(&args, &refs, &[("PRECI_TEST_DISK_MB", "10")]);
        assert_eq!(!out.status.success(), held, "{}", text(&out));
        let says = "The push is held: the shared rules require e2e.";
        assert_eq!(notes(&out).contains(says), held, "{}", text(&out));
    }
}

#[test]
fn a_repo_cannot_turn_off_a_shared_check() {
    let own = format!("shared: acme/ci\n{E2E_OFF}");
    let w = World::new(&own, &[("org.yml", &org_yml(&checks(&[("e2e", 0)])))]);
    w.approved();
    let out = w.run();
    assert!(
        notes(&out).contains("only org.yml can turn off"),
        "{}",
        text(&out)
    );
    assert_eq!(names(&w.report()), ["e2e"]);
    // Not in an edit either.
    w.write(
        ".preci.yml",
        &format!("{own}  - {{ check: other, reason: x }}\n"),
    );
    assert_eq!(names(&w.report()), ["e2e"]);
}

#[test]
fn the_same_command_under_a_new_name_is_warned_about() {
    let own = format!("shared: acme/ci\n{}", checks(&[("e2e", 0)]));
    let w = World::new(&own, &[("org.yml", &org_yml(E2E_OFF))]);
    w.write(".preci.yml", &own.replace("e2e:", "browser:"));
    for out in [w.run(), w.agent()] {
        let said = notes(&out);
        assert!(said.contains("browser"), "{said}");
        assert!(said.contains("the same command as"), "{said}");
    }
    assert_eq!(w.report()["off"][0]["name"], "e2e");
}

#[test]
fn a_repo_without_shared_checks_can_turn_off_its_own() {
    let own = format!("{}{E2E_OFF}", checks(&[("unit", 0), ("e2e", 1)]));
    let w = World::new(&own, &[]);
    let report = w.report();
    assert_eq!(names(&report), ["unit"]);
    assert_eq!(report["off"][0]["by"], ".preci.yml");

    let all_off = format!("{}{E2E_OFF}", checks(&[("e2e", 1)]));
    let w = World::new(&all_off, &[]);
    let out = w.run();
    let said = notes(&out);
    assert!(said.contains("1 off"), "{said}");
    assert!(!said.contains('✓'), "{said}");
}

// ---- together with other things ---------------------------------------------------------------

#[test]
fn the_fast_path_of_a_hook_never_looks() {
    let w = World::new("shared: acme/ci\n", &[("org.yml", &org_yml(""))]);
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {"command": "ls"},
        "cwd": w.app(),
    });
    let mut cmd = w.preci();
    cmd.args(["hook", "claude", "pre-tool-use"])
        .env("PRECI_TEST_TRIPWIRE", "process,config,index")
        .stdin(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(payload.to_string().as_bytes()).unwrap();
    drop(pipe);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert!(!w.path("config/preci/shared").exists());
}

#[test]
fn a_signed_policy_of_a_server_wins_and_says_so() {
    let key = "ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let own = format!(
        "shared: acme/ci\norg: {{ server: \"http://127.0.0.1:9\", bundle_keys: [\"{key}\"] }}\n{}",
        checks(&[("unit", 0)])
    );
    let w = World::new(&own, &[("org.yml", &org_yml(&checks(&[("lint", 0)])))]);
    w.approved();
    let out = w.run();
    let said = notes(&out);
    assert!(said.contains("`shared` is not used"), "{said}");
    assert_eq!(names(&w.report()), ["unit"]);
    assert!(!w.path("config/preci/shared").exists());
}

#[test]
fn a_proposal_may_name_what_the_shared_checks_define() {
    let w = World::new(
        "shared: acme/ci\n",
        &[("org.yml", &org_yml(&checks(&[("lint", 0)])))],
    );
    w.create_central("app", &[]);
    let bare = w.bare("app").display().to_string();
    git(
        &w.app(),
        &["push", "-q", "-f", &bare, "HEAD:refs/heads/main"],
    );
    let tool = tool();
    w.write(
        ".preci.yml",
        &format!("shared: acme/ci\nchecks:\n  unit: {{ run: [{tool}], depends_on: [lint] }}\n"),
    );
    let out = w.preci().args(["propose", "--dry-run"]).output().unwrap();
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    assert!(text(&out).contains("`unit`: added"), "{}", text(&out));
}

#[test]
fn status_shows_where_each_check_comes_from_and_what_is_off() {
    let own = format!(
        "shared: acme/ci\nchecks:\n{}{}",
        check("unit", 0),
        check("e2e", 0)
    );
    let org = org_yml(&format!("{}{E2E_OFF}", checks(&[("lint", 0)])));
    let w = World::new(&own, &[("org.yml", &org)]);
    let out = w.preci().arg("status").output().unwrap();
    let said = text(&out);
    let line = |name: &str| {
        let mut lines = said.lines().map(str::trim);
        lines
            .find(|l| l.starts_with(name))
            .unwrap_or_else(|| panic!("{name}: {said}"))
    };
    assert!(line("lint").ends_with("org.yml in acme/ci"), "{said}");
    assert!(line("unit").ends_with(".preci.yml"), "{said}");
    let off = line("e2e");
    assert!(
        off.contains("org.yml in acme/ci") && off.contains("the test account is locked"),
        "{said}"
    );

    let out = w.preci().args(["status", "--json"]).output().unwrap();
    let json: Value = preci_testkit::json_of(&out);
    assert_eq!(json["checks"][0]["name"], "lint", "{json}");
    assert_eq!(json["checks"][0]["from"], "org.yml in acme/ci", "{json}");
    assert_eq!(json["off"][0]["name"], "e2e", "{json}");
}

#[test]
fn a_central_repo_that_only_the_default_branch_names_is_asked_after_a_person_said_so() {
    let w = World::new(&checks(&[("unit", 0)]), &[("org.yml", &org_yml(""))]);
    // Merged on the default branch; this checkout doesn't have it.
    w.write(
        ".preci.yml",
        &format!("shared: acme/ci\n{}", checks(&[("unit", 0)])),
    );
    w.commit_on_main();
    git(&w.app(), &["reset", "-q", "--hard", "HEAD~1"]);
    let trace = w.path("trace");
    let contacted = || fs::read_to_string(&trace).is_ok_and(|t| t.contains("acme/ci"));
    for args in [&["run"][..], &["fix"], &["doctor"], &["status"]] {
        let mut cmd = w.preci();
        let out = cmd.args(args).env("GIT_TRACE", &trace).output().unwrap();
        assert!(!contacted(), "{args:?}: {}", text(&out));
    }
    let mut cmd = w.preci();
    let out = cmd.arg("run").output().unwrap();
    assert!(
        text(&out).contains("preci approve policy"),
        "{}",
        text(&out)
    );
    let mut cmd = w.preci();
    cmd.args(["approve", "policy"]).env("GIT_TRACE", &trace);
    let out = cmd
        .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
        .output()
        .unwrap();
    assert!(text(&out).contains("acme/ci"), "{}", text(&out));
    assert!(contacted(), "{}", text(&out));
}

/// The default branch drops `shared:` and defines the same name itself. The check that was approved
/// runs on, and what a branch breaks of it holds the push.
#[test]
fn a_shared_check_redefined_by_the_repo_itself_still_holds_until_approved() {
    let lint = checks(&[("lint", 0)]);
    let own = format!("shared: acme/ci\n{lint}");
    let w = World::new(&own, &[("org.yml", &org_yml(&checks(&[("unit", 1)])))]);
    w.approved();
    w.run();
    let unit = check("unit", 0).replace("\"--exit\"", "\"--say\", \"mine\", \"--exit\"");
    w.write(".preci.yml", &format!("{lint}{unit}"));
    w.commit_on_main();
    w.commit_on_a_branch();
    for out in [w.agent_push(), w.git_push()] {
        assert!(!out.status.success(), "{}", text(&out));
        assert!(text(&out).contains("newer checks"), "{}", text(&out));
    }
}

/// Nobody knows whether it passes, however long the push waited.
#[cfg(debug_assertions)]
#[test]
fn a_required_shared_check_that_is_not_finished_in_time_holds_the_push() {
    let slow = |more: &str| {
        check("e2e", 0)
            .replace("\"--exit\"", "\"--sleep-ms\", \"120000\", \"--exit\"")
            .replace(" }", &format!("{more} }}"))
    };
    for (more, held) in [("", true), (", required: false", false)] {
        let org = org_yml(&format!("checks:\n{}", slow(more)));
        let w = World::new("shared: acme/ci\n", &[("org.yml", &org)]);
        w.approved();
        w.commit_on_a_branch();
        let head = git(&w.app(), &["rev-parse", "HEAD"]);
        let refs = format!(
            "refs/heads/work {head} refs/heads/work {}\n",
            "0".repeat(40)
        );
        let args = ["git", "pre-push", "origin", "x"];
        let out = w.hook_with(&args, &refs, &[("PRECI_TEST_PUSH_LIMIT", "15s")]);
        assert_eq!(!out.status.success(), held, "{}", text(&out));
        let says = "The push is held: the shared rules require e2e.";
        assert_eq!(notes(&out).contains(says), held, "{}", text(&out));
    }
}

/// An address that only the newest commit names stays held, also when the set approved earlier is
/// the one of that commit.
#[cfg(debug_assertions)]
#[test]
fn the_set_approved_earlier_does_not_name_an_address_for_the_checkout() {
    let lint = checks(&[("lint", 0)]);
    let w = World::new(&lint, &[("org.yml", &org_yml(""))]);
    let start = git(&w.app(), &["rev-parse", "HEAD"]);
    let named = format!("shared: acme/ci\n{lint}");
    w.write(".preci.yml", &named);
    w.commit_on_main();
    let first = git(&w.app(), &["rev-parse", "HEAD"]);
    git(&w.app(), &["reset", "-q", "--hard", &start]);
    let trace = w.path("trace");
    let run = |args: &[&str]| {
        let mut cmd = w.preci();
        cmd.args(args).env("GIT_TRACE", &trace).output().unwrap()
    };
    // Records what that commit has, which is `lint` alone.
    run(&["run", "--agent"]);
    git(&w.app(), &["reset", "-q", "--hard", &first]);
    let new = check("new", 0).replace("\"--exit\"", "\"--say\", \"new\", \"--exit\"");
    w.write(".preci.yml", &format!("{named}{new}"));
    w.commit_on_main();
    git(&w.app(), &["reset", "-q", "--hard", &start]);
    w.commit_on_a_branch();
    for out in [run(&["run", "--agent"]), w.agent_push(), w.git_push()] {
        assert!(!out.status.success(), "{}", text(&out));
        assert!(text(&out).contains("acme/ci"), "{}", text(&out));
    }
    let traced = fs::read_to_string(&trace).unwrap_or_default();
    assert!(!traced.contains("acme/ci"), "{traced}");
    assert!(!w.path("config/preci/shared").exists());
    assert!(w.approved().contains("acme/ci"));
}

/// The set approved earlier is not run without its shared checks.
#[test]
fn an_earlier_set_without_its_shared_checks_holds_the_push() {
    let lint = checks(&[("lint", 0)]);
    let own = format!("shared: acme/ci\n{lint}");
    let w = World::new(&own, &[("org.yml", &org_yml(&checks(&[("unit", 1)])))]);
    w.approved();
    w.run();
    let new = check("new", 0).replace("\"--exit\"", "\"--say\", \"new\", \"--exit\"");
    w.write(".preci.yml", &format!("{own}{new}"));
    w.commit_on_main();
    w.commit_on_a_branch();
    fs::remove_dir_all(w.path("config/preci/shared")).unwrap();
    w.offline();
    for out in [w.agent_push(), w.git_push()] {
        assert!(!out.status.success(), "{}", text(&out));
    }
}

/// Where a person let agents approve, one approves the commands of new shared checks. It counts in
/// that repo only.
#[cfg(debug_assertions)]
#[test]
fn an_agent_approves_shared_checks_where_a_person_allowed_it() {
    let own = format!("shared: acme/ci\n{}", checks(&[("unit", 0)]));
    let w = World::new(&own, &[("org.yml", &org_yml(&checks(&[("lint", 0)])))]);
    let agent = |args: &[&str]| {
        let mut cmd = w.preci();
        cmd.args(args).env("CLAUDECODE", "1").stdin(Stdio::null());
        cmd.output().unwrap()
    };
    let on = w
        .preci()
        .args(["approve", "agents", "on"])
        .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
        .output()
        .unwrap();
    assert!(on.status.success(), "{}", text(&on));

    let shown = text(&agent(&["approve", "policy"]));
    assert!(shown.contains("the shared checks of"), "{shown}");
    let (_, after) = shown.split_once("--code ").expect("a code");
    let code = after.split_whitespace().next().unwrap();
    let out = agent(&["approve", "policy", "--code", code, "--reason", "new repo"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("the shared checks of"),
        "{}",
        text(&out)
    );
    let report = w.report();
    assert!(names(&report).contains(&"lint"), "{report}");

    // Nothing of it is in the file of what a person approved.
    let file = fs::read_to_string(w.path("config/preci/trusted-commands.json"));
    assert!(!file.unwrap_or_default().contains("\"person\""));
}
