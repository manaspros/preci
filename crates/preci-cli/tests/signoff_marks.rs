//! Which commits signoff marks, which pushes it holds, and which runs the Stop hook takes: hosted CI
//! skips a marked commit, so a wrong mark means that nothing checks it.

use std::io::Write;
use std::path::Path;
use std::process::{Output, Stdio};

use preci_testkit::{FixtureRepo, fixture};
use serde_json::json;

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct World {
    fx: FixtureRepo,
    cfg: tempfile::TempDir,
    _remote: tempfile::TempDir,
}

impl World {
    /// A repo whose config is on `origin/main`, on a branch with one commit that isn't pushed.
    fn new(config: &str, files: &[(&str, &str)]) -> World {
        let fx = fixture("empty");
        fx.write(".preci.yml", config);
        for (path, text) in files {
            fx.write(path, text);
        }
        let dir = fx.dir.path();
        git_out(dir, &["add", "-A"]);
        git_out(dir, &["commit", "-q", "-m", "checks"]);
        let remote = tempfile::tempdir().unwrap();
        git_out(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        let url = remote.path().to_string_lossy().into_owned();
        git_out(dir, &["remote", "add", "origin", &url]);
        git_out(dir, &["push", "-q", "origin", "main"]);
        git_out(dir, &["checkout", "-q", "-b", "feat"]);
        fx.write("work.txt", "work\n");
        git_out(dir, &["add", "-A"]);
        git_out(dir, &["commit", "-q", "-m", "work"]);
        World {
            fx,
            cfg: tempfile::tempdir().unwrap(),
            _remote: remote,
        }
    }

    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    fn preci_in(&self, dir: &Path, args: &[&str], stdin: &str) -> Output {
        let mut cmd = preci_testkit::sandboxed(preci_testkit::preci_exe());
        cmd.current_dir(dir)
            .args(args)
            .env("PRECI_CONFIG_DIR", self.cfg.path())
            .env("PRECI_TEST_POLL_MS", "100")
            .env("PRECI_TEST_GITHUB_REPO", "octo/repo")
            .env("PATH", self.path_with_stub())
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com");
        for v in [
            "CLAUDECODE",
            "CODEX_SANDBOX",
            "CURSOR_AGENT",
            "COPILOT_AGENT",
        ] {
            cmd.env_remove(v);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    /// PATH with a `gh` in front that only writes down what it was asked.
    fn path_with_stub(&self) -> std::ffi::OsString {
        let bin = self.cfg.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        #[cfg(windows)]
        std::fs::write(
            bin.join("gh.cmd"),
            "@echo off\r\necho %* >> \"%~dp0gh-calls.txt\"\r\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let text = "#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/gh-calls.txt\"\n";
            std::fs::write(bin.join("gh"), text).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(bin.join("gh"), mode).unwrap();
        }
        let old = std::env::var_os("PATH").unwrap_or_default();
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old))).unwrap()
    }

    fn gh_calls(&self) -> String {
        let file = self.cfg.path().join("bin").join("gh-calls.txt");
        std::fs::read_to_string(file).unwrap_or_default()
    }

    /// The exit code of the Stop hook in `dir`: 2 tells the agent to run the checks.
    fn stop_in(&self, dir: &Path) -> i32 {
        let out = self.preci_in(dir, &["hook", "claude", "stop"], "{}");
        out.status.code().unwrap_or(-1)
    }

    fn signoff(&self) {
        let out = self.preci_in(self.dir(), &["add", "signoff"], "");
        assert!(out.status.success(), "{out:?}");
    }

    /// The hook of an agent that runs `command`: the exit code and all it said.
    fn agent(&self, command: &str) -> (i32, String) {
        let payload = json!({
            "tool_name": "Bash",
            "tool_input": {"command": command},
            "cwd": self.dir(),
        });
        let args = ["hook", "claude", "pre-tool-use"];
        let out = self.preci_in(self.dir(), &args, &payload.to_string());
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&said).into_owned(),
        )
    }

    fn message(&self) -> String {
        git_out(self.dir(), &["log", "-1", "--format=%B"])
    }
}

/// Passes when `needed.txt` exists.
const NEEDS_FILE: &str =
    "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, hash-object, needed.txt]\n";

