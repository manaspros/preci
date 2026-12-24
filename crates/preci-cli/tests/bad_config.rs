//! A `.preci.yml` that preci cannot use is the user's to fix: it holds the push and says why.

use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::json;

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("run git")
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `run:` value of a check that exits `code`.
fn exits(code: i32) -> String {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    format!("[{}, \"--exit\", \"{code}\"]", json!(tool))
}

/// Run preci in `dir` and return (exit code, stdout, stderr).
fn preci(dir: &Path, cfg: &Path, args: &[&str], stdin: &str) -> (i32, String, String) {
    let mut cmd = preci_testkit::preci_command();
    cmd.args(args)
        .current_dir(dir)
        .env("PRECI_CONFIG_DIR", cfg)
        .env("PRECI_TEST_POLL_MS", "100")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for v in [
        "CLAUDECODE",
        "CODEX_SANDBOX",
        "CURSOR_AGENT",
        "COPILOT_AGENT",
        "PRECI_HUMAN",
    ] {
        cmd.env_remove(v);
    }
    let mut child = cmd.spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn push_payload(dir: &Path, command: &str) -> String {
    json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": dir}).to_string()
}

fn bad_repo() -> (FixtureRepo, tempfile::TempDir) {
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nmode: blok\nchecks:\n  c:\n    run: {}\n",
            exits(0)
        ),
    );
    git_ok(fx.dir.path(), &["add", "-A"]);
    git_ok(fx.dir.path(), &["commit", "-q", "-m", "typo"]);
    (fx, tempfile::tempdir().unwrap())
}

fn hook(fx: &FixtureRepo, cfg: &Path, args: &[&str]) -> (i32, String, String) {
    let dir = fx.dir.path();
    preci(dir, cfg, args, &push_payload(dir, "git push origin main"))
}

fn assert_names_the_file(text: &str) {
    assert!(text.contains(".preci.yml"), "{text}");
    assert!(text.contains("preci doctor"), "{text}");
    assert!(!text.contains("internal error"), "{text}");
}

#[test]
fn agent_hooks_block_and_name_the_file_and_line() {
    let (fx, cfg) = bad_repo();
    for agent in ["claude", "codex"] {
        let (code, _, err) = hook(&fx, cfg.path(), &["hook", agent, "pre-tool-use"]);
        assert_eq!(code, 2, "{agent}: {err}");
        assert_names_the_file(&err);
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("blok"), "{err}");
    }
    // Nothing went wrong inside preci, so doctor must not list a hook error.
    assert!(!fx.repo.common_dir.join("preci/hook-errors.log").exists());
}

#[test]
fn an_unreadable_file_blocks_too() {
    let fx = fixture("empty");
    let cfg = tempfile::tempdir().unwrap();
    // Reading a folder as a file fails on every platform.
    std::fs::create_dir(fx.dir.path().join(".preci.yml")).unwrap();
    let (code, _, err) = hook(&fx, cfg.path(), &["hook", "claude", "pre-tool-use"]);
    assert_eq!(code, 2, "{err}");
    assert_names_the_file(&err);
}

#[test]
fn the_git_hook_blocks_only_when_it_would_have_checked() {
    let (fx, cfg) = bad_repo();
    let head = String::from_utf8(git(fx.dir.path(), &["rev-parse", "HEAD"]).stdout).unwrap();
    let head = head.trim();
    let zero = "0".repeat(40);
    let run = |refs: &str| {
        let args = ["hook", "git", "pre-push", "origin", "url"];
        preci(fx.dir.path(), cfg.path(), &args, refs)
    };
    let (code, _, err) = run(&format!("refs/heads/main {head} refs/heads/main {zero}\n"));
    assert_eq!(code, 1, "{err}");
    assert_names_the_file(&err);
    let (code, _, err) = run(&format!("(delete) {zero} refs/heads/x {head}\n"));
    assert_eq!((code, err.as_str()), (0, ""));
    let other = "1".repeat(40);
    let (code, _, err) = run(&format!("refs/heads/o {other} refs/heads/o {zero}\n"));
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("not checked"), "{err}");
}

#[test]
fn stop_only_warns_and_the_async_companion_stays_quiet() {
    let (fx, cfg) = bad_repo();
    fx.write("new.txt", "x");
    let (code, out, err) = preci(fx.dir.path(), cfg.path(), &["hook", "claude", "stop"], "{}");
    assert_eq!(code, 0, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).expect(&out);
    assert_names_the_file(
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap(),
    );
    let quiet = hook(&fx, cfg.path(), &["hook", "claude", "rewake"]);
    assert_eq!(quiet, (0, String::new(), String::new()));
}

/// A repo with this text as its committed `.preci.yml`.
fn repo_with(config: &str) -> (FixtureRepo, tempfile::TempDir) {
    let fx = fixture("empty");
    fx.write(".preci.yml", config);
    git_ok(fx.dir.path(), &["add", "-A"]);
    git_ok(fx.dir.path(), &["commit", "-q", "-m", "config"]);
    (fx, tempfile::tempdir().unwrap())
}

#[test]
fn a_bad_glob_or_a_dependency_cycle_blocks_and_is_named() {
    let run = exits(1);
    let glob = format!("version: 1\nchecks:\n  c:\n    run: {run}\n    paths: [\"src/{{a\"]\n");
    let cycle = format!(
        "version: 1\nchecks:\n  a:\n    run: {run}\n    depends_on: [b]\n  b:\n    run: {run}\n    depends_on: [a]\n"
    );
    for (config, names) in [(glob, ["`c`", "src/{a"]), (cycle, ["`a`", "`b`"])] {
        let (fx, cfg) = repo_with(&config);
        for (args, blocked) in [
            (vec!["hook", "claude", "pre-tool-use"], 2),
            (vec!["hook", "codex", "pre-tool-use"], 2),
            (vec!["run"], 1),
        ] {
            let (code, _, err) = hook(&fx, cfg.path(), &args);
            assert_eq!(code, blocked, "{args:?}: {err}");
            assert_names_the_file(&err);
            for name in names {
                assert!(err.contains(name), "{args:?}: no {name} in {err}");
            }
        }
        let args = ["hook", "git", "pre-push", "origin", "url"];
        let (code, _, err) = preci(fx.dir.path(), cfg.path(), &args, "");
        assert_eq!(code, 1, "{err}");
        assert_names_the_file(&err);
        let (code, out, err) = preci(fx.dir.path(), cfg.path(), &["doctor"], "");
        assert_ne!(code, 0, "{out}{err}");
        assert!(out.contains(names[0]), "{out}");
    }
}

#[test]
fn a_deleted_broken_file_is_named_as_the_one_on_the_base_branch() {
    let (fx, cfg) = bad_repo();
    std::fs::remove_file(fx.dir.path().join(".preci.yml")).unwrap();
    let (code, _, err) = hook(&fx, cfg.path(), &["hook", "claude", "pre-tool-use"]);
    assert_eq!(code, 2, "{err}");
    assert_names_the_file(&err);
    assert!(err.contains("on the base branch"), "{err}");
    assert!(err.contains("deleted here"), "{err}");
    assert!(err.contains("line 2"), "{err}");
}
