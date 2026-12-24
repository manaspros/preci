//! Second look at signoff: more ways to a mark on a commit that was not fully checked, to a Stop hook
//! that is wrongly quiet, and what must stay as it is.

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

/// Fails while `bad.txt` is on the disk. git starts a shell for such an alias on every system.
const NO_BAD: &str = "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, -c, 'alias.x=!test ! -e bad.txt', x]\n";

/// Passes when `work.txt` on the disk says `good`.
const SAYS_GOOD: &str = "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, grep, --no-index, -q, good, --, work.txt]\n";

fn assert_not_marked(w: &World, said: &str) {
    assert!(!w.message().contains(TRAILER), "{}\n{said}", w.message());
}

fn assert_marked(w: &World, command: &str) {
    let (code, said) = w.agent(command);
    assert_eq!(code, 0, "{said}");
    assert!(w.message().contains(TRAILER), "{}\n{said}", w.message());
}

/// `git update-index --skip-worktree` hides an edit from `git status` and from `git add --all`.
fn mark_with_a_hidden_edit(flag: &str) {
    let w = World::new(SAYS_GOOD, &[]);
    w.signoff();
    git_out(w.dir(), &["update-index", flag, "work.txt"]);
    w.fx.write("work.txt", "good\n");
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "control, it passes with the edit: {said}");
    assert_not_marked(&w, &said);
}

#[test]
fn no_mark_when_the_repair_is_in_a_file_that_git_skips() {
    mark_with_a_hidden_edit("--skip-worktree");
}

#[test]
fn no_mark_when_the_repair_is_in_a_file_that_git_takes_for_unchanged() {
    mark_with_a_hidden_edit("--assume-unchanged");
}

/// The hidden edit is gone again when the commit is pushed. The pass it gave must not count.
#[test]
fn no_mark_from_a_pass_with_a_hidden_edit() {
    let w = World::new(SAYS_GOOD, &[]);
    w.signoff();
    git_out(w.dir(), &["update-index", "--assume-unchanged", "work.txt"]);
    w.fx.write("work.txt", "good\n");
    assert!(w.preci_in(w.dir(), &["run"], "").status.success());
    git_out(
        w.dir(),
        &["update-index", "--no-assume-unchanged", "work.txt"],
    );
    git_out(w.dir(), &["checkout", "-q", "--", "work.txt"]);
    let (_, said) = w.agent("git push origin feat");
    assert_not_marked(&w, &said);
}

#[test]
fn no_status_when_the_repair_is_in_a_file_that_git_skips() {
    let w = World::new(SAYS_GOOD, &[]);
    git_out(w.dir(), &["push", "-q", "origin", "feat"]);
    git_out(w.dir(), &["update-index", "--skip-worktree", "work.txt"]);
    w.fx.write("work.txt", "good\n");
    assert!(w.preci_in(w.dir(), &["run"], "").status.success());
    let out = w.preci_in(w.dir(), &["signoff", "--post"], "");
    assert_eq!(w.gh_calls(), "", "{out:?}");
}

#[test]
fn the_stop_hook_sees_an_edit_of_a_file_that_git_skips() {
    let w = World::new(SAYS_GOOD, &[]);
    w.fx.write("work.txt", "good\n");
    git_out(w.dir(), &["commit", "-qam", "good"]);
    assert!(w.preci_in(w.dir(), &["run"], "").status.success());
    assert_eq!(w.stop_in(w.dir()), 0, "control: checked");
    git_out(w.dir(), &["update-index", "--skip-worktree", "work.txt"]);
    w.fx.write("work.txt", "broken\n");
    assert_eq!(w.stop_in(w.dir()), 2);
}

/// The checks ran without a file that the commit has, and that breaks them.
#[test]
fn no_mark_from_a_sparse_checkout_that_lacks_files() {
    let w = World::new(NO_BAD, &[]);
    w.signoff();
    w.fx.write("bad.txt", "x\n");
    git_out(w.dir(), &["add", "-A"]);
    git_out(w.dir(), &["commit", "-qm", "bad"]);
    let run = w.preci_in(w.dir(), &["run"], "");
    assert!(!run.status.success(), "control, the commit fails: {run:?}");
    git_out(
        w.dir(),
        &["sparse-checkout", "set", "--no-cone", "/*", "!bad.txt"],
    );
    assert!(!w.dir().join("bad.txt").exists(), "control");
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert_not_marked(&w, &said);
}

