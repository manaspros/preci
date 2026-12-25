//! A push that was checked here makes GitHub skip exactly the jobs whose checks passed. Real
//! pushes, to a local bare repo, and only the stub `gh`.

mod failing_git;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use failing_git::FailingGit;
use preci_testkit::{FixtureRepo, fixture};
use serde_json::json;

const CHECKS: &str = "\
version: 1
checks:
  test:
    run: [git, grep, -q, good, --, code.txt]
  lint:
    run: [git, --version]
";
const CI: &str = "\
name: CI
on: [push, pull_request]
jobs:
  test:
    runs-on: RUNNER
    steps:
      - uses: actions/checkout@v4
      - run: git grep -q good -- code.txt
  lint:
    runs-on: RUNNER
    steps:
      - run: git --version
  preview:
    environment: preview
    runs-on: ubuntu-latest
    steps:
      - run: ./deploy.sh
";
const VARIABLES: &str = "repos_acme_app_actions_variables_per_page_30_page_1";

fn runner() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "aarch64") => "windows-11-arm",
        ("windows", _) => "windows-latest",
        ("macos", "x86_64") => "macos-15-intel",
        ("macos", _) => "macos-latest",
        (_, "aarch64") => "ubuntu-24.04-arm",
        _ => "ubuntu-latest",
    }
}

struct World {
    fx: FixtureRepo,
    gh: tempfile::TempDir,
    home: tempfile::TempDir,
    bare: tempfile::TempDir,
}

impl World {
    /// `main` is on the remote, with both jobs prepared by preci, and `feat` is checked out.
    fn new() -> World {
        World::with(CHECKS, &CI.replace("RUNNER", runner()))
    }

    fn with(checks: &str, workflow: &str) -> World {
        let w = World {
            fx: fixture("empty"),
            gh: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
            bare: tempfile::tempdir().unwrap(),
        };
        w.git(&["init", "-q", "--bare", &w.bare.path().to_string_lossy()]);
        let url = "https://github.com/acme/app.git";
        w.git(&["remote", "add", "origin", url]);
        // Only pushes go anywhere, and that is the local folder.
        let to = w.bare.path().to_string_lossy().replace('\\', "/");
        w.git(&["config", &format!("url.{to}.pushInsteadOf"), url]);
        w.fx.write(".preci.yml", checks);
        w.fx.write("code.txt", "good\n");
        w.fx.write(".github/workflows/ci.yml", &prepared(workflow, checks));
        w.fx.write(
            ".github/workflows/nightly.yml",
            "on:\n  schedule:\n    - cron: '0 0 * * *'\njobs:\n  long:\n    steps: []\n",
        );
        w.git(&["add", "-A"]);
        w.git(&["commit", "-q", "-m", "start"]);
        w.git(&["branch", "-M", "main"]);
        w.git(&["push", "-q", "origin", "main"]);
        w.main_on_github(&w.git(&["rev-parse", "main"]));
        let out = w.preci(&["add", "git-hook"]);
        assert_eq!(out.status.code(), Some(0), "{}", all(&out));
        w.git(&["checkout", "-q", "-b", "feat"]);
        w
    }

    /// What GitHub answers when it is asked for the newest commit of `main`.
    fn main_on_github(&self, sha: &str) {
        let answer = json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": sha}});
        let file = "repos_acme_app_git_ref_heads_main";
        fs::write(self.gh.path().join(file), answer.to_string()).unwrap();
    }