const TRAILER: &str = "Preci-Verified";

#[test]
fn control_signoff_marks_a_checked_commit() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    w.signoff();
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert!(w.message().contains(TRAILER), "{}", w.message());
}

/// The trailer makes the printed workflow skip every hosted job, also the one that runs `e2e`.
#[test]
fn signoff_does_not_mark_a_commit_whose_hosted_check_ran_nowhere() {
    let config = format!("{NEEDS_FILE}  e2e:\n    run: [npm, run, e2e]\n    where: remote\n");
    let w = World::new(&config, &[("needed.txt", "x\n")]);
    w.signoff();
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert!(!w.message().contains(TRAILER), "{}", w.message());
}

/// `git add needed.txt` was forgotten: the pushed commit fails everywhere else.
#[test]
fn signoff_does_not_mark_a_commit_that_passed_with_a_file_it_lacks() {
    let w = World::new(NEEDS_FILE, &[]);
    w.fx.write("needed.txt", "x\n");
    w.signoff();
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert!(!w.message().contains(TRAILER), "{}\n{said}", w.message());
}

/// Marked when it passed, then amended so that it fails. `mode: warn` lets the push go on.
#[test]
fn a_failing_commit_does_not_keep_the_mark_of_the_one_it_replaced() {
    let config = NEEDS_FILE.replace("block", "warn");
    let w = World::new(&config, &[("needed.txt", "x\n")]);
    w.signoff();
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert!(w.message().contains(TRAILER), "{}", w.message());

    git_out(w.dir(), &["rm", "-q", "needed.txt"]);
    git_out(w.dir(), &["commit", "-q", "--amend", "--no-edit"]);
    let (code, said) = w.agent("git push origin feat");
    assert!(said.contains("failed"), "{said}");
    assert!(
        code != 0 || !w.message().contains(TRAILER) || said.contains(TRAILER),
        "the push goes ahead, hosted CI skips it, and nobody is told: {}\n{said}",
        w.message()
    );
}

/// The repo the agent works in passes, the one it pushes fails.
#[test]
fn a_push_after_cd_is_checked_in_the_repo_it_pushes() {
    let here = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    let there = World::new(NEEDS_FILE, &[]);
    let path = there.dir().to_string_lossy().replace('\\', "/");
    let (code, said) = here.agent(&format!("git -C \"{path}\" push origin feat"));
    assert_eq!(code, 2, "control, with -C: {said}");
    let (code, said) = here.agent(&format!("cd \"{path}\" && git push origin feat"));
    assert!(
        code == 2 || said.contains("not checked"),
        "a failing repo is pushed without a word: exit {code}, {said:?}"
    );
}

/// A file that is gone has no time, so the run from before it went still counts.
#[test]
fn the_stop_hook_sees_that_a_file_was_deleted_after_the_run() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    assert_eq!(w.stop_in(w.dir()), 2, "control: no run yet");
    assert!(w.preci_in(w.dir(), &["run"], "").status.success());
    assert_eq!(w.stop_in(w.dir()), 0, "control: checked");
    std::fs::remove_file(w.dir().join("needed.txt")).unwrap();
    assert!(
        !w.preci_in(w.dir(), &["run", "--only", "fast"], "")
            .status
            .success()
    );
    assert_eq!(w.stop_in(w.dir()), 2);
}

/// Two worktrees at the same commit. One has an edit that fails, the other is clean and passes.
#[test]
fn the_stop_hook_takes_no_run_of_another_worktree() {
    let config =
        "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, diff, --exit-code, HEAD]\n";
    let w = World::new(config, &[]);
    let trees = tempfile::tempdir().unwrap();
    let tree = trees.path().join("second");
    let path = tree.to_string_lossy().into_owned();
    git_out(w.dir(), &["worktree", "add", "-q", "--detach", &path]);
    std::fs::write(tree.join("work.txt"), "broken\n").unwrap();
    assert_eq!(w.stop_in(&tree), 2, "control: no run yet");
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(w.preci_in(w.dir(), &["run"], "").status.success());
    assert_eq!(w.stop_in(&tree), 2);
}