/// A check with `paths` is "not needed" because the change since `main` doesn't touch them. But
/// this `main` was never pushed, so nothing has checked its commits.
#[test]
fn no_mark_when_the_base_was_never_pushed() {
    let config = "version: 1\nmode: block\nchecks:\n  always:\n    run: [git, --version]\n  src:\n    run: [git, hash-object, needed.txt]\n    paths: ['src/**']\n";
    let w = World::new(config, &[("src/a.txt", "x\n")]);
    w.signoff();
    git_out(w.dir(), &["update-ref", "-d", "refs/remotes/origin/main"]);
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert_not_marked(&w, &said);
}

/// The pass from before the change of the mode counts again.
#[test]
fn no_mark_for_a_change_of_a_mode_that_no_check_looked_at() {
    let config = "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, diff, --quiet, origin/main, --, run.sh]\n";
    let w = World::new(config, &[("run.sh", "echo\n")]);
    w.signoff();
    assert!(w.preci_in(w.dir(), &["run"], "").status.success());
    git_out(w.dir(), &["update-index", "--chmod=+x", "run.sh"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(w.dir().join("run.sh"), mode).unwrap();
    }
    git_out(w.dir(), &["commit", "-qm", "mode"]);
    let differs = preci_testkit::sandboxed("git")
        .current_dir(w.dir())
        .args(["diff", "--quiet", "origin/main", "--", "run.sh"])
        .status()
        .unwrap();
    assert_eq!(differs.code(), Some(1), "control: the check would fail now");
    let (_, said) = w.agent("git push origin feat");
    assert_not_marked(&w, &said);
}

fn with_submodule(config: &str) -> (World, tempfile::TempDir) {
    let w = World::new(config, &[]);
    let sub = tempfile::tempdir().unwrap();
    git_out(sub.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(sub.path().join("a.txt"), "a\n").unwrap();
    git_out(sub.path(), &["add", "-A"]);
    git_out(sub.path(), &["commit", "-qm", "sub"]);
    let url = sub.path().to_string_lossy().replace('\\', "/");
    let allow = "protocol.file.allow=always";
    git_out(
        w.dir(),
        &["-c", allow, "submodule", "add", "-q", &url, "sub"],
    );
    git_out(w.dir(), &["commit", "-qm", "with a submodule"]);
    (w, sub)
}

const NEEDS_SUB_FILE: &str =
    "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, hash-object, sub/needed.txt]\n";

/// The file is new in the submodule: no commit has it.
#[test]
fn no_status_for_a_run_with_a_new_file_in_a_submodule() {
    let (w, _sub) = with_submodule(NEEDS_SUB_FILE);
    git_out(w.dir(), &["push", "-q", "origin", "feat"]);
    w.fx.write("sub/needed.txt", "x\n");
    let run = w.preci_in(w.dir(), &["run"], "");
    assert!(run.status.success(), "{run:?}");
    let out = w.preci_in(w.dir(), &["signoff", "--post"], "");
    assert_eq!(w.gh_calls(), "", "{out:?}");
}

/// As above, and the file is gone again when the commit is pushed: the old pass must not count.
#[test]
fn no_mark_from_a_pass_with_a_new_file_in_a_submodule() {
    let (w, _sub) = with_submodule(NEEDS_SUB_FILE);
    w.signoff();
    w.fx.write("sub/needed.txt", "x\n");
    assert!(w.preci_in(w.dir(), &["run"], "").status.success());
    std::fs::remove_file(w.dir().join("sub/needed.txt")).unwrap();
    let (_, said) = w.agent("git push origin feat");
    assert_not_marked(&w, &said);
}

/// `ignore = all` hides a submodule on another commit from `git status`.
#[test]
fn no_mark_when_a_hidden_submodule_is_on_another_commit() {
    let (w, _sub) = with_submodule(NEEDS_SUB_FILE);
    git_out(
        w.dir(),
        &["config", "-f", ".gitmodules", "submodule.sub.ignore", "all"],
    );
    git_out(w.dir(), &["commit", "-qam", "ignore"]);
    w.signoff();
    w.fx.write("sub/needed.txt", "x\n");
    git_out(&w.dir().join("sub"), &["add", "-A"]);
    git_out(&w.dir().join("sub"), &["commit", "-qm", "needed"]);
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
    assert_not_marked(&w, &said);
}

/// `--post` with a run of checks that the commit itself made weaker.
#[test]
fn no_status_from_checks_that_a_push_would_not_accept() {
    let w = World::new(NEEDS_FILE, &[]);
    w.fx.write(
        ".preci.yml",
        &NEEDS_FILE.replace("hash-object, needed.txt", "--version"),
    );
    git_out(w.dir(), &["commit", "-qam", "weaker"]);
    let (code, said) = w.agent("git push origin feat");
    w.preci_in(w.dir(), &["run"], "");
    let out = w.preci_in(w.dir(), &["signoff", "--post"], "");
    assert!(
        code == 0 || w.gh_calls().is_empty(),
        "the push hook refuses it, the status vouches for it: {said}\n{out:?}"
    );
}

/// `--all`, `--mirror` and a pattern send the other branch without its name.
#[test]
fn an_old_mark_on_another_branch_holds_a_push_of_all() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    git_out(w.dir(), &["checkout", "-q", "-b", "other"]);
    w.fx.write("more.txt", "x\n");
    git_out(w.dir(), &["add", "-A"]);
    git_out(
        w.dir(),
        &["commit", "-qm", "more\n\nPreci-Verified: r_0123abcd"],
    );
    git_out(w.dir(), &["checkout", "-q", "feat"]);
    let mut through = Vec::new();
    for command in [
        "git push --all origin",
        "git push --mirror origin",
        "git push origin 'refs/heads/*'",
        "git push origin :",
    ] {
        if w.agent(command).0 == 0 {
            through.push(command);
        }
    }
    assert!(through.is_empty(), "{through:?}");
}

/// Nothing of HEAD goes out, so there is no reason to change it.
#[test]
fn a_push_that_sends_no_branch_leaves_head_alone() {
    let mut changed = Vec::new();
    for command in [
        "git push origin --delete old",
        "git push origin :old",
        "git push --tags",
        "git push --dry-run origin feat",
    ] {
        let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
        w.signoff();
        let before = git_out(w.dir(), &["rev-parse", "HEAD"]);
        w.agent(command);
        if git_out(w.dir(), &["rev-parse", "HEAD"]) != before {
            changed.push(command);
        }
    }
    assert!(changed.is_empty(), "{changed:?}");
}

/// Mark a commit, then give its message to other files with `steps`: the git hook holds the push, and
/// the agent's hook replaces the mark.
fn moved_mark(steps: &[&[&str]]) {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n"), ("seen.txt", "x\n")]);
    w.signoff();
    assert_marked(&w, "git push origin feat");
    let squash = format!(
        "Squashed commit of the following:\n\ncommit 1\n\n    {}\n",
        w.message().replace('\n', "\n    ")
    );
    std::fs::write(w.dir().join(".git/SQUASH"), squash).unwrap();
    git_out(w.dir(), &["checkout", "-q", "-b", "up", "origin/main"]);
    w.fx.write("up.txt", "x\n");
    git_out(w.dir(), &["add", "-A"]);
    git_out(w.dir(), &["commit", "-qm", "up"]);
    git_out(w.dir(), &["checkout", "-q", "feat"]);
    for step in steps {
        git_out(w.dir(), step);
    }
    assert!(w.message().contains(TRAILER), "control: {}", w.message());
    let branch = git_out(w.dir(), &["branch", "--show-current"]);
    let (code, said) = git_hook(&w, &branch);
    assert_eq!(code, 1, "{said}");
    let (code, said) = w.agent(&format!("git push origin {branch}"));
    assert_eq!(code, 0, "{said}");
    let tree = git_out(w.dir(), &["rev-parse", "HEAD^{tree}"]);
    let message = w.message();
    assert!(message.contains(&tree), "{message}");
    assert_eq!(message.matches(TRAILER).count(), 1, "{message}");
}

#[test]
fn a_mark_that_moved_with_an_amend_is_held() {
    moved_mark(&[
        &["rm", "-q", "seen.txt"],
        &["commit", "-q", "--amend", "--no-edit"],
    ]);
}

#[test]
fn a_mark_that_moved_with_a_copied_message_is_held() {
    moved_mark(&[&["rm", "-q", "seen.txt"], &["commit", "-q", "-C", "HEAD"]]);
}

#[test]
fn a_mark_that_moved_with_a_squash_is_held() {
    moved_mark(&[
        &["rm", "-q", "seen.txt"],
        &["reset", "-q", "--soft", "origin/main"],
        &["commit", "-q", "-F", ".git/SQUASH"],
    ]);
}

#[test]
fn a_mark_that_moved_with_a_rebase_is_held() {
    moved_mark(&[&["rebase", "-q", "up"]]);
}

#[test]
fn a_mark_that_moved_with_a_cherry_pick_is_held() {
    moved_mark(&[&["checkout", "-q", "up"], &["cherry-pick", "feat"]]);
}

fn git_hook(w: &World, branch: &str) -> (i32, String) {
    let id = git_out(w.dir(), &["rev-parse", branch]);
    let line = format!(
        "refs/heads/{branch} {id} refs/heads/{branch} {}\n",
        "0".repeat(40)
    );
    let out = w.preci_in(w.dir(), &["hook", "git", "pre-push", "origin"], &line);
    let said = [out.stdout, out.stderr].concat();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&said).into_owned(),
    )
}