    fn commit(&self, file: &str, text: &str) -> String {
        self.fx.write(file, text);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "change"]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn env<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        cmd.current_dir(self.fx.dir.path())
            .env("STUB_GH_DIR", self.gh.path())
            .env("PRECI_TEST_GH", preci_stubs::gh_path())
            // Only one test is about the limit.
            .env("PRECI_TEST_MARK_MS", "120000");
        for var in [
            "CLAUDECODE",
            "CODEX_SANDBOX",
            "CURSOR_AGENT",
            "COPILOT_AGENT",
            "PRECI_TOOL_TIMEOUT",
        ] {
            cmd.env_remove(var);
        }
        for var in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
        ] {
            cmd.env(var, self.home.path());
        }
        cmd
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self
            .env(preci_testkit::sandboxed("git").args(args))
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", all(&out));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn push(&self, args: &[&str]) -> (bool, String) {
        let mut cmd = preci_testkit::sandboxed("git");
        let out = self.env(cmd.arg("push").args(args)).output().unwrap();
        (out.status.success(), all(&out))
    }

    fn preci(&self, args: &[&str]) -> Output {
        let mut cmd = preci_testkit::preci_command();
        self.env(cmd.args(args)).output().unwrap()
    }

    /// What preci wrote for `commit`, without the id of the run.
    fn mark(&self, commit: &str) -> Option<String> {
        let text =
            fs::read_to_string(self.gh.path().join(format!("PRECI_PASSED_{commit}.var"))).ok()?;
        Some(text.split(' ').next().unwrap().to_string())
    }

    /// The jobs that GitHub skips for `commit` when `event` starts them.
    fn skipped(&self, commit: &str, event: &str) -> Vec<String> {
        let value = self.mark(commit).unwrap_or_default();
        let entries = value.split(';').filter(|e| !e.is_empty());
        let mine = entries.filter(|e| match event {
            // Also the form without the event.
            "push" => !e.starts_with("pull_request:"),
            _ => e.starts_with("pull_request:"),
        });
        mine.map(|e| e.rsplit(':').next().unwrap().to_string())
            .collect()
    }

    /// Change `main` here and on the remote, and start `feat` again from there.
    fn on_main(&self, files: &[(&str, &str)]) {
        self.git(&["checkout", "-q", "main"]);
        for (file, text) in files {
            self.fx.write(file, text);
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "on main"]);
        self.git(&["push", "-q", "--no-verify", "origin", "main"]);
        let tip = self.git(&["rev-parse", "main"]);
        self.main_on_github(&tip);
        self.git(&["checkout", "-q", "-B", "feat", "main"]);
    }

    fn read_or_empty(&self, file: &str) -> String {
        fs::read_to_string(self.fx.dir.path().join(file)).unwrap_or_default()
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.fx.dir.path().join(file)).unwrap()
    }

    /// Push a new commit of `feat`. Returns the jobs that GitHub skips for the push, and what was said.
    fn pushed(&self) -> (Vec<String>, String) {
        let head = self.commit("a.txt", "a");
        let (ok, said) = self.push(&["origin", "feat"]);
        assert!(ok, "{said}");
        (self.skipped(&head, "push"), said)
    }

    /// GitHub's rules for `main`.
    fn rules(&self, body: serde_json::Value) {
        let file = "repos_acme_app_rules_branches_main_per_page_100";
        fs::write(self.gh.path().join(file), body.to_string()).unwrap();
    }

    /// What the hook of an agent says before `command`, which it lets go on.
    fn agent(&self, command: &str) -> String {
        let (code, said) = self.agent_exits(command);
        assert_eq!(code, Some(0), "{said}");
        said
    }

    fn agent_exits(&self, command: &str) -> (Option<i32>, String) {
        use std::io::Write;
        let payload = json!({"tool_name": "Bash", "cwd": self.fx.dir.path(),
            "tool_input": {"command": command}});
        let mut cmd = preci_testkit::preci_command();
        cmd.args(["hook", "claude", "pre-tool-use"]);
        let mut child = self
            .env(&mut cmd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(payload.to_string().as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        (out.status.code(), all(&out))
    }

    /// What git's hook or the one of Claude Code says about a push of `head`, with this `git`.
    fn hook(&self, who: &str, head: &str, git: &FailingGit) -> (Option<i32>, String) {
        self.hook_with(who, head, git, &[])
    }

    fn hook_with(
        &self,
        who: &str,
        head: &str,
        git: &FailingGit,
        env: &[(&str, &str)],
    ) -> (Option<i32>, String) {
        use std::io::Write;
        let mut cmd = preci_testkit::preci_command();
        let input = match who {
            "git" => {
                cmd.args(["hook", "git", "pre-push", "origin"]);
                let zero = "0".repeat(40);
                format!("refs/heads/feat {head} refs/heads/feat {zero}\n")
            }
            _ => {
                cmd.args(["hook", "claude", "pre-tool-use"]);
                json!({"tool_name": "Bash", "cwd": self.fx.dir.path(),
                    "tool_input": {"command": "git push origin feat"}})
                .to_string()
            }
        };
        self.env(&mut cmd);
        git.put_on_path(&mut cmd);
        cmd.envs(env.iter().copied());
        let piped = std::process::Stdio::piped;
        let mut child = cmd
            .stdin(piped())
            .stdout(piped())
            .stderr(piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        (out.status.code(), all(&out))
    }

    /// The remote takes no push, or takes them again.
    fn remote_refuses(&self, yes: bool) {
        let hook = self.bare.path().join("hooks/pre-receive");
        if yes {
            fs::create_dir_all(hook.parent().unwrap()).unwrap();
            preci_testkit::write_program(&hook, "#!/bin/sh\nexit 1\n");
        } else {
            fs::remove_file(hook).unwrap();
        }
    }

    /// A commit of `feat` that has its mark and that the remote didn't take.
    fn marked_but_not_there(&self) -> String {
        self.remote_refuses(true);
        let head = self.commit("a.txt", "a");
        let (ok, said) = self.push(&["origin", "feat"]);
        assert!(!ok && self.mark(&head).is_some(), "{said}");
        self.remote_refuses(false);
        head
    }

    fn marks(&self) -> usize {
        let files = fs::read_dir(self.gh.path()).unwrap().flatten();
        files
            .filter(|f| f.file_name().to_string_lossy().ends_with(".var"))
            .count()
    }
}

/// Else the guard holds a push that changes a workflow or the checks.
fn only_warns() -> String {
    CHECKS.replace("version: 1\n", "version: 1\nguard: warn\n")
}

/// `workflow` as `preci hosted` leaves it.
fn prepared(workflow: &str, checks: &str) -> String {
    use preci_discover::skip;
    let config = preci_core::config::parse_config(checks).unwrap();
    let here = skip::Computer {
        os: match std::env::consts::OS {
            "windows" => preci_core::config::Os::Windows,
            "macos" => preci_core::config::Os::Macos,
            _ => preci_core::config::Os::Linux,
        },
        arm: std::env::consts::ARCH == "aarch64",
    };
    let file = skip::read(Path::new("."), "ci.yml", workflow).unwrap();
    file.edit(workflow, &file.plan(&config, here, "main"), "main")
        .unwrap()
}

fn said_by(out: &Output) -> String {
    all(out)
}

fn all(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn a_plain_push_marks_the_jobs_that_passed_and_leaves_the_commit_alone() {
    let w = World::new();
    let head = w.commit("a.txt", "a");
    let (ok, said) = w.push(&["-u", "origin", "feat"]);
    assert!(ok, "{said}");
    assert_eq!(
        w.mark(&head).as_deref(),
        Some("push:refs/heads/feat:ci.yml/test;push:refs/heads/feat:ci.yml/lint;"),
        "{said}"
    );
    assert!(
        said.contains(
            "2 of 3 jobs skipped on GitHub, checked here. Still running there: ci.yml/preview."
        ),
        "{said}"
    );
    let status = all(&w.preci(&["status"]));
    assert!(
        status.contains("The last push") && status.contains("ci.yml/test"),
        "{status}"
    );
    let bare = w.bare.path().to_string_lossy().into_owned();
    assert_eq!(w.git(&["--git-dir", &bare, "rev-parse", "feat"]), head);
}

/// `mode: warn` lets the push go on.
#[test]
fn a_red_run_marks_nothing_although_the_push_goes_ahead() {
    let checks = CHECKS.replace("version: 1\n", "version: 1\nmode: warn\n");
    let w = World::with(&checks, &CI.replace("RUNNER", runner()));
    w.commit("code.txt", "bad\n");
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok && said.contains("failed"), "{said}");
    assert_eq!(w.marks(), 0, "{said}");
}

/// The base was checked, and nothing that the check looks at has changed since.
#[test]
fn a_check_that_the_change_does_not_need_covers_its_job() {
    let checks = CHECKS.replace("--version]\n", "--version]\n    paths: ['src/**']\n");
    let w = World::with(&checks, &CI.replace("RUNNER", runner()));
    let head = w.commit("a.txt", "a");
    let (_, said) = w.push(&["origin", "feat"]);
    let mark = w.mark(&head).unwrap_or_default();
    assert!(
        mark.contains("ci.yml/test;") && mark.contains("ci.yml/lint;"),
        "{said}"
    );
}

#[test]
fn a_step_that_is_new_on_main_is_not_covered() {
    let w = World::new();
    w.git(&["checkout", "-q", "main"]);
    let file = w.fx.dir.path().join(".github/workflows/ci.yml");
    let text = fs::read_to_string(&file).unwrap();
    let head = w.commit(
        ".github/workflows/ci.yml",
        &text.replace(
            "      - run: git --version\n",
            "      - run: git --version\n      - run: npm run new\n",
        ),
    );
    w.git(&["push", "-q", "--no-verify", "origin", "main"]);
    w.git(&["checkout", "-q", "-B", "feat", &head]);
    let head = w.commit("a.txt", "a");
    let (_, said) = w.push(&["origin", "feat"]);
    assert_eq!(
        w.mark(&head).as_deref(),
        Some("push:refs/heads/feat:ci.yml/test;"),
        "{said}"
    );
    assert!(said.contains("npm run new"), "{said}");
}

#[test]
fn never_marked() {
    type Push = fn(&World) -> Vec<&'static str>;
    let cases: [(&str, Push); 6] = [
        ("the default branch", |w| {
            w.git(&["checkout", "-q", "main"]);
            w.commit("a.txt", "a");
            vec!["origin", "main"]
        }),
        ("another branch to the default one", |w| {
            w.commit("a.txt", "a");
            vec!["origin", "feat:main"]
        }),
        ("a tag", |w| {
            w.commit("a.txt", "a");
            w.git(&["tag", "v1"]);
            vec!["origin", "v1"]
        }),
        ("a change of the workflow", |w| {
            let file = w.fx.dir.path().join(".github/workflows/ci.yml");
            let text = fs::read_to_string(file).unwrap();
            w.fx.write("a.txt", "a");
            w.commit(".github/workflows/ci.yml", &format!("{text}# more\n"));
            vec!["origin", "feat"]
        }),
        ("a change of the checks", |w| {
            w.fx.write("a.txt", "a");
            w.commit(".preci.yml", &only_warns().replace("--version", "--help"));
            vec!["origin", "feat"]
        }),
        ("a commit that GitHub had before", |w| {
            w.commit("a.txt", "a");
            w.git(&["push", "-q", "--no-verify", "origin", "feat"]);
            vec!["origin", "feat:other"]
        }),
    ];
    for (what, push) in cases {
        let w = World::with(&only_warns(), &CI.replace("RUNNER", runner()));
        let args = push(&w);
        let (ok, said) = w.push(&args);
        assert!(ok, "{what}: {said}");
        assert_eq!(w.marks(), 0, "{what}: {said}");
        assert!(!said.contains("skipped on GitHub"), "{what}: {said}");
    }
}

#[test]
fn a_run_that_saw_other_files_marks_nothing() {
    let w = World::new();
    w.commit("a.txt", "a");
    w.fx.write("left.txt", "not committed");
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok, "{said}");
    assert_eq!(w.marks(), 0, "{said}");
    assert!(said.contains("left.txt"), "{said}");
}

#[test]
fn without_an_answer_from_github_the_push_goes_ahead_and_says_why() {
    for (file, why, next) in [
        ("logged-out", "", "gh auth login"),
        (
            "variable_set.err",
            "HTTP 403: Resource not accessible by integration",
            "write access",
        ),
    ] {
        let w = World::new();
        fs::write(w.gh.path().join(file), why).unwrap();
        w.commit("a.txt", "a");
        let (ok, said) = w.push(&["origin", "feat"]);
        assert!(ok, "{said}");
        assert_eq!(w.marks(), 0);
        assert!(
            said.contains("GitHub runs all jobs") && said.contains(next),
            "{said}"
        );
    }
}

#[test]
fn a_slow_github_does_not_hold_the_push() {
    let w = World::new();
    // The first push shows what everything else takes on this computer now.
    w.commit("a.txt", "a");
    let started = std::time::Instant::now();
    w.push(&["origin", "feat"]);
    let usual = started.elapsed();
    // Also the question about `main` is slow, and there are two of them.
    fs::write(w.gh.path().join("slow"), "120000").unwrap();
    w.commit("b.txt", "b");
    let started = std::time::Instant::now();
    let mut push = preci_testkit::sandboxed("git");
    let out = w
        .env(push.args(["push", "origin", "feat"]))
        // The limit that people have.
        .env_remove("PRECI_TEST_MARK_MS")
        .output()
        .unwrap();
    let took = started.elapsed();
    let (ok, said) = (out.status.success(), all(&out));
    assert!(ok && said.contains("GitHub runs all jobs"), "{said}");
    assert!(said.contains("5 seconds"), "{said}");
    // Twice the limit, for a computer that has other work.
    assert!(
        took.as_secs_f32() < usual.as_secs_f32() * 2.0 + 10.0,
        "{usual:?} {took:?}"
    );
}

#[test]
fn a_repo_without_the_condition_hears_nothing_and_gh_is_not_asked() {
    let w = World::new();
    w.git(&["checkout", "-q", "main"]);
    let plain = w.commit(".github/workflows/ci.yml", &CI.replace("RUNNER", runner()));
    w.git(&["push", "-q", "--no-verify", "origin", "main"]);
    w.git(&["checkout", "-q", "-B", "feat", &plain]);
    w.commit("a.txt", "a");
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok && !said.contains("GitHub"), "{said}");
    assert!(!w.gh.path().join("calls.log").exists());
}

