//! What the final review of the local path found in the pass cache, `mode: async` and the exclude file.

use std::io::Write;
use std::path::{Path, PathBuf};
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
}

/// Passes when `needed.txt` exists.
const NEEDS_FILE: &str =
    "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, hash-object, needed.txt]\n";

const ASYNC: &str =
    "version: 1\nmode: async\nchecks:\n  fast:\n    run: [git, diff, --exit-code, HEAD]\n";

#[test]
fn an_exclude_file_that_is_not_utf8_keeps_its_lines() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    let file: PathBuf = w.fx.repo.common_dir.join("info").join("exclude");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    // "# geheim für mich" in Latin-1.
    std::fs::write(&file, b"# geheim f\xfcr mich\nsecrets.env\n").unwrap();
    let out = w.preci_in(w.dir(), &["run"], "");
    assert!(out.status.success(), "{out:?}");
    let now = std::fs::read(&file).unwrap();
    let kept = now.windows(11).any(|part| part == b"secrets.env");
    assert!(kept, "{:?}", String::from_utf8_lossy(&now));
}

/// `build` makes a file that git ignores and `test` reads it. `test` failed once, and `git clean` ran
/// before the next try. A fresh worktree has the same problem: the passes are shared, the file isn't.
#[test]
fn a_check_can_pass_again_after_the_output_of_a_cached_one_is_gone() {
    let config = "version: 1\nmode: block\nchecks:\n  build:\n    run: [git, archive, -o, out.zip, HEAD]\n  test:\n    run: [git, hash-object, out.zip, flag.tmp]\n    depends_on: [build]\n";
    let w = World::new(config, &[(".gitignore", "out.zip\nflag.tmp\n")]);
    let first = w.preci_in(w.dir(), &["run"], "");
    assert!(!first.status.success(), "flag.tmp is missing: {first:?}");
    std::fs::write(w.dir().join("flag.tmp"), "x").unwrap();
    std::fs::remove_file(w.dir().join("out.zip")).unwrap();
    let again = w.preci_in(w.dir(), &["run"], "");
    assert!(
        again.status.success(),
        "{}{}",
        String::from_utf8_lossy(&again.stdout),
        String::from_utf8_lossy(&again.stderr)
    );
}

/// Two agents in two worktrees: a pass of the first must not stand for the push of the second.
#[test]
fn a_background_failure_is_told_although_another_worktree_just_passed() {
    let w = World::new(ASYNC, &[]);
    let trees = tempfile::tempdir().unwrap();
    let tree = trees.path().join("second");
    let path = tree.to_string_lossy().into_owned();
    git_out(w.dir(), &["worktree", "add", "-q", "--detach", &path]);
    std::fs::write(tree.join("work.txt"), "broken\n").unwrap();
    let payload = json!({
        "tool_name": "Bash",
        "tool_input": {"command": "git push origin HEAD:refs/heads/second"},
        "cwd": tree,
    })
    .to_string();
    assert!(w.preci_in(w.dir(), &["run"], "").status.success());
    // Claude Code starts both hooks of a push at once.
    let woken = std::thread::scope(|s| {
        let rewake = s.spawn(|| w.preci_in(&tree, &["hook", "claude", "rewake"], &payload));
        let push = w.preci_in(&tree, &["hook", "claude", "pre-tool-use"], &payload);
        assert_eq!(push.status.code(), Some(0), "{push:?}");
        rewake.join().unwrap()
    });
    assert_eq!(woken.status.code(), Some(2), "{woken:?}");
}

/// Claude Code gives both hooks of a push the same `tool_use_id`. A newer push of the same worktree
/// has a run of its own.
#[test]
fn a_background_failure_is_told_although_a_newer_push_passes() {
    let w = World::new(ASYNC, &[]);
    let payload = |id: &str| {
        json!({
            "tool_name": "Bash",
            "tool_input": {"command": "git push origin feat"},
            "tool_use_id": id,
            "cwd": w.dir(),
        })
        .to_string()
    };
    let hook =
        |event: &str, id: &str| w.preci_in(w.dir(), &["hook", "claude", event], &payload(id));
    let ids = |out: &Output| {
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let at = said.find("run r_").expect(&said) + 4;
        said[at..at + 10].to_string()
    };
    w.fx.write("work.txt", "broken\n");
    let first = ids(&hook("pre-tool-use", "toolu_1"));
    assert_ne!(
        w.preci_in(w.dir(), &["wait", &first], "").status.code(),
        Some(0)
    );
    w.fx.write("work.txt", "work\n");
    let second = ids(&hook("pre-tool-use", "toolu_2"));
    let passed = w.preci_in(w.dir(), &["wait", &second], "");
    assert_eq!(passed.status.code(), Some(0), "{passed:?}");
    let woken = hook("rewake", "toolu_1");
    assert_eq!(woken.status.code(), Some(2), "{woken:?}");
    let woken = hook("rewake", "toolu_2");
    assert_eq!(woken.status.code(), Some(0), "{woken:?}");
}

/// `build` passed with these files before, but its output on the disk is of other ones.
#[test]
fn a_check_never_passes_with_the_output_of_other_files() {
    let config = "version: 1\nmode: block\nchecks:\n  build:\n    run: [git, archive, -o, out.tar, HEAD]\n    paths: [src.txt]\n  test:\n    run: [git, grep, -q, --no-index, 'go[o]d', --, out.tar]\n    depends_on: [build]\n";
    let w = World::new(config, &[(".gitignore", "out.tar\n"), ("src.txt", "bad\n")]);
    let commit = |text: &str, other: &str| {
        w.fx.write("src.txt", text);
        w.fx.write("other.txt", other);
        git_out(w.dir(), &["add", "-A"]);
        git_out(w.dir(), &["commit", "-q", "-m", "next"]);
        w.preci_in(w.dir(), &["run"], "").status.success()
    };
    assert!(!commit("bad 1\n", "a\n"), "control: this one fails");
    assert!(commit("good\n", "b\n"), "control: this one passes");
    assert!(
        !commit("bad 1\n", "c\n"),
        "passed with the output of `good`"
    );
}