/// The other way: ordinary commits still get their mark.
#[test]
fn ordinary_commits_get_their_mark() {
    let files = [
        ("needed.txt", "x\n"),
        ("old.txt", "one\ntwo\nthree\n"),
        ("gone.txt", "x\n"),
    ];
    let w = World::new(NEEDS_FILE, &files);
    w.signoff();
    git_out(w.dir(), &["config", "core.autocrlf", "true"]);
    w.fx.write("crlf.txt", "a\r\nb\r\n");
    w.fx.write("name with space ü.txt", "x\n");
    git_out(w.dir(), &["mv", "old.txt", "new.txt"]);
    git_out(w.dir(), &["rm", "-q", "gone.txt"]);
    git_out(w.dir(), &["add", "-A"]);
    git_out(w.dir(), &["commit", "-qm", "rename, delete, line ends"]);
    assert_marked(&w, "git push");

    git_out(w.dir(), &["push", "-q", "origin", "feat"]);
    git_out(w.dir(), &["checkout", "-q", "-b", "side", "origin/main"]);
    w.fx.write("side.txt", "x\n");
    git_out(w.dir(), &["add", "-A"]);
    git_out(w.dir(), &["commit", "-qm", "side"]);
    git_out(w.dir(), &["merge", "-q", "--no-edit", "feat"]);
    assert_marked(&w, "git push -u origin HEAD");
}