#[test]
fn an_agent_with_and_without_the_git_hook_marks_once() {
    for git_hook in [true, false] {
        let w = World::new();
        if !git_hook {
            w.preci(&["remove", "git-hook"]);
        }
        let head = w.commit("a.txt", "a");
        let payload = json!({"tool_name": "Bash", "cwd": w.fx.dir.path(),
            "tool_input": {"command": "git push origin feat"}});
        let mut cmd = preci_testkit::preci_command();
        cmd.args(["hook", "claude", "pre-tool-use"]);
        let mut child = w
            .env(&mut cmd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(payload.to_string().as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", all(&out));
        assert_eq!(w.mark(&head).is_some(), !git_hook, "{}", all(&out));
        w.push(&["origin", "feat"]);
        assert!(w.mark(&head).is_some());
        let log = fs::read_to_string(w.gh.path().join("calls.log")).unwrap();
        assert_eq!(log.matches("variable set").count(), 1, "{log}");
    }
}

#[test]
fn old_marks_go_and_nothing_else_does() {
    let w = World::new();
    let head = w.commit("a.txt", "a");
    w.push(&["origin", "feat"]);
    let id = |c: &str| format!("PRECI_PASSED_{}", c.repeat(40));
    let now = "2999-01-01T00:00:00Z";
    let old = "2020-01-01T00:00:00Z";
    let list = json!({"total_count": 6, "variables": [
        {"name": format!("PRECI_PASSED_{head}"), "value": "push:refs/heads/feat:ci.yml/test;", "updated_at": old},
        {"name": id("a"), "value": "push:refs/heads/x:ci.yml/test;", "updated_at": old},
        {"name": id("b"), "value": "push:refs/heads/feat:ci.yml/test;", "updated_at": now},
        {"name": id("c"), "value": "push:refs/heads/x:ci.yml/test;", "updated_at": now},
        {"name": "PRECI_PASSED_BY_US", "value": "push:refs/heads/feat:", "updated_at": old},
        {"name": "DEPLOY", "value": "x", "updated_at": old},
    ]});
    fs::write(w.gh.path().join(VARIABLES), list.to_string()).unwrap();
    fs::write(w.gh.path().join("calls.log"), "").unwrap();
    let out = w.preci(&["hosted", "clean", "origin"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    let log = fs::read_to_string(w.gh.path().join("calls.log")).unwrap();
    let mut gone: Vec<&str> = log
        .lines()
        .filter_map(|l| l.strip_prefix("variable delete "))
        .collect();
    gone.sort_unstable();
    assert_eq!(
        gone,
        [
            format!("{} -R acme/app", id("a")),
            format!("{} -R acme/app", id("b"))
        ]
    );
}

/// GitHub checks a pull request together with the newest `main`, so the run here has to have it.
#[test]
fn only_a_commit_with_the_newest_main_is_marked() {
    let w = World::new();
    let first = w.commit("a.txt", "a");
    // Somebody pushed to `main`, and this clone doesn't have it.
    w.main_on_github(&"1".repeat(40));
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok && said.contains("git pull origin main"), "{said}");
    assert_eq!(w.marks(), 0, "{said}");

    // It is here, but not in the branch.
    w.git(&["checkout", "-q", "main"]);
    let newer = w.commit("theirs.txt", "x");
    w.main_on_github(&newer);
    w.git(&["checkout", "-q", "feat"]);
    w.commit("b.txt", "b");
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok && said.contains("git pull origin main"), "{said}");
    assert_eq!(w.marks(), 0, "{said}");

    // No clear answer is no yes.
    w.main_on_github("");
    w.commit("c.txt", "c");
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok && said.contains("GitHub runs all jobs"), "{said}");
    assert_eq!(w.marks(), 0, "{said}");

    w.main_on_github(&newer);
    w.git(&["merge", "-q", "--no-edit", "main"]);
    let (_, said) = w.push(&["origin", "feat"]);
    let head = w.git(&["rev-parse", "HEAD"]);
    assert!(w.mark(&head).is_some() && head != first, "{said}");
}

const WORKFLOW: &str = ".github/workflows/ci.yml";

fn strict(yes: bool) -> serde_json::Value {
    json!([{"type": "required_status_checks", "parameters": {
        "strict_required_status_checks_policy": yes,
        "required_status_checks": [{"context": "test"}]}}])
}

/// GitHub skips a job after a skipped one, unless its condition asks how the others ended.
#[test]
fn a_job_that_was_added_later_is_never_lost() {
    for (job, lost) in [
        (
            "  e2e:\n    needs: test\n    runs-on: ubuntu-latest\n    steps:\n      - run: make e2e\n",
            "e2e",
        ),
        // Through one that has the condition.
        (
            "  mid:\n    needs: test\n    if: ${{ !failure() && !cancelled() }}\n    runs-on: ubuntu-latest\n    steps:\n      - run: make mid\n  far:\n    needs: mid\n    runs-on: ubuntu-latest\n    steps:\n      - run: make far\n",
            "far",
        ),
    ] {
        let w = World::new();
        let text = w.read(WORKFLOW) + job;
        w.on_main(&[(WORKFLOW, &text)]);
        let (skipped, said) = w.pushed();
        assert_eq!(skipped, ["ci.yml/lint"], "{said}");
        assert!(
            said.contains(lost) && said.contains("preci hosted"),
            "{said}"
        );
    }
}

#[test]
fn a_prepared_job_that_runs_keeps_the_one_before_it() {
    let w = World::new();
    // `test` has no check here any more, and now waits for `lint`.
    let text = w
        .read(WORKFLOW)
        .replace("  test:\n", "  test:\n    needs: lint\n");
    let checks = "version: 1\nchecks:\n  lint:\n    run: [git, --version]\n";
    w.on_main(&[(WORKFLOW, &text), (".preci.yml", checks)]);
    let (skipped, said) = w.pushed();
    assert!(skipped.is_empty(), "{skipped:?} {said}");
}

/// The condition of the copy still asks for the job that it was copied from.
#[test]
fn a_copied_job_is_not_skipped_by_the_mark_of_another_one() {
    let w = World::new();
    let text = w.read(WORKFLOW);
    let from = text.find("  test:\n").unwrap();
    let to = text.find("  lint:\n").unwrap();
    let copy = text[from..to]
        .replace("  test:\n", "  test-integration:\n")
        .replace("git grep -q good -- code.txt", "make integration");
    w.on_main(&[(WORKFLOW, &format!("{text}{copy}"))]);
    let (skipped, said) = w.pushed();
    assert_eq!(skipped, ["ci.yml/lint"], "{said}");
    assert!(
        said.contains("test-integration") && said.contains("preci hosted"),
        "{said}"
    );

    // The whole file.
    let w = World::new();
    let copy = w
        .read(WORKFLOW)
        .replace("- run: git ", "- run: git  -c a.b=c ");
    w.on_main(&[(".github/workflows/ci2.yml", &copy)]);
    let (skipped, said) = w.pushed();
    assert!(skipped.is_empty(), "{skipped:?} {said}");
    assert!(said.contains("ci2.yml"), "{said}");
}

#[test]
fn a_condition_that_somebody_changed_gets_no_mark() {
    let w = World::new();
    let text = w
        .read(WORKFLOW)
        .replacen("run_attempt > 1", "run_attempt > 2", 1);
    w.on_main(&[(WORKFLOW, &text)]);
    let (skipped, said) = w.pushed();
    assert_eq!(skipped, ["ci.yml/lint"], "{said}");
    assert!(
        said.contains("ci.yml/test") && said.contains("preci hosted"),
        "{said}"
    );
}

#[test]
fn a_check_that_did_not_run_counts_only_when_the_files_are_the_reason() {
    for (when, counts) in [
        ("branch == \"main\"", false),
        (
            "files.exists(f, f.startsWith(\"src/\")) || branch == \"main\"",
            false,
        ),
        ("files.exists(f, f.startsWith(\"src/\"))", true),
    ] {
        let checks = CHECKS.replace("--version]\n", &format!("--version]\n    when: '{when}'\n"));
        let w = World::with(&checks, &CI.replace("RUNNER", runner()));
        let (skipped, said) = w.pushed();
        assert_eq!(
            skipped.contains(&"ci.yml/lint".to_string()),
            counts,
            "{when}: {said}"
        );
    }
}

/// A step gets a second line after a person said that the check stands in for it.
#[test]
fn a_claim_is_about_the_step_as_it_was() {
    let checks = CHECKS.replace(
        "[git, --version]\n",
        "[git, --version]\n    replaces: [\"ci.yml/lint: git --version\"]\n",
    );
    let w = World::with(&checks, &CI.replace("RUNNER", runner()));
    let text = w.read(WORKFLOW).replace(
        "- run: git --version\n",
        "- run: |\n          git --version\n          npm run e2e\n",
    );
    w.on_main(&[(WORKFLOW, &text)]);
    let (skipped, said) = w.pushed();
    assert_eq!(skipped, ["ci.yml/test"], "{said}");
}

/// On GitHub the first step ends red when `git` fails. Here only `tee` counts.
#[test]
fn a_step_whose_shell_is_stricter_is_another_check() {
    for (step, check, same) in [
        (
            "git --version | tee out.log\n        shell: bash",
            "git --version | tee out.log",
            false,
        ),
        (
            "git --version; echo done",
            "git --version; echo done",
            false,
        ),
        (
            "git --version; echo done",
            "|\n      set -e\n      git --version; echo done",
            true,
        ),
    ] {
        let checks = CHECKS.replace(
            "    run: [git, --version]\n",
            &format!("    shell: true\n    run: {check}\n"),
        );
        let start = World::new();
        let workflow = start
            .read(WORKFLOW)
            .replace("git --version", step)
            .replace(runner(), "ubuntu-latest");
        // The shell matters, not the system. So the text is judged as it would be on Linux.
        let config = preci_core::config::parse_config(&checks).unwrap();
        let plan = preci_discover::skip::read(Path::new("."), "ci.yml", &workflow)
            .unwrap()
            .plan(&config, preci_core::config::Os::Linux, "main");
        let lint = &plan.iter().find(|(id, _)| id == "lint").unwrap().1;
        let skipped = matches!(lint, preci_discover::skip::Planned::Skipped { .. });
        assert_eq!(skipped, same, "{step}: {lint:?}");
    }
}

/// `npm ci` fails there when only one of the two files changed, and nothing here would notice.
#[test]
fn a_changed_manifest_needs_the_install_on_github() {
    let ci = CI.replace("RUNNER", runner()).replace(
        "      - run: git --version\n",
        "      - run: npm ci\n      - run: git --version\n",
    );
    let w = World::with(CHECKS, &ci);
    let (skipped, said) = w.pushed();
    assert_eq!(skipped, ["ci.yml/test", "ci.yml/lint"], "{said}");
    w.fx.write("web/package.json", "{}");
    let head = w.commit("b.txt", "b");
    let (_, said) = w.push(&["origin", "feat"]);
    assert_eq!(w.skipped(&head, "push"), ["ci.yml/test"], "{said}");
    assert!(said.contains("web/package.json"), "{said}");
}

/// GitHub sets `CI` for every step, and tools do other things then.
#[test]
fn a_check_that_stands_in_for_a_job_runs_with_ci_set() {
    let ci = CI
        .replace("RUNNER", runner())
        .replace("git --version", "bash ci.sh");
    let checks = only_warns().replace("[git, --version]", "[bash, ci.sh]");
    let w = World::with(&checks, &ci);
    w.fx.write("ci.sh", "test \"$CI\" = true\n");
    let run = |w: &World| {
        let mut cmd = preci_testkit::preci_command();
        w.env(cmd.args(["run", "--only", "lint"]).env_remove("CI"))
            .output()
            .unwrap()
    };
    // The condition is what makes it a stand-in.
    let line = "${{ !contains(vars[format('PRECI_PASSED_{0}', github.sha)], 'x') }}";
    let text = ci.replace("  lint:\n", &format!("  lint:\n    if: {line}\n"));
    w.fx.write(WORKFLOW, &ci);
    let out = run(&w);
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    w.fx.write(WORKFLOW, &text);
    let out = run(&w);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    // Without the condition the pass from before is about something else.
    w.fx.write(WORKFLOW, &ci);
    let out = run(&w);
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
}

#[test]
fn a_workflow_that_another_one_waits_for_gets_no_mark() {
    let w = World::new();
    let after = "name: Preview\non:\n  workflow_run:\n    workflows: [CI]\njobs: {}\n";
    w.on_main(&[(".github/workflows/preview.yml", after)]);
    let (skipped, said) = w.pushed();
    assert!(
        skipped.is_empty() && said.contains("Preview"),
        "{skipped:?} {said}"
    );
}

#[test]
fn a_check_that_passed_only_on_a_second_try_is_not_marked() {
    let junit = |inner: &str| {
        format!(
            "<testsuites><testsuite name=\"s\" tests=\"1\"><testcase classname=\"a\" name=\"b\">{inner}</testcase></testsuite></testsuites>"
        )
    };
    let checks = CHECKS.replace(
        "    run: [git, --version]\n",
        "    kind: test\n    run: [bash, ci.sh]\n    rerun_failed: 1\n    report: { format: junit, path: .preci/out/j.xml }\n",
    );
    let ci = CI
        .replace("RUNNER", runner())
        .replace("git --version", "bash ci.sh");
    let w = World::with(&checks, &ci);
    let script = "if [ -e .git/again ]; then cp .git/good.xml .preci/out/j.xml; exit 0; fi\ntouch .git/again\ncp .git/bad.xml .preci/out/j.xml\nexit 1\n";
    w.fx.write(".git/good.xml", &junit(""));
    w.fx.write(
        ".git/bad.xml",
        &junit("<failure message=\"no\">x</failure>"),
    );
    w.on_main(&[("ci.sh", script), (".gitignore", ".preci/\n")]);
    let (skipped, said) = w.pushed();
    assert_eq!(skipped, ["ci.yml/test"], "{said}");
    assert!(said.contains("second try"), "{said}");
}

#[test]
fn pull_requests_run_unless_main_wants_branches_that_are_up_to_date() {
    for (rules, skips) in [
        (Some(strict(true)), true),
        (Some(strict(false)), false),
        (Some(json!([])), false),
        // No answer is no yes.
        (None, false),
    ] {
        let w = World::new();
        if let Some(rules) = &rules {
            w.rules(rules.clone());
        }
        let head = w.commit("a.txt", "a");
        let (_, said) = w.push(&["origin", "feat"]);
        assert_eq!(
            w.skipped(&head, "push"),
            ["ci.yml/test", "ci.yml/lint"],
            "{said}"
        );
        let pull = w.skipped(&head, "pull_request");
        assert_eq!(!pull.is_empty(), skips, "{rules:?}: {pull:?} {said}");
        assert_eq!(
            said.contains("A pull request runs them all"),
            !skips,
            "{said}"
        );
    }
}

/// Only what is on `main` counts, as for everything else in that file.
#[test]
fn the_choice_to_skip_pull_requests_is_in_the_checks_file() {
    let checks = CHECKS.replace("version: 1\n", "version: 1\nhosted_pull_requests: skip\n");
    let w = World::with(&checks, &CI.replace("RUNNER", runner()));
    let head = w.commit("a.txt", "a");
    let (_, said) = w.push(&["origin", "feat"]);
    let value = w.mark(&head).unwrap_or_default();
    assert!(
        value.contains("push:refs/heads/feat:ci.yml/test;"),
        "{value} {said}"
    );
    assert!(
        value.contains("pull_request:feat:ci.yml/test;"),
        "{value} {said}"
    );

    let w = World::with(&only_warns(), &CI.replace("RUNNER", runner()));
    let more = only_warns() + "hosted_pull_requests: skip\n";
    w.commit(".preci.yml", &more);
    let (_, said) = w.push(&["origin", "feat"]);
    assert_eq!(w.marks(), 0, "{said}");
}

/// A pull request that opens after `main` moved is another merge than the one that was checked.
#[test]
fn before_a_pull_request_the_mark_is_looked_at_again() {
    let checks = CHECKS.replace("version: 1\n", "version: 1\nhosted_pull_requests: skip\n");
    let start = || {
        let w = World::with(&checks, &CI.replace("RUNNER", runner()));
        let head = w.commit("a.txt", "a");
        w.push(&["origin", "feat"]);
        assert!(!w.skipped(&head, "pull_request").is_empty());
        (w, head)
    };
    let create = "gh pr create --fill";
    // `main` is as it was.
    let (w, head) = start();
    w.agent(create);
    assert!(!w.skipped(&head, "pull_request").is_empty());
    // It moved, or nobody can tell.
    for tip in ["1".repeat(40), String::new()] {
        let (w, head) = start();
        w.main_on_github(&tip);
        let said = w.agent(create);
        assert!(w.skipped(&head, "pull_request").is_empty(), "{said}");
        assert_eq!(
            w.skipped(&head, "push"),
            ["ci.yml/test", "ci.yml/lint"],
            "{said}"
        );
        assert!(said.contains("pull request"), "{said}");
    }
    // It could not be taken out: the command is held once, with the reason and what to do.
    let (w, head) = start();
    w.main_on_github(&"1".repeat(40));
    fs::write(w.gh.path().join("variable_set.err"), "HTTP 500: no").unwrap();
    let delete = format!("gh variable delete PRECI_PASSED_{head}");
    let (code, said) = w.agent_exits(create);
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains(&delete) && said.contains("again"), "{said}");
    let (code, said) = w.agent_exits(create);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains(&delete), "{said}");
}

