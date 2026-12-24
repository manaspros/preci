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
            .env("PRECI_TEST_GH", preci_stubs::gh_path());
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
        Some("refs/heads/feat:ci.yml/test;refs/heads/feat:ci.yml/lint;"),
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
        Some("refs/heads/feat:ci.yml/test;"),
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
    fs::write(w.gh.path().join("slow"), "900000").unwrap();
    w.commit("a.txt", "a");
    let started = std::time::Instant::now();
    let (ok, said) = w.push(&["origin", "feat"]);
    assert!(ok && said.contains("GitHub runs all jobs"), "{said}");
    // The stub would take 15 minutes. The checks of this push may be slow on a busy computer.
    assert!(started.elapsed().as_secs() < 300, "{:?}", started.elapsed());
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
        {"name": format!("PRECI_PASSED_{head}"), "value": "refs/heads/feat:ci.yml/test;", "updated_at": old},
        {"name": id("a"), "value": "refs/heads/x:ci.yml/test;", "updated_at": old},
        {"name": id("b"), "value": "refs/heads/feat:ci.yml/test;", "updated_at": now},
        {"name": id("c"), "value": "refs/heads/x:ci.yml/test;", "updated_at": now},
        {"name": "PRECI_PASSED_BY_US", "value": "refs/heads/feat:", "updated_at": old},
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