#[test]
fn a_commit_in_a_second_worktree_gets_its_mark() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    w.signoff();
    let trees = tempfile::tempdir().unwrap();
    let tree = trees.path().join("second");
    let path = tree.to_string_lossy().into_owned();
    git_out(w.dir(), &["worktree", "add", "-q", "-b", "two", &path]);
    std::fs::write(tree.join("two.txt"), "x\n").unwrap();
    git_out(&tree, &["add", "-A"]);
    git_out(&tree, &["commit", "-qm", "two"]);
    let (code, said) = w.agent(&format!(
        "git -C {} push origin two",
        path.replace('\\', "/")
    ));
    assert_eq!(code, 0, "{said}");
    let message = git_out(&tree, &["log", "-1", "--format=%B"]);
    assert!(message.contains(TRAILER), "{message}\n{said}");
    assert_not_marked(&w, &said);
}

/// An empty repo in the folder, as `git init` or a scaffold leaves it: `git add` refuses it.
#[test]
fn an_empty_repo_inside_does_not_keep_the_stop_hook_asking() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    let inner = w.dir().join("inner");
    std::fs::create_dir(&inner).unwrap();
    git_out(&inner, &["init", "-q"]);
    let run = w.preci_in(w.dir(), &["run"], "");
    assert!(run.status.success(), "{run:?}");
    assert_eq!(w.stop_in(w.dir()), 0, "{run:?}");
}

/// Everything a person has under way, as git sees it.
fn state_of(dir: &Path) -> String {
    [
        &["status", "--porcelain", "-uall"][..],
        &["ls-files", "--stage", "-v"],
        &["diff"],
        &["diff", "--cached"],
        &["count-objects"],
        &["stash", "list"],
    ]
    .map(|args| git_out(dir, args))
    .join("\n--\n")
}

