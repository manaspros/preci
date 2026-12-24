//! What git's environment does to preci: settings are passed on, the repo git was told to use is
//! the one that gets checked, and a repo that preci cannot use is never a silent pass.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use preci_agents::githook::script;
use serde_json::json;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

fn git_cmd(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = preci_testkit::sandboxed("git");
    cmd.current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for v in AGENT_ENV {
        cmd.env_remove(v);
    }
    cmd
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = git_cmd(dir, args).output().expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn slashed(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn write_script(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A repo in `<tmp>/work` whose only check is the shell script `body`, with preci's pre-push
/// hook and a bare `origin` in `<tmp>/remote`.
struct Case {
    tmp: tempfile::TempDir,
}

impl Case {
    fn new(mode: &str, body: &str) -> Case {
        let case = Case {
            tmp: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(case.work()).unwrap();
        git_ok(&case.work(), &["init", "-q", "-b", "main"]);
        git_ok(&case.work(), &["config", "core.autocrlf", "false"]);
        case.fill(&case.work(), mode, body);
        git_ok(
            case.tmp.path(),
            &["init", "-q", "--bare", "-b", "main", "remote"],
        );
        let remote = slashed(&case.remote());
        git_ok(&case.work(), &["remote", "add", "origin", &remote]);
        case.install_hook(&case.work().join(".git"));
        case
    }

    fn fill(&self, dir: &Path, mode: &str, body: &str) {
        let config = format!("version: 1\nmode: {mode}\nchecks:\n  ci:\n    run: [bin/ci]\n");
        std::fs::write(dir.join(".preci.yml"), config).unwrap();
        write_script(&dir.join("bin/ci"), &format!("#!/bin/sh\n{body}\n"));
        git_ok(dir, &["add", "-A"]);
        git_ok(dir, &["commit", "-q", "-m", "checks"]);
    }

    fn install_hook(&self, git_dir: &Path) {
        write_script(
            &git_dir.join("hooks/pre-push"),
            &script(&preci_testkit::preci_exe()),
        );
    }

    fn work(&self) -> PathBuf {
        self.tmp.path().join("work")
    }

    fn remote(&self) -> PathBuf {
        self.tmp.path().join("remote")
    }

    fn pushed(&self) -> bool {
        git_cmd(&self.remote(), &["rev-parse", "-q", "--verify", "main"])
            .output()
            .unwrap()
            .status
            .success()
    }
}

fn preci(dir: &Path, args: &[&str], envs: &[(&str, &str)], stdin: &str) -> (i32, String, String) {
    let mut cmd = preci_testkit::preci_command();
    cmd.args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for v in AGENT_ENV {
        cmd.env_remove(v);
    }
    cmd.envs(envs.iter().copied());
    let mut child = cmd.spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr(&out),
    )
}

const PRE_PUSH: [&str; 5] = ["hook", "git", "pre-push", "origin", "url"];
/// git's own switch for "this folder belongs to someone else".
const OTHER_OWNER: (&str, &str) = ("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");

/// Passes when the setting arrived and nothing ties git to a repo.
const WANTS_SETTING: &str = "if [ -n \"${GIT_DIR+x}${GIT_WORK_TREE+x}${GIT_INDEX_FILE+x}${GIT_COMMON_DIR+x}${GIT_PREFIX+x}\" ]; then echo 'error: repo variables leaked'; exit 1; fi\n[ \"$(git config --get preci.token)\" = yes ] || { echo 'error: no setting'; exit 1; }";

#[test]
fn settings_from_the_environment_reach_the_checks_and_repo_variables_do_not() {
    let case = Case::new("block", WANTS_SETTING);
    let count = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "preci.token"),
        ("GIT_CONFIG_VALUE_0", "yes"),
    ];
    let (code, out, err) = preci(&case.work(), &["run", "--agent"], &count, "");
    assert_eq!(code, 0, "{out}{err}");

    // A new commit, so that no cached pass answers.
    git_ok(
        &case.work(),
        &["commit", "-q", "--allow-empty", "-m", "again"],
    );
    std::fs::remove_dir_all(case.work().join(".git/preci")).unwrap();
    // From a linked worktree git always sets GIT_DIR for its hooks.
    git_ok(
        &case.work(),
        &["worktree", "add", "-q", "-b", "side", "../side"],
    );
    let side = case.tmp.path().join("side");
    let args = ["-c", "preci.token=yes", "push", "origin", "side"];
    let out = git_cmd(&side, &args).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn safe_directory_from_the_environment_keeps_the_gate_on() {
    let case = Case::new("block", "echo 'error: boom'\nexit 1");
    // The hook alone: with a local remote, git itself would refuse the other end of the push.
    let envs = [
        OTHER_OWNER,
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "safe.directory"),
        ("GIT_CONFIG_VALUE_0", "*"),
    ];
    let (code, _, err) = preci(&case.work(), &PRE_PUSH, &envs, "");
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("1 of 1 check failed"), "{err}");
}