/// The amend moves the branch away from a tag that is pushed with it.
#[test]
fn signoff_leaves_a_pushed_tag_on_its_branch() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    w.signoff();
    git_out(w.dir(), &["tag", "v1"]);
    let (code, said) = w.agent("git push origin feat v1");
    assert_eq!(code, 0, "{said}");
    let at = |name: &str| git_out(w.dir(), &["rev-parse", name]);
    assert_eq!(at("v1"), at("feat"), "{said}");
}

/// The remote gets the old commit, and the next push of the branch is refused.
#[test]
fn signoff_leaves_a_commit_alone_that_is_pushed_by_its_id() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    w.signoff();
    let id = git_out(w.dir(), &["rev-parse", "HEAD"]);
    let command = format!("git push origin {id}:refs/heads/feat");
    let (code, said) = w.agent(&command);
    assert_eq!(code, 0, "{said}");
    assert_eq!(git_out(w.dir(), &["rev-parse", "HEAD"]), id, "{said}");
}

#[test]
fn signoff_keeps_the_signature_of_a_commit() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    w.signoff();
    let key = w.cfg.path().join("key");
    let made = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "t", "-f"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let key = format!(
        "user.signingkey={}",
        key.to_string_lossy().replace('\\', "/")
    );
    let sign = ["-c", "gpg.format=ssh", "-c", &key];
    let amend = ["commit", "-q", "-S", "--amend", "--no-edit"];
    git_out(w.dir(), &[&sign[..], &amend[..]].concat());
    let raw = || git_out(w.dir(), &["cat-file", "commit", "HEAD"]);
    assert!(raw().contains("gpgsig"), "control: {}", raw());
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert!(raw().contains("gpgsig"), "{}", raw());
}

/// The run passed with an edit that is not in the commit.
#[test]
fn signoff_posts_no_status_for_a_commit_that_passed_with_uncommitted_edits() {
    let config =
        "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, grep, -q, good, --, work.txt]\n";
    let w = World::new(config, &[]);
    git_out(w.dir(), &["push", "-q", "origin", "feat"]);
    assert!(
        !w.preci_in(w.dir(), &["run"], "").status.success(),
        "control"
    );
    w.fx.write("work.txt", "good\n");
    assert!(w.preci_in(w.dir(), &["run"], "").status.success());
    let out = w.preci_in(w.dir(), &["signoff", "--post"], "");
    assert_eq!(w.gh_calls(), "", "{out:?}");
}

/// The git hook runs for a push of a person, too. It can't change the commit any more.
fn git_hook(w: &World, line: &str) -> (i32, String) {
    let out = w.preci_in(w.dir(), &["hook", "git", "pre-push", "origin"], line);
    let said = [out.stdout, out.stderr].concat();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&said).into_owned(),
    )
}

fn ref_line(w: &World, branch: &str) -> String {
    let id = git_out(w.dir(), &["rev-parse", branch]);
    format!(
        "refs/heads/{branch} {id} refs/heads/{branch} {}\n",
        "0".repeat(40)
    )
}

/// Give the last commit other files and keep its message.
fn change_and_keep_message(w: &World) {
    w.fx.write("work.txt", "other\n");
    git_out(w.dir(), &["commit", "-q", "-a", "--amend", "--no-edit"]);
}

#[test]
fn the_reason_for_no_mark_is_said_with_what_to_do() {
    let config = format!("{NEEDS_FILE}  docs:\n    run: [npm, run, docs]\n    where: remote\n");
    let w = World::new(&config, &[("needed.txt", "x\n")]);
    w.signoff();
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert!(
        said.contains("not marked: docs only runs in hosted CI"),
        "{said}"
    );
    let (code, said) = git_hook(&w, &ref_line(&w, "feat"));
    assert_eq!(code, 0, "{said}");
    assert!(
        said.contains("not marked: docs only runs in hosted CI"),
        "{said}"
    );
    let post = w.preci_in(w.dir(), &["signoff", "--post"], "");
    let said = String::from_utf8_lossy(&post.stderr).into_owned();
    assert_eq!(post.status.code(), Some(1), "{said}");
    assert!(said.contains("docs only runs in hosted CI"), "{said}");
    assert_eq!(w.gh_calls(), "");
}