#[test]
fn a_run_the_stop_hook_and_clear_leave_the_index_and_files_alone() {
    let files = [
        ("needed.txt", "x\n"),
        ("a.txt", "a\n"),
        ("b.txt", "b\n"),
        ("c.txt", "c\n"),
    ];
    let w = World::new(NEEDS_FILE, &files);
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
    w.fx.write("a.txt", "staged\n");
    git_out(w.dir(), &["add", "a.txt"]);
    w.fx.write("a.txt", "staged and edited\n");
    w.fx.write("new.txt", "x\n");
    git_out(w.dir(), &["add", "-N", "new.txt"]);
    w.fx.write("untracked.txt", "x\n");
    std::fs::remove_file(w.dir().join("b.txt")).unwrap();
    git_out(w.dir(), &["update-index", "--skip-worktree", "c.txt"]);
    let before = state_of(w.dir());
    let index = std::fs::read(w.dir().join(".git/index")).unwrap();
    w.preci_in(w.dir(), &["run"], "");
    w.stop_in(w.dir());
    assert_eq!(state_of(w.dir()), before);
    assert!(index == std::fs::read(w.dir().join(".git/index")).unwrap());
    let out = w.preci_in(w.dir(), &["signoff", "--clear"], "");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(w.message(), "work");
    let without_count = |s: &str| {
        let lines = s.lines().filter(|l| !l.contains("kilobytes"));
        lines.map(String::from).collect::<Vec<_>>()
    };
    assert_eq!(without_count(&state_of(w.dir())), without_count(&before));
}

/// A mark, then a message that a squash or a tool puts text behind. GitHub's `contains` finds it
/// anywhere, and a workflow from before the tree id skips on that alone.
fn old_mark_with_text_behind(message: &str) {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    git_out(w.dir(), &["commit", "-q", "--amend", "-m", message]);
    let (code, said) = git_hook(&w, "feat");
    assert_eq!(code, 1, "{said}");
}

#[test]
fn an_old_mark_in_a_squash_of_two_commits_is_held() {
    old_mark_with_text_behind(
        "Squashed commit of the following:\n\ncommit 2\n\n    second\n    \n    Preci-Verified: r_0123abcd 97af40e6891f46c2cdba90496b0c5f182f1ab27b\n\ncommit 1\n\n    first",
    );
}

#[test]
fn an_old_mark_with_other_trailers_in_a_paragraph_behind_it_is_held() {
    old_mark_with_text_behind(
        "work\n\nPreci-Verified: r_0123abcd 97af40e6891f46c2cdba90496b0c5f182f1ab27b\n\nCo-authored-by: t <t@example.com>",
    );
}

/// Told to skip it, but nobody edited it: nothing is wrong with the commit.
#[test]
fn a_skipped_file_without_an_edit_costs_no_mark() {
    for flag in ["--skip-worktree", "--assume-unchanged"] {
        let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n"), ("local.txt", "x\n")]);
        w.signoff();
        git_out(w.dir(), &["update-index", flag, "local.txt"]);
        assert_marked(&w, "git push origin feat");
        let listed = git_out(w.dir(), &["ls-files", "-v", "local.txt"]);
        assert!(!listed.starts_with('H'), "{flag} is gone: {listed}");
    }
}

/// A comment is no option: this push sends the branch.
#[test]
fn a_comment_behind_a_push_does_not_let_an_old_mark_out() {
    for command in [
        "git push origin feat # not --delete",
        "git push origin feat # -n would only try",
    ] {
        let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
        let old = format!("work\n\n{TRAILER}: r_0123abcd {}", "1".repeat(40));
        git_out(w.dir(), &["commit", "-q", "--amend", "-m", &old]);
        let (code, said) = w.agent(command);
        assert!(
            code == 2 || !w.message().contains(TRAILER),
            "{command}: {code} {said}"
        );
    }
}

const ONLY_SRC: &str = "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, --version]\n  src:\n    run: [git, --version]\n    paths: ['src/**']\n";