/// A pull request is about what was pushed, and there may be a newer commit here.
#[test]
fn a_pull_request_is_about_the_commit_that_was_pushed() {
    let checks = CHECKS.replace("version: 1\n", "version: 1\nhosted_pull_requests: skip\n");
    let w = World::with(&checks, &CI.replace("RUNNER", runner()));
    let pushed = w.commit("a.txt", "a");
    w.push(&["origin", "feat"]);
    assert!(!w.skipped(&pushed, "pull_request").is_empty());
    w.commit("b.txt", "b");
    w.main_on_github(&"1".repeat(40));
    let said = w.agent("gh pr create --fill");
    assert!(w.skipped(&pushed, "pull_request").is_empty(), "{said}");
    assert!(said.contains("pull request"), "{said}");
}

/// The first look said yes, and the commit never arrived. The second one says no.
#[test]
fn an_old_mark_goes_when_github_has_to_run_everything() {
    let checks = CHECKS.replace(
        "version: 1\n",
        "version: 1\nmode: warn\nhosted_pull_requests: skip\n",
    );
    let start = || World::with(&checks, &CI.replace("RUNNER", runner()));
    // `main` moved.
    let w = start();
    let head = w.marked_but_not_there();
    w.main_on_github(&"1".repeat(40));
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok && said.contains("GitHub runs all jobs"), "{said}");
    assert_eq!(w.mark(&head), None, "{said}");

    // Something isn't committed.
    let w = start();
    let head = w.marked_but_not_there();
    w.fx.write("new.txt", "x");
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok, "{said}");
    assert_eq!(w.mark(&head), None, "{said}");

    // An agent, without the git hook: the command does more than push.
    let w = start();
    let head = w.marked_but_not_there();
    w.preci(&["remove", "git-hook"]);
    let said = w.agent("git add -A && git push origin feat");
    assert!(said.contains("GitHub runs all jobs"), "{said}");
    assert_eq!(w.mark(&head), None, "{said}");

    // The checks fail now, and `mode: warn` lets the push go on.
    let flaky = checks.replace("[git, --version]", "[bash, -c, \"test ! -e .git/broken\"]");
    let w = World::with(&flaky, &CI.replace("RUNNER", runner()));
    let head = w.marked_but_not_there();
    w.fx.write(".git/broken", "");
    let runs = w.fx.repo.common_dir.join("preci");
    assert!(runs.exists());
    w.preci(&["run", "--fresh"]);
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok, "{said}");
    assert_eq!(w.mark(&head), None, "{said}");
}