#[test]
fn a_repo_git_refuses_for_its_owner_blocks_with_gits_own_fix() {
    let case = Case::new("block", "exit 0");
    let says_so = |err: &str| {
        assert!(err.contains("another user"), "{err}");
        assert!(
            err.contains("git config --global --add safe.directory"),
            "{err}"
        );
        assert!(!err.contains("internal error"), "{err}");
    };
    let (code, _, err) = preci(&case.work(), &PRE_PUSH, &[OTHER_OWNER], "");
    assert_eq!(code, 1, "{err}");
    says_so(&err);
    let payload = json!({"tool_name": "Bash", "tool_input": {"command": "git push"},
        "cwd": case.work()})
    .to_string();
    for agent in ["claude", "codex"] {
        let args = ["hook", agent, "pre-tool-use"];
        let (code, _, err) = preci(&case.work(), &args, &[OTHER_OWNER], &payload);
        assert_eq!(code, 2, "{agent}: {err}");
        says_so(&err);
    }
    let (code, _, err) = preci(&case.work(), &["run"], &[OTHER_OWNER], "");
    assert_eq!(code, 1, "{err}");
    says_so(&err);
}

#[test]
fn a_repo_git_refuses_for_its_owner_only_warns_outside_block_mode() {
    for mode in ["warn", "async"] {
        let case = Case::new(mode, "exit 0");
        let (code, _, err) = preci(&case.work(), &PRE_PUSH, &[OTHER_OWNER], "");
        assert_eq!(code, 0, "{mode}: {err}");
        assert!(err.contains("safe.directory"), "{mode}: {err}");
        assert!(!err.contains("internal error"), "{mode}: {err}");
    }
}

/// The git folder is `<tmp>/store`, the files are in `<tmp>/files`, and neither names the other.
fn split_repo(body: &str) -> (Case, PathBuf, PathBuf) {
    let case = Case::new("block", body);
    let (store, files) = (case.tmp.path().join("store"), case.tmp.path().join("files"));
    std::fs::rename(case.work().join(".git"), &store).unwrap();
    std::fs::rename(case.work(), &files).unwrap();
    (case, store, files)
}