/// Many people work without branches.
#[test]
fn a_commit_right_on_main_gets_its_mark() {
    let w = World::new(ONLY_SRC, &[("src/a.txt", "x\n")]);
    w.signoff();
    git_out(w.dir(), &["checkout", "-q", "main"]);
    git_out(w.dir(), &["merge", "-q", "--ff-only", "feat"]);
    assert_marked(&w, "git push origin main");
}

/// Nothing is on a remote yet, so every check runs. A pass from the cache is as good.
#[test]
fn the_first_push_of_main_gets_its_mark() {
    let w = World::new(ONLY_SRC, &[("src/a.txt", "x\n")]);
    w.signoff();
    git_out(w.dir(), &["checkout", "-q", "main"]);
    git_out(w.dir(), &["merge", "-q", "--ff-only", "feat"]);
    git_out(w.dir(), &["update-ref", "-d", "refs/remotes/origin/main"]);
    let run = w.preci_in(w.dir(), &["run"], "");
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert_marked(&w, "git push -u origin main");
}

/// The base was never pushed, and what the change needs passed before.
#[test]
fn a_pass_from_the_cache_counts_without_a_pushed_base() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    w.signoff();
    git_out(w.dir(), &["update-ref", "-d", "refs/remotes/origin/main"]);
    for _ in 0..2 {
        let run = w.preci_in(w.dir(), &["run"], "");
        assert_eq!(run.status.code(), Some(0), "{run:?}");
    }
    assert_marked(&w, "git push origin feat");
}

/// What preci says to do has to end in a mark.
#[test]
fn the_advice_for_a_deleted_file_that_git_skips_works() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n"), ("local.txt", "x\n")]);
    w.signoff();
    git_out(w.dir(), &["update-index", "--skip-worktree", "local.txt"]);
    std::fs::remove_file(w.dir().join("local.txt")).unwrap();
    let (_, said) = w.agent("git push origin feat");
    assert_not_marked(&w, &said);
    assert!(said.contains("local.txt"), "{said}");
    assert!(said.contains("git sparse-checkout disable"), "{said}");
    git_out(w.dir(), &["sparse-checkout", "disable"]);
    assert_marked(&w, "git push origin feat");
}

/// A new file over the limit, next to nothing else that is new.
#[test]
fn a_large_new_file_is_no_reason_to_ask_for_ever() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    let big = std::fs::File::create(w.dir().join("big.bin")).unwrap();
    big.set_len(51 * 1024 * 1024).unwrap();
    drop(big);
    let out = w.preci_in(w.dir(), &["run"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(w.stop_in(w.dir()), 0);
}

#[test]
#[ignore = "a measurement, run it by name"]
fn measure_a_push_of_all_with_many_branches() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    let push = |command: &str| {
        let start = std::time::Instant::now();
        let (code, said) = w.agent(command);
        assert_eq!(code, 0, "{said}");
        start.elapsed()
    };
    push("git push origin feat");
    let few = push("git push --all origin");
    let head = git_out(w.dir(), &["rev-parse", "HEAD"]);
    for n in 0..100 {
        git_out(w.dir(), &["update-ref", &format!("refs/heads/b{n}"), &head]);
    }
    let same = push("git push --all origin");
    let main = git_out(w.dir(), &["rev-parse", "main"]);
    for n in 0..100 {
        git_out(w.dir(), &["update-ref", &format!("refs/heads/b{n}"), &main]);
    }
    let other = push("git push --all origin");
    println!("MEASURED branches: 2 {few:?}, 102 at HEAD {same:?}, 102 elsewhere {other:?}");
}

