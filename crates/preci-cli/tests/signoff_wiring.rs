//! Signoff wired into the push hooks (spec §6.9 solo flow), through the real binary with a stub
//! `gh` on PATH and a local bare repository as the remote.
//!
//! - Agent PreToolUse hooks add the `Preci-Verified` trailer before the push, on a green run.
//! - The git pre-push hook never amends (git has already chosen the commit); it only posts.
//! - The commit status is posted by a detached `preci signoff --post --wait-remote`, once the
//!   commit is on the remote.
//!
//! The tests use debug-only test hooks (R7): `PRECI_TEST_GITHUB_REPO` stands in for the GitHub
//! repo behind the local remote, `PRECI_TEST_POLL_MS` shortens the remote poll interval and
//! `PRECI_TEST_POLLER_LOG` records every commit a status poster was started for. The hook starts
//! the poster before it exits, so a missing log proves that none was started, without waiting.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use preci_agents::githook::script;
use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::json;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

/// How long the hook's pipes get to reach EOF, counted from the moment the hook has exited, so a
/// slow machine does not count against it. A poller that inherited a pipe keeps it open while it
/// waits for the push (up to 120 s), so this stays well below that.
const PIPE_CLOSE: Duration = Duration::from_secs(60);

/// Only stops a hung test; nothing is measured against it.
const HANG: Duration = Duration::from_secs(600);

/// Read a pipe to EOF on a thread; the text arrives when every writer has closed it.
fn drain(mut pipe: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    rx
}

