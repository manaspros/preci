//! A push that was checked here makes GitHub skip exactly the jobs whose checks passed. Real
//! pushes, to a local bare repo, and only the stub `gh`.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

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
    match std::env::consts::OS {
        "windows" => "windows-latest",
        "macos" => "macos-latest",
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

    /// What the hook of an agent says before `command`.
    fn agent(&self, command: &str) -> String {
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
        assert_eq!(out.status.code(), Some(0), "{}", all(&out));
        all(&out)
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
    let here = match std::env::consts::OS {
        "windows" => preci_core::config::Os::Windows,
        "macos" => preci_core::config::Os::Macos,
        _ => preci_core::config::Os::Linux,
    };
    let file = skip::read(Path::new("."), "ci.yml", workflow).unwrap();
    file.edit(workflow, &file.plan(&config, here, "main"), "main")
        .unwrap()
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
        let value =
            fs::read_to_string(w.gh.path().join(format!("PRECI_PASSED_{head}.var"))).unwrap();
        let file = format!("repos_acme_app_actions_variables_PRECI_PASSED_{head}");
        fs::write(w.gh.path().join(file), json!({"value": value}).to_string()).unwrap();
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
    // It could not be taken out: that is said, with the command.
    let (w, head) = start();
    w.main_on_github(&"1".repeat(40));
    fs::write(w.gh.path().join("variable_set.err"), "HTTP 500: no").unwrap();
    let said = w.agent(create);
    assert!(
        said.contains(&format!("gh variable delete PRECI_PASSED_{head}")),
        "{said}"
    );
}