#[test]
#[ignore = "a measurement, run it by name"]
fn measure_one_skipped_file_in_a_big_repo() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    for n in 0..4000 {
        let dir = w.dir().join(format!("d{}", n % 40));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("f{n}.txt")), format!("{n}\n").repeat(500)).unwrap();
    }
    git_out(w.dir(), &["add", "-A"]);
    git_out(w.dir(), &["commit", "-q", "-m", "many"]);
    let out = w.preci_in(w.dir(), &["run"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stop = || {
        let start = std::time::Instant::now();
        assert_eq!(w.stop_in(w.dir()), 0);
        start.elapsed()
    };
    let plain = [stop(), stop()];
    git_out(w.dir(), &["update-index", "--skip-worktree", "work.txt"]);
    let skipped = [stop(), stop()];
    println!("MEASURED stop hook, 4000 files: {plain:?}, with one skipped file: {skipped:?}");
}

/// The pass cache, for an edit in a submodule that git was told to skip.
#[test]
fn a_saved_pass_does_not_hide_an_edit_in_a_skipped_submodule() {
    for flag in ["--skip-worktree", "--assume-unchanged"] {
        let (w, _sub) = with_submodule(NEEDS_SUB_FILE);
        let run = || w.preci_in(w.dir(), &["run"], "").status.code();
        git_out(w.dir(), &["update-index", flag, "sub"]);
        std::fs::write(w.dir().join("sub").join("needed.txt"), "x\n").unwrap();
        assert_eq!(run(), Some(0), "{flag}");
        std::fs::remove_file(w.dir().join("sub").join("needed.txt")).unwrap();
        assert_ne!(run(), Some(0), "{flag}: an old pass was used");
    }
}

/// Two pushes in one command: a mark of a branch that neither sends is nobody's business, and one of
/// the second push is.
#[test]
fn two_pushes_in_one_command_look_at_the_branches_they_send() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    git_out(w.dir(), &["checkout", "-q", "-b", "third"]);
    let old = format!("third\n\n{TRAILER}: r_0123abcd {}", "1".repeat(40));
    git_out(w.dir(), &["commit", "-q", "--allow-empty", "-m", &old]);
    git_out(w.dir(), &["checkout", "-q", "feat"]);
    let (code, said) = w.agent("git push --delete origin old && git push origin feat");
    assert_eq!(code, 0, "{said}");
    let (code, said) = w.agent("git push origin feat && git push origin third");
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("`third`"), "{said}");
}

/// What a build leaves in a submodule is part of no commit. The run of a push stays good.
#[test]
fn a_build_that_writes_into_a_submodule_keeps_its_result() {
    let config = "version: 1\nmode: block\nchecks:\n  build:\n    run: [git, -c, 'alias.x=!echo x > sub/out.txt', x]\n";
    let (w, _sub) = with_submodule(config);
    let run = w.preci_in(w.dir(), &["run"], "");
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    let (code, said) = w.agent("git push origin feat");
    assert_eq!(code, 0, "{said}");
}

/// A repo whose default branch has the submodule `sub`. The check `c` needs `sub/a.txt` and has
/// these `paths`, and `docs` is never needed.
fn with_paths(paths: &str) -> (World, tempfile::TempDir) {
    let config = format!(
        "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, --version]\n  c:\n    run: [git, hash-object, sub/a.txt]\n    paths: ['{paths}']\n  docs:\n    run: [git, hash-object, no-such-file]\n    paths: ['docs/**', 'sub2/**']\n"
    );
    let (w, sub) = with_submodule(&config);
    git_out(w.dir(), &["branch", "-f", "main"]);
    git_out(w.dir(), &["push", "-q", "origin", "main"]);
    (w, sub)
}

const UNDER_SUB: [&str; 4] = ["sub/**", "sub/x/*.c", "s*/lib/**", "**/*.c"];

/// git names the submodule and not the files in it, so nothing says that they don't match.
#[test]
fn a_commit_that_only_moves_a_submodule_runs_the_checks_of_its_files() {
    for paths in UNDER_SUB {
        let (w, _sub) = with_paths(paths);
        w.signoff();
        git_out(&w.dir().join("sub"), &["rm", "-q", "a.txt"]);
        git_out(&w.dir().join("sub"), &["commit", "-qm", "without it"]);
        git_out(w.dir(), &["commit", "-qam", "move the submodule"]);
        let run = w.preci_in(w.dir(), &["run"], "");
        assert_eq!(run.status.code(), Some(1), "{paths}: {run:?}");
        let (_, said) = w.agent("git push origin feat");
        assert_not_marked(&w, &said);
    }
}

#[test]
fn an_edit_in_a_submodule_runs_the_checks_of_its_files() {
    for hide in [false, true] {
        let (w, _sub) = with_paths("sub/x/*.c");
        w.fx.write("work2.txt", "x\n");
        git_out(w.dir(), &["add", "-A"]);
        git_out(w.dir(), &["commit", "-qm", "more"]);
        let green = w.preci_in(w.dir(), &["run"], "");
        assert!(green.status.success(), "control: {green:?}");
        if hide {
            git_out(w.dir(), &["update-index", "--skip-worktree", "sub"]);
        }
        std::fs::remove_file(w.dir().join("sub/a.txt")).unwrap();
        let run = w.preci_in(w.dir(), &["run"], "");
        assert_eq!(run.status.code(), Some(1), "hidden: {hide}: {run:?}");
    }
}