#[test]
fn an_old_mark_that_stays_is_named() {
    let w = World::new();
    let head = w.marked_but_not_there();
    w.main_on_github(&"1".repeat(40));
    fs::write(w.gh.path().join("variable_delete.err"), "HTTP 502: no").unwrap();
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok, "{said}");
    assert!(
        said.contains(&format!(
            "gh variable delete PRECI_PASSED_{head} -R acme/app"
        )),
        "{said}"
    );
}

impl FailingGit {
    /// Every call that has `text` in it ends with `answer`.
    fn on(text: &str, answer: (i32, &str)) -> FailingGit {
        let git = FailingGit::new(0, answer);
        std::fs::write(git.0.path().join("fail-on"), text).unwrap();
        git
    }
}

/// The checks passed, the push didn't arrive, and now they fail. `mode: warn` lets such a push go, but
/// GitHub must not skip what fails.
fn marked_and_now_red() -> (World, String) {
    let checks = CHECKS
        .replace("version: 1\n", "version: 1\nmode: warn\n")
        .replace("[git, --version]", "[bash, -c, \"test ! -e .git/broken\"]");
    let w = World::with(&checks, &CI.replace("RUNNER", runner()));
    let head = w.marked_but_not_there();
    w.fx.write(".git/broken", "");
    w.preci(&["run", "--fresh"]);
    (w, head)
}