fn preci_exe() -> PathBuf {
    preci_testkit::preci_exe()
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn quoted(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap()
}

/// A stub `gh` that appends its arguments to `gh-calls.txt` next to itself.
fn stub_gh(dir: &Path) {
    stub(dir, "gh");
}

/// A program that does nothing but append its arguments to `<name>-calls.txt` next to itself.
fn stub(dir: &Path, name: &str) {
    #[cfg(windows)]
    std::fs::write(
        dir.join(format!("{name}.cmd")),
        format!("@echo off\r\necho %* >> \"%~dp0{name}-calls.txt\"\r\n"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/{name}-calls.txt\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

struct World {
    fx: FixtureRepo,
    _remote: tempfile::TempDir,
    remote: PathBuf,
    cfg: tempfile::TempDir,
    bin: tempfile::TempDir,
}

impl World {
    /// A repo with one check that exits `exit`, and an empty bare `origin`.
    fn new(exit: i32) -> World {
        let fx = fixture("empty");
        fx.write(
            ".preci.yml",
            &format!(
                "version: 1\nmode: warn\nchecks:\n  fake:\n    run: [{}, \"--exit\", \"{exit}\"]\n",
                quoted(&fake_tool_path())
            ),
        );
        let dir = fx.dir.path();
        git_out(dir, &["add", "-A"]);
        git_out(dir, &["commit", "-q", "-m", "checks"]);
        let remote_dir = tempfile::tempdir().unwrap();
        let remote = remote_dir.path().to_path_buf();
        git_out(&remote, &["init", "-q", "--bare", "-b", "main"]);
        git_out(dir, &["remote", "add", "origin", &remote.to_string_lossy()]);
        let bin = tempfile::tempdir().unwrap();
        stub_gh(bin.path());
        World {
            fx,
            _remote: remote_dir,
            remote,
            cfg: tempfile::tempdir().unwrap(),
            bin,
        }
    }

    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    fn gh_calls(&self) -> String {
        std::fs::read_to_string(self.bin.path().join("gh-calls.txt")).unwrap_or_default()
    }

    fn poller_log_path(&self) -> PathBuf {
        self.bin.path().join("pollers.txt")
    }

    /// The commits a status poster was started for, one per line.
    fn poller_log(&self) -> String {
        std::fs::read_to_string(self.poller_log_path()).unwrap_or_default()
    }

    fn command(&self, program: &Path) -> Command {
        let mut cmd = preci_testkit::sandboxed(program);
        let mut paths = vec![self.bin.path().to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        cmd.current_dir(self.dir())
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("PRECI_CONFIG_DIR", self.cfg.path())
            .env("PRECI_TEST_GITHUB_REPO", "octo/repo")
            .env("PRECI_TEST_POLL_MS", "100")
            .env("PRECI_TEST_POLLER_LOG", self.poller_log_path())
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com");
        for v in AGENT_ENV {
            cmd.env_remove(v);
        }
        cmd
    }

    fn preci(&self, args: &[&str]) -> std::process::Output {
        self.command(&preci_exe()).args(args).output().unwrap()
    }

    fn install_signoff(&self) {
        let out = self.preci(&["add", "signoff"]);
        assert!(out.status.success(), "{out:?}");
    }

    /// Run `preci hook <agent> pre-tool-use` for a Bash `git push` and return (exit, stdout, stderr).
    fn agent_push(&self, agent: &str, command: &str) -> (i32, String, String) {
        let payload = json!({
            "tool_name": "Bash",
            "tool_input": {"command": command},
            "cwd": self.dir(),
        })
        .to_string();
        // Both pipes must reach EOF while the signoff poller is still waiting for the push: a
        // poller that inherited them would hold the hook's output open (and a host reading to
        // EOF would hold the push).
        let mut child = self
            .command(&preci_exe())
            .args(["hook", agent, "pre-tool-use"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(payload.as_bytes());
        let out = drain(child.stdout.take().unwrap());
        let err = drain(child.stderr.take().unwrap());
        // First wait for the hook itself, however slow; only then does a pipe that is still
        // open mean that somebody else holds it.
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < HANG, "the hook never exited");
            std::thread::sleep(Duration::from_millis(20));
        };
        let eof = |rx: Receiver<String>| {
            rx.recv_timeout(PIPE_CLOSE).unwrap_or_else(|_| {
                panic!("the hook's pipes stayed open after it exited: the poller inherited them")
            })
        };
        (status.code().unwrap_or(-1), eof(out), eof(err))
    }

    /// What the agent's tool call does once the hook lets it through.
    fn real_push(&self) {
        let out = self
            .command(Path::new("git"))
            .args(["push", "origin", "main"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "push: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn head_message(&self) -> String {
        git_out(self.dir(), &["log", "-1", "--format=%B"])
    }

    fn wait_for_status_call(&self, sha: &str) -> String {
        assert!(
            self.poller_log().contains(sha),
            "no status poster was started for {sha}: {:?}",
            self.poller_log()
        );
        // Returns as soon as the call appears; the limit only stops a test that would hang.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let calls = self.gh_calls();
            if calls.contains(&format!("statuses/{sha}")) {
                return calls;
            }
            let errors = std::fs::read_to_string(
                self.fx
                    .repo
                    .common_dir
                    .join("preci")
                    .join("hook-errors.log"),
            )
            .unwrap_or_default();
            assert!(
                Instant::now() < deadline,
                "gh never got a status call for {sha}; calls so far: {calls:?}; hook-errors.log: {errors:?}"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn assert_no_status_call(&self) {
        assert_eq!(self.poller_log(), "", "no status poster may be started");
        assert_eq!(self.gh_calls(), "", "gh must not be called");
    }
}

#[test]
fn green_agent_push_adds_the_trailer_and_posts_the_status_for_the_amended_commit() {
    for agent in ["claude", "codex"] {
        let w = World::new(0);
        w.install_signoff();
        let before = git_out(w.dir(), &["rev-parse", "HEAD"]);

        let (code, _out, err) = w.agent_push(agent, "git push origin main");
        assert_eq!(code, 0, "{agent}: {err}");
        let message = w.head_message();
        assert!(
            message.contains("Preci-Verified: r_"),
            "{agent}: the commit got the trailer before the push: {message}"
        );
        let amended = git_out(w.dir(), &["rev-parse", "HEAD"]);
        assert_ne!(amended, before, "the amend made a new commit");

        w.real_push();
        let pushed = git_out(&w.remote, &["rev-parse", "refs/heads/main"]);
        assert_eq!(pushed, amended, "the push sent the amended commit");
        let calls = w.wait_for_status_call(&amended);
        assert!(calls.contains("octo/repo"), "{calls}");
        assert!(
            calls.contains("state=success") && calls.contains("context=preci"),
            "{calls}"
        );
    }
}

/// A check that only hosted CI runs is in the file that `preci init` writes, however little of it
/// preci understands. So a green run here is no reason to mark the commit.
#[test]
fn a_hosted_check_that_init_found_holds_the_mark_back() {
    // Nobody here can say what the environments of the first one do. Of the second one a leg may
    // be a check that runs here, and the other one still isn't.
    for legs in ["py311, py312", "py312, lint"] {
        hosted_legs_hold_the_mark_back(legs);
    }
}

fn hosted_legs_hold_the_mark_back(legs: &str) {
    let w = World::new(0);
    // Not every computer has it.
    stub(w.bin.path(), "tox");
    w.fx.write(
        ".github/workflows/ci.yml",
        &"on: push\njobs:\n  a:\n    strategy: { matrix: { toxenv: [LEGS] } }\n    steps:\n      - run: git config --global a.b c\n      - run: npm test\n      - run: tox -e ${{ matrix.toxenv }}\n".replace("LEGS", legs),
    );
    w.fx.write(
        "package.json",
        // A script that preci knows, so that `npm test` runs here.
        r#"{"scripts":{"test":"echo tested"}}"#,
    );
    let out = w.preci(&["init", "--yes", "--force"]);
    assert!(out.status.success(), "{out:?}");
    w.install_signoff();
    git_out(w.dir(), &["add", "-A"]);
    git_out(w.dir(), &["commit", "-q", "-m", "init"]);
    let before = git_out(w.dir(), &["rev-parse", "HEAD"]);
    let run = w.preci(&["run"]);
    assert!(run.status.success(), "{run:?}");

    let (code, out, err) = w.agent_push("claude", "git push origin main");
    assert_eq!(code, 0, "{err}");
    let said = out + &err;
    assert!(
        said.contains("only runs in hosted CI, so hosted CI is still needed for it"),
        "{said}"
    );
    assert_eq!(git_out(w.dir(), &["rev-parse", "HEAD"]), before);
    assert!(!w.head_message().contains("Preci-Verified"));
    w.real_push();
    w.assert_no_status_call();
}

#[test]
fn the_remote_is_taken_from_the_push_command() {
    let w = World::new(0);
    w.install_signoff();
    // `origin` is not the branch's push remote here: the command names it.
    git_out(w.dir(), &["config", "branch.main.pushRemote", "elsewhere"]);
    let (code, _, err) = w.agent_push("claude", "git push origin main");
    assert_eq!(code, 0, "{err}");
    let amended = git_out(w.dir(), &["rev-parse", "HEAD"]);
    w.real_push();
    w.wait_for_status_call(&amended);
}

#[test]
fn without_signoff_there_is_no_trailer_and_no_gh_call() {
    let w = World::new(0);
    let before = git_out(w.dir(), &["rev-parse", "HEAD"]);
    let (code, _, err) = w.agent_push("claude", "git push origin main");
    assert_eq!(code, 0, "{err}");
    assert_eq!(git_out(w.dir(), &["rev-parse", "HEAD"]), before);
    assert!(!w.head_message().contains("Preci-Verified"));
    w.real_push();
    w.assert_no_status_call();
}

#[test]
fn a_red_run_gets_neither_trailer_nor_status() {
    let w = World::new(1);
    w.install_signoff();
    let before = git_out(w.dir(), &["rev-parse", "HEAD"]);
    let (code, _, _) = w.agent_push("claude", "git push origin main");
    assert_eq!(code, 0, "warn mode lets the push go on");
    assert_eq!(git_out(w.dir(), &["rev-parse", "HEAD"]), before);
    assert!(!w.head_message().contains("Preci-Verified"));
    w.real_push();
    w.assert_no_status_call();
}

#[test]
fn the_git_pre_push_hook_only_posts_it_never_amends() {
    let w = World::new(0);
    w.install_signoff();
    let hooks = w.fx.repo.common_dir.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-push");
    std::fs::write(&hook, script(&preci_exe())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let sha = git_out(w.dir(), &["rev-parse", "HEAD"]);

    w.real_push();
    assert!(
        !w.head_message().contains("Preci-Verified"),
        "git has already chosen the commit; the hook must not amend it"
    );
    assert_eq!(git_out(w.dir(), &["rev-parse", "HEAD"]), sha);
    assert_eq!(git_out(&w.remote, &["rev-parse", "refs/heads/main"]), sha);
    w.wait_for_status_call(&sha);
}

#[test]
fn the_git_pre_push_hook_posts_nothing_when_signoff_is_off_or_red() {
    for (exit, install) in [(0, false), (1, true)] {
        let w = World::new(exit);
        if install {
            w.install_signoff();
        }
        let hooks = w.fx.repo.common_dir.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-push");
        std::fs::write(&hook, script(&preci_exe())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        w.real_push();
        w.assert_no_status_call();
    }
}