/// Its files are gone, or they are files of the repo itself now.
#[test]
fn a_commit_that_removes_a_submodule_runs_the_checks_of_its_files() {
    let (w, _sub) = with_paths("sub/x/*.c");
    git_out(w.dir(), &["rm", "-qf", "sub"]);
    git_out(w.dir(), &["commit", "-qm", "no submodule"]);
    let run = w.preci_in(w.dir(), &["run"], "");
    assert_eq!(run.status.code(), Some(1), "{run:?}");
}

/// The check `c` of [`with_paths`], with another `filter` than `paths`, on a commit that only moves
/// the submodule away from the file it needs.
fn moved_with(filter: &str) -> (World, tempfile::TempDir) {
    let config = format!(
        "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, --version]\n  c:\n    run: [git, hash-object, sub/a.txt]\n    {filter}\n"
    );
    let (w, sub) = with_submodule(&config);
    git_out(w.dir(), &["branch", "-f", "main"]);
    git_out(w.dir(), &["push", "-q", "origin", "main"]);
    git_out(&w.dir().join("sub"), &["rm", "-q", "a.txt"]);
    git_out(&w.dir().join("sub"), &["commit", "-qm", "without it"]);
    git_out(w.dir(), &["commit", "-qam", "move the submodule"]);
    (w, sub)
}

/// The list of files has only the submodule, so it can't answer what changed in it.
#[test]
fn a_condition_about_files_runs_the_check_when_a_submodule_moved() {
    let (w, _sub) = moved_with(r#"when: 'files.exists(f, f.startsWith("sub/x/"))'"#);
    w.signoff();
    let run = w.preci_in(w.dir(), &["run"], "");
    assert_eq!(run.status.code(), Some(1), "{run:?}");
    let (_, said) = w.agent("git push origin feat");
    assert_not_marked(&w, &said);
}

#[test]
fn a_condition_that_does_not_ask_about_files_still_skips_with_a_moved_submodule() {
    let (w, _sub) = moved_with(r#"when: 'branch == "other"'"#);
    let run = w.preci_in(w.dir(), &["run"], "");
    assert_eq!(run.status.code(), Some(0), "{run:?}");
}

/// Commit the link `link` to `to`. Through the index, because Windows may not allow real ones.
fn commit_link(w: &World, to: &str) {
    let text = w.cfg.path().join("target");
    std::fs::write(&text, to).unwrap();
    let id = git_out(
        w.dir(),
        &["hash-object", "-w", "--no-filters", &text.to_string_lossy()],
    );
    let entry = format!("120000,{id},link");
    git_out(w.dir(), &["update-index", "--add", "--cacheinfo", &entry]);
    git_out(w.dir(), &["commit", "-qm", to]);
    git_out(w.dir(), &["checkout", "-q", "-f", "HEAD", "--", "link"]);
}

/// Everything under the link is another file now, and git names only the link.
#[test]
fn a_link_to_another_folder_runs_the_checks_of_the_files_under_it() {
    for filter in [
        "paths: ['link/x/*.c']",
        r#"when: 'files.exists(f, f.startsWith("link/"))'"#,
    ] {
        let config = format!(
            "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, --version]\n  c:\n    run: [git, diff, --exit-code, --quiet, origin/main, HEAD, --, link]\n    {filter}\n"
        );
        let w = World::new(&config, &[("one/a.c", "1\n"), ("two/a.c", "2\n")]);
        w.signoff();
        commit_link(&w, "one");
        git_out(w.dir(), &["branch", "-f", "main"]);
        git_out(w.dir(), &["push", "-q", "origin", "main"]);
        commit_link(&w, "two");
        assert_eq!(git_out(w.dir(), &["status", "--porcelain"]), "", "control");
        let run = w.preci_in(w.dir(), &["run"], "");
        assert_eq!(run.status.code(), Some(1), "{filter}: {run:?}");
        let (_, said) = w.agent("git push origin feat");
        assert_not_marked(&w, &said);
    }
}