#[test]
fn an_old_mark_that_nobody_can_look_for_holds_the_push() {
    let (w, head) = marked_and_now_red();
    let git = FailingGit::on(".github/workflows/", (128, "fatal: Permission denied"));
    for who in ["git", "claude"] {
        if who == "claude" {
            w.preci(&["remove", "git-hook"]);
        }
        let (code, said) = w.hook(who, &head, &git);
        assert_ne!(code, Some(0), "{who}: {said}");
        assert!(said.contains("GitHub"), "{who}: {said}");
        assert!(said.contains("Permission denied"), "{who}: {said}");
        assert!(!said.contains(".."), "{who}: {said}");
        assert!(w.mark(&head).is_some(), "{who}");
    }
    // Once more is enough when it was only for a moment, and then the mark is gone.
    let git = FailingGit::new(0, (0, ""));
    let (code, said) = w.hook("claude", &head, &git);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(w.mark(&head), None, "{said}");
}

#[cfg(debug_assertions)] // the freeze hook is for debug builds only (R7)
#[test]
fn a_git_that_stays_frozen_at_the_old_mark_holds_the_push() {
    let (w, head) = marked_and_now_red();
    let git = FailingGit::new(0, (0, ""));
    let frozen = [
        ("PRECI_TEST_FREEZE_GIT", "ls-tree --name-only:99"),
        ("PRECI_TEST_FROZEN_MS", "500"),
    ];
    for who in ["git", "claude"] {
        if who == "claude" {
            w.preci(&["remove", "git-hook"]);
        }
        let (code, said) = w.hook_with(who, &head, &git, &frozen);
        assert_ne!(code, Some(0), "{who}: {said}");
        assert!(said.contains("never started"), "{who}: {said}");
        assert!(w.mark(&head).is_some(), "{who}");
    }
}

/// git says the same about a commit that isn't there and about one whose pack is locked.
#[test]
fn only_a_commit_that_is_surely_not_here_has_no_old_mark() {
    use std::io::Write;
    let w = World::new();
    // Of another branch: about those of this one there are earlier questions.
    w.git(&["checkout", "-q", "-b", "side"]);
    let commit = w.commit("a.txt", "a");
    w.git(&["checkout", "-q", "-"]);
    let git = FailingGit::new(0, (0, ""));
    let (code, said) = w.hook("git", &"1".repeat(40), &git);
    assert_eq!(code, Some(0), "{said}");

    let objects = w.fx.dir.path().join(".git/objects");
    let mut pack = preci_testkit::sandboxed("git");
    let mut pack = w
        .env(pack.args(["pack-objects", "-q", ".git/objects/pack/pack"]))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = pack.stdin.take().unwrap();
    stdin.write_all(format!("{commit}\n").as_bytes()).unwrap();
    drop(stdin);
    assert!(pack.wait().unwrap().success());
    fs::remove_file(objects.join(&commit[..2]).join(&commit[2..])).unwrap();
    let packs = fs::read_dir(objects.join("pack")).unwrap().flatten();
    let files: Vec<_> = packs.map(|f| f.path()).collect();
    let of = |end: &str| {
        files
            .iter()
            .find(|f| f.extension().is_some_and(|e| e == end))
    };
    for end in ["idx", "pack"] {
        let _held = preci_testkit::hold(of(end).unwrap());
        let (code, said) = w.hook("git", &commit, &git);
        assert_eq!(code, Some(1), "{end}: {said}");
        assert!(said.contains("an old mark"), "{end}: {said}");
    }
    let (code, said) = w.hook("git", &commit, &git);
    assert_eq!(code, Some(0), "{said}");
}

