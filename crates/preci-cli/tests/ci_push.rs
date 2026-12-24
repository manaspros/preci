//! Pushes that change only CI files go ahead without running the checks. Everything else is
//! checked with the definition that is on the base branch.
#![cfg(debug_assertions)]

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use preci_testkit::{fake_tool_path, preci_command, sandboxed};
use tempfile::TempDir;

const WORKFLOW: &str = ".github/workflows/ci.yml";

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// One check that ends with this code.
fn config(exit: i32) -> String {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    format!("version: 1\nchecks:\n  unit: {{ run: [\"{tool}\", \"--exit\", \"{exit}\"] }}\n")
}

struct Repo {
    tmp: TempDir,
}

impl Repo {
    /// `main` is on the remote and its check fails, so a push that goes ahead was not checked.
    fn new() -> Repo {
        Repo::with(&[(".preci.yml", &config(1)), ("src/a.txt", "a\n")])
    }

    fn with(files: &[(&str, &str)]) -> Repo {
        let r = Repo {
            tmp: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(r.root()).unwrap();
        r.git(&["init", "-q", "-b", "main"]);
        r.git(&["config", "core.autocrlf", "false"]);
        r.git(&["config", "user.name", "t"]);
        r.git(&["config", "user.email", "t@example.com"]);
        r.git(&["config", "commit.gpgsign", "false"]);
        r.git(&["remote", "add", "origin", "file:///nowhere/app.git"]);
        for (path, text) in files {
            r.write(path, text);
        }
        r.commit();
        r.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        r.git(&["checkout", "-q", "-b", "change"]);
        r
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().join("app")
    }

    fn git(&self, args: &[&str]) -> String {
        let out = sandboxed("git")
            .arg("-C")
            .arg(self.root())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "x"]);
    }

    fn preci(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        cmd.args(args)
            .current_dir(self.root())
            .env("PRECI_CONFIG_DIR", self.tmp.path().join("config"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn feed(mut cmd: Command, stdin: &str) -> Output {
        let mut child = cmd.spawn().unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(stdin.as_bytes()).unwrap();
        drop(pipe);
        child.wait_with_output().unwrap()
    }

    /// `git push`, as git's own hook sees it.
    fn git_push(&self) -> Output {
        let head = self.git(&["rev-parse", "HEAD"]);
        let refs = format!(
            "refs/heads/change {head} refs/heads/change {}\n",
            "0".repeat(40)
        );
        Repo::feed(
            self.preci(&["hook", "git", "pre-push", "origin", "x"]),
            &refs,
        )
    }

    /// `command`, as an agent's hook sees it.
    fn agent(&self, command: &str) -> Output {
        let payload = serde_json::json!({
            "tool_name": "Bash",
            "tool_input": {"command": command},
            "cwd": self.root(),
        });
        let cmd = self.preci(&["hook", "claude", "pre-tool-use"]);
        Repo::feed(cmd, &payload.to_string())
    }

    fn runs(&self) -> usize {
        let runs = self.root().join(".git/preci/runs");
        fs::read_dir(runs).map_or(0, Iterator::count)
    }

    #[track_caller]
    fn goes_ahead(&self, file: &str) {
        for out in [self.git_push(), self.agent("git push")] {
            let said = text(&out);
            assert_eq!(out.status.code(), Some(0), "{said}");
            assert!(said.contains(file), "{said}");
            assert!(said.contains("did not run"), "{said}");
            assert!(said.contains("counts once"), "{said}");
        }
        assert_eq!(self.runs(), 0);
    }

    #[track_caller]
    fn is_checked(&self) {
        let out = self.git_push();
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        let out = self.agent("git push");
        assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    }
}

#[test]
fn only_the_config_or_a_workflow_goes_ahead() {
    let r = Repo::new();
    r.write(".preci.yml", &config(0));
    r.commit();
    r.goes_ahead(".preci.yml");
    r.write(WORKFLOW, "on: push\n");
    r.commit();
    r.goes_ahead(WORKFLOW);
}

#[test]
fn the_guard_still_names_what_the_change_weakens() {
    let r = Repo::new();
    r.write(".preci.yml", "version: 1\nmode: warn\n");
    r.commit();
    let said = text(&r.git_push());
    assert!(said.contains("guard"), "{said}");
}

#[test]
fn anything_else_in_the_push_is_checked() {
    let r = Repo::new();
    r.write(WORKFLOW, "on: push\n");
    r.write("src/a.txt", "b\n");
    r.commit();
    r.is_checked();
    // In another commit of the push, too.
    let r = Repo::new();
    r.write("src/a.txt", "b\n");
    r.commit();
    r.write(WORKFLOW, "on: push\n");
    r.commit();
    r.is_checked();
}

#[test]
fn a_file_that_moves_in_or_out_is_a_change_to_the_other_place() {
    let r = Repo::with(&[(".preci.yml", &config(1)), ("src/ci.yml", "on: push\n")]);
    fs::create_dir_all(r.root().join(".github/workflows")).unwrap();
    r.git(&["config", "diff.renames", "true"]);
    r.git(&["mv", "src/ci.yml", WORKFLOW]);
    r.commit();
    r.is_checked();

    let r = Repo::with(&[(".preci.yml", &config(1)), (WORKFLOW, "on: push\n")]);
    r.git(&["mv", WORKFLOW, "ci.yml"]);
    r.commit();
    r.is_checked();
}

#[test]
fn what_only_looks_like_a_ci_file_is_checked() {
    for path in [
        "sub/.preci.yml",
        ".github/workflows/build.sh",
        ".github/workflows/sub/ci.yml",
        ".github/actions/x/action.yml",
        "org.yml",
        "repos/app.yml",
    ] {
        let r = Repo::new();
        r.write(path, "name: x\n");
        r.commit();
        r.is_checked();
    }
}

#[test]
fn a_link_in_place_of_a_ci_file_is_checked() {
    let r = Repo::new();
    r.write("target", "src/a.txt");
    let id = r.git(&["hash-object", "-w", "target"]);
    fs::remove_file(r.root().join("target")).unwrap();
    let entry = format!("120000,{id},{WORKFLOW}");
    r.git(&["update-index", "--add", "--cacheinfo", &entry]);
    r.git(&["commit", "-q", "-m", "x"]);
    r.git(&["checkout", "-q", "-f"]);
    r.is_checked();
}

#[test]
fn the_files_of_a_central_repo_are_ci_files_there() {
    let r = Repo::with(&[(".preci.yml", &config(1)), ("org.yml", "name: acme\n")]);
    r.write("teams/web.yml", "repos: [app]\n");
    r.commit();
    r.goes_ahead("teams/web.yml");
    r.write("docs/x.yml", "a: b\n");
    r.commit();
    r.is_checked();
}

#[test]
fn an_agent_that_commits_in_the_same_command_is_checked() {
    let r = Repo::new();
    r.write(WORKFLOW, "on: push\n");
    r.commit();
    r.write("src/a.txt", "b\n");
    let out = r.agent("git commit -qam y && git push");
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
}

#[test]
fn a_config_with_a_mistake_does_not_go_ahead() {
    let r = Repo::new();
    r.write(".preci.yml", "version: 1\nchekcs: {}\n");
    r.commit();
    r.is_checked();

    // Neither do the approved checks hide it when they pass.
    let r = Repo::with(&[(".preci.yml", &config(0)), ("src/a.txt", "a\n")]);
    r.write(".preci.yml", "version: 1\nchekcs: {}\n");
    r.write("src/a.txt", "b\n");
    r.commit();
    r.is_checked();
    for out in [r.git_push(), r.agent("git push")] {
        assert!(text(&out).contains("chekcs"), "{}", text(&out));
    }

    // An edit that is not in the push is not its problem. The guard would hold it for that edit.
    let warns = config(0) + "guard: warn\n";
    let r = Repo::with(&[(".preci.yml", &warns), ("src/a.txt", "a\n")]);
    r.write("src/a.txt", "b\n");
    r.commit();
    r.write(".preci.yml", "version: 1\nchekcs: {}\n");
    for out in [r.git_push(), r.agent("git push")] {
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        assert!(!text(&out).contains("internal error"), "{}", text(&out));
    }
}

#[test]
fn a_mixed_push_runs_the_approved_checks_and_offers_to_split_it() {
    let r = Repo::new();
    // The change would turn the failing check into a passing one.
    r.write(".preci.yml", &config(0));
    r.write("src/a.txt", "b\n");
    r.commit();
    r.is_checked();
    for out in [r.git_push(), r.agent("git push")] {
        let said = text(&out);
        assert!(
            said.contains("the approved ones from `main`, without that change"),
            "{said}"
        );
        assert!(
            said.contains("counts once its pull request is merged"),
            "{said}"
        );
        assert!(said.contains("preci propose"), "{said}");
    }

    // The other way round it passes, and the offer is still made. The guard would hold it for the
    // edit of a protected file.
    let warns = |exit| config(exit) + "guard: warn\n";
    let r = Repo::with(&[(".preci.yml", &warns(0)), ("src/a.txt", "a\n")]);
    r.write(".preci.yml", &warns(1));
    r.write("src/a.txt", "b\n");
    r.commit();
    for out in [r.git_push(), r.agent("git push")] {
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        assert!(text(&out).contains("preci propose"), "{}", text(&out));
    }
    assert!(r.runs() > 0);
}

#[test]
fn the_first_config_of_a_repo_is_used_as_written() {
    let r = Repo::with(&[("src/a.txt", "a\n")]);
    r.write(".preci.yml", &config(1));
    r.write("src/a.txt", "b\n");
    r.commit();
    r.is_checked();
}

#[test]
fn an_agent_can_push_the_first_setup_of_a_repo() {
    // Alone, and with other files, as `preci init` and `preci add` leave them.
    let r = Repo::with(&[("src/a.txt", "a\n")]);
    r.write(".preci.yml", &config(1));
    r.commit();
    r.goes_ahead(".preci.yml");

    let r = Repo::with(&[("src/a.txt", "a\n")]);
    r.write(".preci.yml", &config(0));
    r.write("AGENTS.md", "Run preci.\n");
    r.commit();
    for out in [r.git_push(), r.agent("git push")] {
        let said = text(&out);
        assert_eq!(out.status.code(), Some(0), "{said}");
        assert!(said.contains("`main` has no .preci.yml yet"), "{said}");
        assert!(!said.contains("guard"), "{said}");
    }
    assert!(r.runs() > 0);
}