#[test]
fn a_push_with_an_explicit_git_dir_is_checked() {
    for (exit, body) in [
        (1, "echo 'error: boom'\nexit 1"),
        (
            0,
            "test -f .preci.yml && [ -z \"${GIT_DIR+x}${GIT_WORK_TREE+x}\" ]",
        ),
    ] {
        let (case, store, files) = split_repo(body);
        let (store_arg, files_arg) = (
            format!("--git-dir={}", slashed(&store)),
            format!("--work-tree={}", slashed(&files)),
        );
        for cwd in [case.tmp.path(), &files] {
            let args = [&store_arg, &files_arg, "push", "origin", "main"];
            let out = git_cmd(cwd, &args).output().unwrap();
            let err = stderr(&out);
            assert_eq!(out.status.success(), exit == 0, "{cwd:?}: {err}");
            assert_eq!(case.pushed(), exit == 0, "{cwd:?}: {err}");
            if exit == 1 {
                assert!(err.contains("1 of 1 check failed"), "{cwd:?}: {err}");
            }
        }
        let (store, files) = (slashed(&store), slashed(&files));
        let envs = [
            ("GIT_DIR", store.as_str()),
            ("GIT_WORK_TREE", files.as_str()),
        ];
        let (code, out, err) = preci(case.tmp.path(), &["run", "--agent"], &envs, "");
        assert_eq!(code, exit, "{out}{err}");
        assert!(out.contains("check"), "{out}{err}");
        // The background run is another process, and has to find the same repo.
        let (code, id, err) = preci(case.tmp.path(), &["run", "--detach"], &envs, "");
        assert_eq!(code, 0, "{err}");
        let args = ["wait", id.trim(), "--agent", "--timeout", "2m"];
        let (code, out, err) = preci(case.tmp.path(), &args, &envs, "");
        assert_eq!(code, exit, "{out}{err}");
    }
}

#[test]
fn git_dir_alone_does_not_make_a_subfolder_the_repo() {
    let case = Case::new("block", "echo 'error: boom'\nexit 1");
    let git_dir = slashed(&case.work().join(".git"));
    let sub = case.work().join("bin");
    let (code, out, err) = preci(&sub, &["run", "--agent"], &[("GIT_DIR", &git_dir)], "");
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("1 of 1 check failed"), "{out}{err}");
}

#[test]
fn a_git_hook_that_finds_no_repo_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let missing = slashed(&dir.path().join("nowhere"));
    for envs in [vec![], vec![("GIT_DIR", missing.as_str())]] {
        let (code, _, err) = preci(dir.path(), &PRE_PUSH, &envs, "");
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("nothing was checked"), "{err}");
        assert!(err.contains("preci doctor"), "{err}");
    }
}

#[test]
fn a_push_from_a_bare_repo_says_that_nothing_was_checked() {
    let case = Case::new("block", "exit 1");
    git_ok(
        case.tmp.path(),
        &["clone", "-q", "--bare", "work", "bare.git"],
    );
    let bare = case.tmp.path().join("bare.git");
    case.install_hook(&bare);
    let remote = slashed(&case.remote());
    let out = git_cmd(&bare, &["push", &remote, "main"]).output().unwrap();
    let err = stderr(&out);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("nothing was checked"), "{err}");
}

#[test]
fn a_push_from_inside_a_submodule_checks_the_submodule() {
    for (exit, body) in [
        (1, "echo 'error: boom in sub'\nexit 1"),
        (0, "test -f only-in-sub && [ -z \"${GIT_DIR+x}\" ]"),
    ] {
        let case = Case::new("block", body);
        let work = case.work();
        std::fs::write(work.join("only-in-sub"), "").unwrap();
        git_ok(&work, &["add", "-A"]);
        git_ok(&work, &["commit", "-q", "-m", "sub"]);
        let parent = case.tmp.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        git_ok(&parent, &["init", "-q", "-b", "main"]);
        git_ok(&parent, &["submodule", "add", "-q", "../work", "sub"]);
        git_ok(&parent, &["commit", "-q", "-m", "parent"]);
        let sub = parent.join("sub");
        let remote = slashed(&case.remote());
        git_ok(&sub, &["remote", "set-url", "origin", &remote]);
        case.install_hook(&parent.join(".git/modules/sub"));
        let out = git_cmd(&sub, &["push", "origin", "main"]).output().unwrap();
        let err = stderr(&out);
        assert_eq!(out.status.success(), exit == 0, "{err}");
        assert_eq!(case.pushed(), exit == 0, "{err}");
        if exit == 1 {
            assert!(err.contains("boom in sub"), "{err}");
        }
    }
}