#[test]
fn an_old_mark_that_stays_holds_a_push_that_did_not_pass() {
    let (w, head) = marked_and_now_red();
    fs::write(w.gh.path().join("variable_delete.err"), "HTTP 502: no").unwrap();
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(!ok, "{said}");
    let next = format!("gh variable delete PRECI_PASSED_{head} -R acme/app");
    assert!(said.contains(&next), "{said}");
    fs::remove_file(w.gh.path().join("variable_delete.err")).unwrap();
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok, "{said}");
    assert_eq!(w.mark(&head), None, "{said}");
}

/// `gh` had sent the mark when the time was up.
#[test]
fn a_mark_that_arrives_late_is_looked_at_again() {
    let w = World::new();
    w.remote_refuses(true);
    let head = w.commit("a.txt", "a");
    fs::write(w.gh.path().join("late"), "120000").unwrap();
    let mut push = preci_testkit::sandboxed("git");
    let out = w
        .env(push.args(["push", "origin", "feat"]))
        .env("PRECI_TEST_MARK_MS", "20000")
        .output()
        .unwrap();
    let said = all(&out);
    assert!(w.mark(&head).is_some(), "{said}");
    assert!(said.contains("may still arrive"), "{said}");
    fs::remove_file(w.gh.path().join("late")).unwrap();
    w.remote_refuses(false);
    w.main_on_github(&"1".repeat(40));
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok && said.contains("GitHub runs all jobs"), "{said}");
    assert_eq!(w.mark(&head), None, "{said}");
}

/// The two that the second review got a mark for.
#[test]
fn a_job_that_does_something_else_on_github_gets_no_mark() {
    for (step, word) in [
        (
            "      - uses: actions/checkout@v4\n        with: {ref: develop, repository: acme/other}\n      - run: git --version\n",
            "`ref`",
        ),
        (
            "      - run: git --version\n        env: {MODE: \"${{ runner.os == 'Windows' && 'x' || '' }}\"}\n",
            "MODE",
        ),
    ] {
        let w = World::new();
        let text = w
            .read(WORKFLOW)
            .replace("      - run: git --version\n", step);
        w.on_main(&[(WORKFLOW, &text)]);
        let (skipped, said) = w.pushed();
        assert_eq!(skipped, ["ci.yml/test"], "{said}");
        assert!(said.contains(word), "{said}");
    }
}

/// `requirements/dev.txt` names another file, and that one changed.
#[test]
fn a_changed_file_that_another_requirements_file_names_needs_the_install() {
    // With the conditions that preci wrote before the install was there.
    let with = |install: &str| {
        prepared(&CI.replace("RUNNER", runner()), CHECKS).replace(
            "      - run: git --version\n",
            &format!("      - run: {install}\n      - run: git --version\n"),
        )
    };
    let w = World::new();
    let text = prepared(&CI.replace("RUNNER", runner()), CHECKS).replace(
        "      - run: git --version\n",
        "      - run: pip install -r requirements/dev.txt\n      - run: git --version\n",
    );
    w.on_main(&[
        (WORKFLOW, &text),
        (
            "requirements/dev.txt",
            "-r base.txt\n-c ../limits.txt\npytest\n",
        ),
        (
            "requirements/base.txt",
            "--requirement=more/deep.txt\nflask\n",
        ),
        ("requirements/more/deep.txt", "x\n"),
        ("limits.txt", "flask<9\n"),
        ("requirements/other.txt", "y\n"),
    ]);
    for (file, runs) in [
        ("requirements/base.txt", true),
        ("requirements/more/deep.txt", true),
        ("limits.txt", true),
        ("notes.md", false),
    ] {
        w.git(&["checkout", "-q", "-B", "feat", "main"]);
        let before = w.read_or_empty(file);
        let head = w.commit(file, &format!("{before}no-such-package\n"));
        let (ok, said) = w.push(&["-f", "origin", "feat"]);
        assert!(ok, "{said}");
        let lint = w.skipped(&head, "push").contains(&"ci.yml/lint".into());
        assert_eq!(lint, !runs, "{file}: {said}");
        assert!(!runs || said.contains(file), "{file}: {said}");
    }
    // Nobody can follow these.
    for install in [
        "pip install -r not-there.txt",
        "pip install -r https://example.com/r.txt",
        "cd x && pip install -r dev.txt",
    ] {
        let w = World::new();
        w.on_main(&[(WORKFLOW, &with(install))]);
        let (skipped, said) = w.pushed();
        assert_eq!(skipped, ["ci.yml/test"], "{install}: {said}");
        assert!(said.contains("ci.yml/lint` runs, because"), "{said}");
    }
}

/// GitHub calls a workflow without a name by its path.
#[test]
fn a_follower_can_name_the_path_of_a_workflow() {
    let w = World::with(
        CHECKS,
        &CI.replace("RUNNER", runner()).replace("name: CI\n", ""),
    );
    let after = "name: Preview\non:\n  workflow_run:\n    workflows: ['.github/workflows/ci.yml']\njobs: {}\n";
    w.on_main(&[(".github/workflows/preview.yml", after)]);
    let (skipped, said) = w.pushed();
    assert!(
        skipped.is_empty() && said.contains("Preview"),
        "{skipped:?} {said}"
    );
}

/// Above 256 KB in all, GitHub leaves out the variables that come last in the alphabet, whoever
/// they belong to.
#[test]
fn the_marks_never_fill_the_space_for_variables() {
    let w = World::new();
    let head = w.commit("a.txt", "a");
    w.push(&["origin", "feat"]);
    let run = |own: usize, marks: usize, size: usize| {
        let mut all = vec![
            json!({"name": format!("PRECI_PASSED_{head}"), "value": w.mark(&head).unwrap(), "updated_at": "2999-01-02T00:00:00Z"}),
            json!({"name": "ZEBRA", "value": "z".repeat(own), "updated_at": "2020-01-01T00:00:00Z"}),
        ];
        for i in 0..marks {
            let start = "push:refs/heads/x:ci.yml/test;";
            all.push(json!({"name": format!("PRECI_PASSED_{i:040x}"), "value": start.repeat(size / start.len()),
                "updated_at": format!("2999-01-01T00:{:02}:{:02}Z", i / 60, i % 60)}));
        }
        for (page, part) in all.chunks(30).enumerate() {
            let file = format!(
                "repos_acme_app_actions_variables_per_page_30_page_{}",
                page + 1
            );
            let list = json!({"total_count": all.len(), "variables": part});
            fs::write(w.gh.path().join(file), list.to_string()).unwrap();
        }
        // One page more, if the last one is full.
        let next = format!(
            "repos_acme_app_actions_variables_per_page_30_page_{}",
            all.len().div_ceil(30) + 1
        );
        fs::write(w.gh.path().join(next), json!({"variables": []}).to_string()).unwrap();
        fs::write(w.gh.path().join("calls.log"), "").unwrap();
        let out = w.preci(&["hosted", "clean", "origin"]);
        assert_eq!(out.status.code(), Some(0), "{}", said_by(&out));
        let log = fs::read_to_string(w.gh.path().join("calls.log")).unwrap();
        let gone: Vec<String> = log
            .lines()
            .filter_map(|l| l.strip_prefix("variable delete PRECI_PASSED_"))
            .map(|l| l.split(' ').next().unwrap().to_string())
            .collect();
        let left = all.iter().filter(|v| {
            !gone
                .iter()
                .any(|g| v["name"].as_str().unwrap().ends_with(g.as_str()))
        });
        let sum: usize = left
            .map(|v| v["name"].as_str().unwrap().len() + v["value"].as_str().unwrap().len())
            .sum();
        (gone, sum)
    };
    // 60 marks of 6 KB would be 360 KB. The oldest go.
    let (gone, sum) = run(1000, 60, 6000);
    assert!(sum < 128 * 1024, "{sum}");
    assert!(gone.contains(&format!("{:040x}", 0)), "{gone:?}");
    assert!(!gone.contains(&format!("{:040x}", 59)), "{gone:?}");
    // The variables of the repo come first.
    let (_, sum) = run(180 * 1024, 20, 3000);
    assert!(sum < 200 * 1024, "{sum}");
    // Few and small ones stay.
    let (gone, _) = run(1000, 20, 300);
    assert!(gone.is_empty(), "{gone:?}");
}