#[test]
fn a_hosted_check_that_is_not_required_does_not_stop_the_mark() {
    let config = format!(
        "{NEEDS_FILE}  docs:\n    run: [npm, run, docs]\n    where: remote\n    required: false\n"
    );
    let w = World::new(&config, &[("needed.txt", "x\n")]);
    w.signoff();
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert!(w.message().contains(TRAILER), "{said}");
}

#[test]
fn a_mark_of_other_files_does_not_go_out_with_a_background_run() {
    let config = NEEDS_FILE.replace("block", "async");
    let w = World::new(&config, &[("needed.txt", "x\n")]);
    w.signoff();
    git_out(
        w.dir(),
        &[
            "commit",
            "-q",
            "--amend",
            "-m",
            "work\n\nPreci-Verified: r_0123abcd",
        ],
    );
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert!(
        said.contains("took an old") && said.contains("in the background"),
        "{said}"
    );
    assert_eq!(w.message(), "work");
}

#[test]
fn a_mark_that_cannot_be_taken_off_holds_the_push() {
    let config = NEEDS_FILE.replace("block", "warn");
    let w = World::new(&config, &[("needed.txt", "x\n")]);
    w.signoff();
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    change_and_keep_message(&w);
    w.fx.write("notes.txt", "new\n");
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 2, "{said}");
    assert!(
        said.contains("notes.txt") && said.contains("preci signoff --clear"),
        "{said}"
    );
    let (code, said) = git_hook(&w, &ref_line(&w, "feat"));
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("preci signoff --clear"), "{said}");

    let out = w.preci_in(w.dir(), &["signoff", "--clear"], "");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(w.message(), "work");
    let (code, said) = git_hook(&w, &ref_line(&w, "feat"));
    assert_eq!(code, 0, "{said}");
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
}

/// HEAD is fine, the other branch in the same push is not.
#[test]
fn a_mark_on_another_branch_holds_the_push() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    git_out(w.dir(), &["checkout", "-q", "-b", "other"]);
    w.fx.write("more.txt", "x\n");
    git_out(w.dir(), &["add", "-A"]);
    git_out(
        w.dir(),
        &["commit", "-q", "-m", "more\n\nPreci-Verified: r_0123abcd"],
    );
    git_out(w.dir(), &["checkout", "-q", "feat"]);
    let (code, said) = w.agent("git push origin feat other");
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("git switch other"), "{said}");
    let refs = ref_line(&w, "feat") + &ref_line(&w, "other");
    let (code, said) = git_hook(&w, &refs);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("git switch other"), "{said}");
}

/// A squash merge on GitHub can leave one on the main branch. That commit has gone out already.
#[test]
fn a_mark_that_is_on_a_remote_already_holds_nothing() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    git_out(
        w.dir(),
        &[
            "commit",
            "-q",
            "--amend",
            "-m",
            "work\n\nPreci-Verified: r_0123abcd",
        ],
    );
    git_out(w.dir(), &["push", "-q", "origin", "feat"]);
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert_eq!(git_hook(&w, &ref_line(&w, "feat")).0, 0);
}

/// Here git can't add a new file, because its filter fails. No run can have an id then, so to ask for
/// another run would never end.
#[test]
fn the_stop_hook_does_not_ask_for_ever_when_git_cannot_read_the_files() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    git_out(w.dir(), &["config", "filter.odd.clean", "false"]);
    git_out(w.dir(), &["config", "filter.odd.required", "true"]);
    w.fx.write(".git/info/attributes", "*.odd filter=odd\n");
    w.fx.write("new.odd", "x\n");
    let run = w.preci_in(w.dir(), &["run", "--agent"], "");
    let said = String::from_utf8_lossy(&run.stdout).into_owned();
    assert!(run.status.success(), "{run:?}");
    assert!(
        said.contains("could not tell which files") && said.contains("git status"),
        "{said}"
    );
    let stop = w.preci_in(w.dir(), &["hook", "claude", "stop"], "{}");
    let said = String::from_utf8_lossy(&stop.stdout).into_owned();
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");
    assert!(
        said.contains("could not tell which files") && said.contains("git status"),
        "{said}"
    );
}