/// A checkout on GitHub doesn't get either, and the check here saw them.
#[test]
fn a_commit_with_a_submodule_or_large_files_gets_no_mark() {
    for (what, word) in [("submodule", "`sub`"), ("lfs", "assets/.gitattributes")] {
        let w = World::new();
        if what == "lfs" {
            w.on_main(&[(
                "assets/.gitattributes",
                "*.bin filter=lfs diff=lfs merge=lfs -text\n",
            )]);
        }
        fs::create_dir_all(w.fx.dir.path().join("sub")).unwrap();
        w.fx.write("a.txt", "a");
        w.git(&["add", "a.txt"]);
        if what == "submodule" {
            let id = w.git(&["rev-parse", "HEAD"]);
            let entry = format!("160000,{id},sub");
            w.git(&["update-index", "--add", "--cacheinfo", &entry]);
        }
        w.git(&["commit", "-q", "-m", "change"]);
        let head = w.git(&["rev-parse", "HEAD"]);
        let (ok, said) = w.push(&["origin", "feat"]);
        assert!(ok && said.contains(word), "{what}: {said}");
        assert_eq!(w.mark(&head), None, "{what}: {said}");
        // The plan offers nothing that never works.
        let mut cmd = preci_testkit::preci_command();
        cmd.args(["hosted", "--agent"]);
        let plan = all(&w.env(&mut cmd).output().unwrap());
        assert!(
            !plan.contains("skipped_after_a_pass_here\",\"versions") && plan.contains(word),
            "{plan}"
        );
    }
}

/// The push and the pull request belong to the same workflow and commit. When GitHub looks only at the
/// newest of the two runs, the skipped one could hide that the full one failed.
#[test]
fn the_run_of_a_push_is_skipped_only_without_an_open_pull_request() {
    const PULLS: &str = "repos_acme_app_pulls_state_open_head_acme_feat_per_page_100";
    let checks = CHECKS.replace("version: 1\n", "version: 1\nhosted_pull_requests: skip\n");
    for (answer, checks, skips) in [
        (Some("[]"), CHECKS, true),
        (Some("[{\"number\": 7}]"), CHECKS, false),
        // No answer is no yes.
        (None, CHECKS, false),
        (Some("{}"), CHECKS, false),
        // Then the pull request is skipped, too, and nothing hides anything.
        (
            Some("[{\"number\": 7, \"base\": {\"ref\": \"main\"}}]"),
            checks.as_str(),
            true,
        ),
    ] {
        let w = World::with(checks, &CI.replace("RUNNER", runner()));
        match answer {
            Some(answer) => fs::write(w.gh.path().join(PULLS), answer).unwrap(),
            None => fs::write(w.gh.path().join(format!("{PULLS}.err")), "HTTP 500").unwrap(),
        }
        let (skipped, said) = w.pushed();
        assert_eq!(!skipped.is_empty(), skips, "{answer:?}: {said}");
        assert!(skips || said.contains("pull request"), "{said}");
    }
}

/// A pull request to another branch than the default one always runs in full.
#[test]
fn a_pull_request_to_another_branch_keeps_the_run_of_the_push() {
    const PULLS: &str = "repos_acme_app_pulls_state_open_head_acme_feat_per_page_100";
    let pulls = |bases: &[&str]| {
        let all: Vec<_> = bases.iter().map(|b| json!({"base": {"ref": b}})).collect();
        Some(json!(all).to_string())
    };
    let skip = CHECKS.replace("version: 1\n", "version: 1\nhosted_pull_requests: skip\n");
    let every = CI.replace(
        "on: [push, pull_request]",
        "on:\n  push:\n    branches: ['**']\n  pull_request:",
    );
    for (checks, workflow, rule) in [(skip.as_str(), every.as_str(), false), (CHECKS, CI, true)] {
        let w = World::with(checks, &workflow.replace("RUNNER", runner()));
        // It was turned on after the file was written.
        w.rules(strict(rule));
        for (nth, (answer, skips)) in [
            (pulls(&["main"]), true),
            (pulls(&["release"]), false),
            (pulls(&["main", "release"]), false),
            // There can be more than GitHub names at once.
            (pulls(&["main"; 100]), false),
            (Some("[{}]".into()), false),
            (None, false),
            (pulls(&[]), true),
        ]
        .into_iter()
        .enumerate()
        {
            let error = w.gh.path().join(format!("{PULLS}.err"));
            let _ = fs::remove_file(&error);
            match &answer {
                Some(answer) => fs::write(w.gh.path().join(PULLS), answer).unwrap(),
                None => fs::write(error, "HTTP 500").unwrap(),
            }
            let head = w.commit(&format!("{nth}.txt"), "a");
            let (ok, said) = w.push(&["origin", "feat"]);
            assert!(ok, "{said}");
            let skipped = w.skipped(&head, "push");
            assert_eq!(!skipped.is_empty(), skips, "{rule} {answer:?}: {said}");
            assert!(skips || said.contains("pull request"), "{said}");
        }
    }
}

/// The three commands of the third review that a job was marked with.
#[test]
fn a_step_that_only_looks_like_glue_keeps_its_job() {
    for step in [
        "sha256sum -c sums.txt",
        "ls dist/index.js",
        "pip install packages/core",
    ] {
        let w = World::new();
        let text = w.read(WORKFLOW).replace(
            "      - run: git --version\n",
            &format!("      - run: git --version\n      - run: {step}\n"),
        );
        w.on_main(&[(WORKFLOW, &text)]);
        let (skipped, said) = w.pushed();
        assert_eq!(skipped, ["ci.yml/test"], "{step}: {said}");
        assert!(said.contains(step), "{said}");
    }
}
