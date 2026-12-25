//! `preci hook git pre-push` and `preci hook codex ...` through the real binary.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use preci_agents::githook::script;
use preci_testkit::{FixtureRepo, fake_tool_path, fixture, write_program};
use serde_json::json;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

fn preci_exe() -> std::path::PathBuf {
    preci_testkit::preci_exe()
}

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

fn quoted(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap()
}

/// A repo whose only check runs the fake tool, which exits `exit`, plus a bare `origin` with the
/// pre-push hook installed.
fn repo(mode: &str, exit: i32) -> (FixtureRepo, tempfile::TempDir) {
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nmode: {mode}\nchecks:\n  fake:\n    run: [{}, \"--exit\", \"{exit}\"]\n",
            quoted(&fake_tool_path())
        ),
    );
    git_ok(fx.dir.path(), &["add", "-A"]);
    git_ok(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    let remote = tempfile::tempdir().unwrap();
    git_ok(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
    git_ok(
        fx.dir.path(),
        &["remote", "add", "origin", &remote.path().to_string_lossy()],
    );
    let hooks = fx.repo.common_dir.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-push");
    write_program(&hook, script(&preci_exe()));
    (fx, remote)
}

fn remote_has_main(remote: &Path) -> bool {
    git(remote, &["rev-parse", "--verify", "-q", "refs/heads/main"])
        .status
        .success()
}

fn hook_cmd(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = preci_testkit::preci_command();
    cmd.args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for v in AGENT_ENV {
        cmd.env_remove(v);
    }
    cmd
}

fn run_hook(mut cmd: Command, stdin: &str) -> (i32, String, String) {
    let mut child = cmd.spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn githook_blocks_push_to_local_remote() {
    let (fx, remote) = repo("block", 1);
    let out = git(fx.dir.path(), &["push", "origin", "main"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the push must fail: {stderr}");
    assert!(stderr.contains("preci"), "{stderr}");
    assert!(
        stderr.contains("fake"),
        "the digest names the check: {stderr}"
    );
    assert!(!remote_has_main(remote.path()), "nothing may be pushed");
}

#[test]
fn githook_lets_a_passing_push_through() {
    let (fx, remote) = repo("block", 0);
    let out = git(fx.dir.path(), &["push", "origin", "main"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(remote_has_main(remote.path()));
}

#[test]
fn githook_warn_mode_prints_the_digest_and_pushes() {
    let (fx, remote) = repo("warn", 1);
    let out = git(fx.dir.path(), &["push", "origin", "main"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("fake"), "{stderr}");
    assert!(remote_has_main(remote.path()));
}

#[cfg(debug_assertions)] // PRECI_FORCE_PANIC is honoured in debug builds only (R7)
#[test]
fn a_crash_of_the_githook_holds_the_push_and_is_logged() {
    let (fx, _remote) = repo("block", 1);
    let mut cmd = hook_cmd(fx.dir.path(), &["hook", "git", "pre-push", "origin", "x"]);
    cmd.env("PRECI_FORCE_PANIC", "1");
    let (code, _, stderr) = run_hook(cmd, "");
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("so this was blocked"), "{stderr}");
    assert!(stderr.contains("run `preci doctor`"), "{stderr}");
    let log =
        std::fs::read_to_string(fx.repo.common_dir.join("preci").join("hook-errors.log")).unwrap();
    assert!(log.contains("git pre-push"), "{log}");
}

#[test]
fn githook_script_does_not_block_when_preci_is_gone() {
    let fx = fixture("empty");
    let hooks = fx.repo.common_dir.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-push");
    write_program(&hook, script(Path::new("/no/such/preci")));
    let remote = tempfile::tempdir().unwrap();
    git_ok(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
    git_ok(
        fx.dir.path(),
        &["remote", "add", "origin", &remote.path().to_string_lossy()],
    );
    let out = git(fx.dir.path(), &["push", "origin", "main"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn codex_payload(dir: &Path, command: &str) -> String {
    json!({
        "session_id": "s", "hook_event_name": "PreToolUse", "model": "gpt-5",
        "tool_name": "Bash", "tool_input": {"command": command},
        "cwd": dir.to_string_lossy(),
    })
    .to_string()
}

#[test]
fn codex_pre_tool_use_blocks_a_failing_push_with_exit_2() {
    let (fx, _remote) = repo("block", 1);
    let cmd = hook_cmd(fx.dir.path(), &["hook", "codex", "pre-tool-use"]);
    let (code, _, stderr) = run_hook(cmd, &codex_payload(fx.dir.path(), "git push origin main"));
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.starts_with("preci ✗"), "{stderr}");
}

#[test]
fn codex_pre_tool_use_ignores_other_commands() {
    let fx = fixture("empty");
    let cmd = hook_cmd(fx.dir.path(), &["hook", "codex", "pre-tool-use"]);
    let (code, stdout, stderr) = run_hook(cmd, &codex_payload(fx.dir.path(), "ls -la"));
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, "", ""));
}

#[test]
fn codex_stop_answers_with_json_when_there_is_nothing_to_say() {
    let fx = fixture("empty");
    let cmd = hook_cmd(fx.dir.path(), &["hook", "codex", "stop"]);
    let payload = json!({"hook_event_name": "Stop", "cwd": fx.dir.path().to_string_lossy()});
    let (code, stdout, _) = run_hook(cmd, &payload.to_string());
    assert_eq!(code, 0);
    assert_eq!(stdout.trim(), "{}");
}

#[test]
fn githook_delete_only_push_passes_in_block_mode() {
    let (fx, remote) = repo("block", 1);
    // Put a branch on the remote without the hook, then delete it with the hook in place.
    git_ok(
        fx.dir.path(),
        &["push", "--no-verify", "origin", "main:feature"],
    );
    let out = git(fx.dir.path(), &["push", "origin", "--delete", "feature"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !git(
            remote.path(),
            &["rev-parse", "--verify", "-q", "refs/heads/feature"]
        )
        .status
        .success()
    );
}

/// A repo in which nothing runs: the push goes ahead, and nobody may take that for a pass.
#[test]
fn a_push_that_nothing_checks_says_so() {
    let hosted = "version: 1\nchecks:\n  a:\n    run: [\"x\"]\n    where: remote\n";
    for file in [None, Some(hosted)] {
        let (fx, remote) = repo("block", 0);
        match file {
            Some(text) => fx.write(".preci.yml", text),
            None => std::fs::remove_file(fx.dir.path().join(".preci.yml")).unwrap(),
        }
        git_ok(fx.dir.path(), &["add", "-A"]);
        git_ok(fx.dir.path(), &["commit", "-q", "-m", "none"]);
        let payload = codex_payload(fx.dir.path(), "git push origin main");
        let cmd = hook_cmd(fx.dir.path(), &["hook", "codex", "pre-tool-use"]);
        let (code, stdout, stderr) = run_hook(cmd, &payload);
        assert_eq!(code, 0, "{stderr}");
        let agent = format!("{stdout}{stderr}");
        assert!(agent.contains("nothing was checked"), "{file:?}: {agent}");

        let out = git(fx.dir.path(), &["push", "origin", "main"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert!(stderr.contains("nothing was checked"), "{file:?}: {stderr}");
        assert!(!stderr.contains('✓'), "{stderr}");
        assert!(remote_has_main(remote.path()));
    }
}

#[test]
fn githook_push_of_another_commit_is_skipped_with_a_note() {
    let (fx, remote) = repo("block", 1);
    git_ok(fx.dir.path(), &["checkout", "-q", "-b", "other"]);
    fx.write("other.txt", "x");
    git_ok(fx.dir.path(), &["add", "-A"]);
    git_ok(fx.dir.path(), &["commit", "-q", "-m", "other"]);
    git_ok(fx.dir.path(), &["checkout", "-q", "main"]);
    let out = git(fx.dir.path(), &["push", "origin", "other"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "preci: pushing a commit other than HEAD — not checked (run preci run on it first)"
        ),
        "{stderr}"
    );
    assert!(
        git(
            remote.path(),
            &["rev-parse", "--verify", "-q", "refs/heads/other"]
        )
        .status
        .success()
    );
    // The checked push of HEAD is still blocked.
    let out = git(fx.dir.path(), &["push", "origin", "main"]);
    assert!(!out.status.success());
}

#[cfg(debug_assertions)]
#[test]
fn a_crash_of_codexs_hooks_holds_the_push_and_not_the_stop() {
    let (fx, _remote) = repo("block", 1);
    let mut cmd = hook_cmd(fx.dir.path(), &["hook", "codex", "pre-tool-use"]);
    cmd.env("PRECI_FORCE_PANIC", "1");
    let (code, stdout, stderr) =
        run_hook(cmd, &codex_payload(fx.dir.path(), "git push origin main"));
    assert_eq!((code, stdout.as_str()), (2, ""));
    assert!(stderr.contains("so this was blocked"), "{stderr}");

    let mut cmd = hook_cmd(fx.dir.path(), &["hook", "codex", "stop"]);
    cmd.env("PRECI_FORCE_PANIC", "1");
    let payload = json!({"hook_event_name": "Stop", "cwd": fx.dir.path().to_string_lossy()});
    let (code, stdout, stderr) = run_hook(cmd, &payload.to_string());
    assert_eq!(code, 0);
    assert_eq!(
        stdout.trim(),
        "{}",
        "Stop must still print JSON when failing open"
    );
    assert!(stderr.contains("not blocking"), "{stderr}");
    let log =
        std::fs::read_to_string(fx.repo.common_dir.join("preci").join("hook-errors.log")).unwrap();
    assert!(
        log.contains("codex PreToolUse") && log.contains("codex Stop"),
        "{log}"
    );
}

#[test]
fn codex_stop_hands_the_agent_a_decision_block_outside_block_mode() {
    let (fx, _remote) = repo("warn", 0);
    git_ok(fx.dir.path(), &["checkout", "-q", "-b", "feat"]);
    fx.write("new.txt", "change");
    git_ok(fx.dir.path(), &["add", "-A"]);
    git_ok(fx.dir.path(), &["commit", "-q", "-m", "change"]);
    let cmd = hook_cmd(fx.dir.path(), &["hook", "codex", "stop"]);
    let payload = json!({"hook_event_name": "Stop", "cwd": fx.dir.path().to_string_lossy()});
    let (code, stdout, stderr) = run_hook(cmd, &payload.to_string());
    assert_eq!(code, 0, "{stderr}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).expect(&stdout);
    assert_eq!(v["decision"], "block", "{stdout}");
    assert!(v["reason"].as_str().unwrap().contains("preci run"));
    assert!(v.get("hookSpecificOutput").is_none());
}

/// git sets `GIT_DIR` for hooks when the push starts in a linked worktree. A test suite that
/// makes its own temp repo must still write there, not to the branch being pushed.
#[test]
fn a_push_from_a_linked_worktree_keeps_the_checks_out_of_the_users_repo() {
    let (fx, remote) = repo("block", 0);
    let scratch = tempfile::tempdir().unwrap();
    let tmp = quoted(scratch.path());
    let tmp = tmp.trim_matches('"');
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nmode: block\nchecks:\n  suite:\n    shell: true\n    run: ['git -C {tmp} init -q && git -C {tmp} -c user.name=x -c user.email=x@example.com commit -q --allow-empty -m suite']\n  needs-file:\n    run: [{}, \"--wait-for-file\", needed.txt, \"--wait-cap-ms\", \"100\"]\n",
            quoted(&fake_tool_path())
        ),
    );
    fx.write("needed.txt", "x\n");
    git_ok(fx.dir.path(), &["add", "-A"]);
    git_ok(fx.dir.path(), &["commit", "-q", "-m", "suite check"]);
    let trees = tempfile::tempdir().unwrap();
    let wt = trees.path().join("w");
    git_ok(
        fx.dir.path(),
        &["worktree", "add", "-q", "-b", "w", &wt.to_string_lossy()],
    );
    let rev = |dir: &Path, r: &str| {
        String::from_utf8(git(dir, &["rev-parse", r]).stdout)
            .unwrap()
            .trim()
            .to_string()
    };
    let before = rev(&wt, "HEAD");

    let out = git(&wt, &["push", "origin", "w"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        rev(&wt, "HEAD"),
        before,
        "the check moved the user's branch"
    );
    assert_eq!(rev(remote.path(), "refs/heads/w"), before);
    let log = git(scratch.path(), &["log", "--format=%s"]);
    assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "suite");

    // The worktree's own commit is what gets checked, not the main checkout's.
    std::fs::remove_file(wt.join("needed.txt")).unwrap();
    git_ok(&wt, &["commit", "-q", "-am", "breaks"]);
    let out = git(&wt, &["push", "origin", "w"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("needs-file"), "{stderr}");
    assert_eq!(rev(remote.path(), "refs/heads/w"), before);
}

/// [`repo`] with an `other` branch one commit ahead of `main`, and `main` checked out.
fn repo_with_other(exit: i32) -> (FixtureRepo, tempfile::TempDir) {
    let (fx, remote) = repo("block", exit);
    git_ok(fx.dir.path(), &["checkout", "-q", "-b", "other"]);
    git_ok(
        fx.dir.path(),
        &["commit", "-q", "--allow-empty", "-m", "other"],
    );
    git_ok(fx.dir.path(), &["checkout", "-q", "main"]);
    (fx, remote)
}

#[test]
fn githook_checks_head_when_other_refs_are_pushed_with_it() {
    for args in [
        &["push", "origin", "main", "other"][..],
        &["push", "origin", "--all"],
        &["push", "origin", ":gone", "main"],
        &["push", "origin", "main", "v-old"],
    ] {
        let (fx, remote) = repo_with_other(1);
        git_ok(fx.dir.path(), &["tag", "v-old", "other"]);
        git_ok(
            fx.dir.path(),
            &["push", "-q", "--no-verify", "origin", "other:gone"],
        );
        let out = git(fx.dir.path(), args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}: {stderr}");
        assert!(stderr.contains("fake"), "{args:?}: {stderr}");
        assert!(!remote_has_main(remote.path()), "{args:?}");
    }
}

#[test]
fn githook_names_the_refs_it_did_not_check() {
    let (fx, remote) = repo_with_other(0);
    let dir = fx.dir.path();
    git_ok(dir, &["tag", "v-old", "other"]);
    git_ok(dir, &["tag", "-a", "v-head", "-m", "release"]);
    let out = git(dir, &["push", "origin", "main", "other", "v-old", "v-head"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(remote_has_main(remote.path()));
    let note = stderr
        .lines()
        .find(|l| l.contains("not checked"))
        .unwrap_or_else(|| panic!("no note: {stderr}"));
    assert!(
        note.contains("`other`") && note.contains("`v-old`"),
        "{note}"
    );
    // An annotated tag of HEAD is the code that was checked.
    assert!(
        !note.contains("v-head") && !note.contains("`main`"),
        "{note}"
    );
}

/// Claude Code runs the agent hook, and then git runs its own for the same push.
fn push_as_claude(dir: &Path) -> (i32, std::process::Output) {
    let cmd = hook_cmd(dir, &["hook", "claude", "pre-tool-use"]);
    let payload = json!({
        "session_id": "s", "hook_event_name": "PreToolUse", "tool_name": "Bash",
        "tool_input": {"command": "git push origin main"}, "cwd": dir.to_string_lossy(),
    });
    let (code, _, _) = run_hook(cmd, &payload.to_string());
    (code, git(dir, &["push", "origin", "main"]))
}

/// [`repo`], whose check adds a line to a file each time it really runs.
fn counting_repo(mode: &str, exit: i32) -> (FixtureRepo, tempfile::TempDir, std::path::PathBuf) {
    let (fx, remote) = repo(mode, exit);
    let count = fx.repo.common_dir.join("ran.txt");
    let text = std::fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    let counting = format!(
        "[{}, --append-to, {}, ",
        quoted(&fake_tool_path()),
        quoted(&count)
    );
    fx.write(
        ".preci.yml",
        &text.replace(&format!("[{}, ", quoted(&fake_tool_path())), &counting),
    );
    git_ok(fx.dir.path(), &["commit", "-q", "-am", "count"]);
    (fx, remote, count)
}

fn times(count: &Path) -> usize {
    std::fs::read_to_string(count)
        .unwrap_or_default()
        .lines()
        .count()
}

#[test]
fn a_push_by_claude_with_both_hooks_runs_the_checks_once() {
    // A pass is saved. A failure that the mode lets through isn't, so git takes the agent's result.
    for (mode, exit) in [("block", 0), ("warn", 0), ("warn", 1)] {
        let (fx, remote, count) = counting_repo(mode, exit);
        let (code, pushed) = push_as_claude(fx.dir.path());
        let stderr = String::from_utf8_lossy(&pushed.stderr);
        assert_eq!(code, 0, "{mode} {exit}");
        assert!(pushed.status.success(), "{mode} {exit}: {stderr}");
        assert!(remote_has_main(remote.path()), "{mode} {exit}");
        assert_eq!(times(&count), 1, "{mode} {exit}: {stderr}");
        // git still says what failed.
        assert_eq!(
            stderr.contains("fake"),
            exit == 1,
            "{mode} {exit}: {stderr}"
        );
    }
}

#[test]
fn the_result_of_the_agent_hook_counts_once_and_only_for_the_same_files() {
    let (fx, _remote, count) = counting_repo("warn", 1);
    let dir = fx.dir.path();
    push_as_claude(dir);
    assert_eq!(times(&count), 1);
    // The next push is a new question.
    git_ok(dir, &["push", "origin", "main:again"]);
    assert_eq!(times(&count), 2);

    let (fx, _remote, count) = counting_repo("warn", 1);
    let dir = fx.dir.path();
    let cmd = hook_cmd(dir, &["hook", "claude", "pre-tool-use"]);
    let payload = json!({"tool_name": "Bash", "tool_input": {"command": "git push origin main"}, "cwd": dir.to_string_lossy()});
    run_hook(cmd, &payload.to_string());
    fx.write("new.txt", "x");
    git_ok(dir, &["push", "origin", "main"]);
    assert_eq!(
        times(&count),
        2,
        "the files are not the ones the agent hook checked"
    );
}

/// git that stays frozen, or froze often enough for one call: a red check still holds the push.
#[cfg(debug_assertions)] // the freeze hook is for debug builds only (R7)
#[test]
fn a_frozen_git_never_lets_a_red_check_through() {
    let calls = [
        "rev-parse --verify HEAD:2",
        "rev-parse:99",
        "merge-base:99",
        "ls-files:99",
        "ls-tree:99",
        "cat-file:99",
        "show:99",
    ];
    let mut through = Vec::new();
    for call in calls {
        let (fx, _remote) = repo("block", 1);
        let head = git(fx.dir.path(), &["rev-parse", "HEAD"]).stdout;
        let head = String::from_utf8_lossy(&head).trim().to_string();
        let push = format!(
            "refs/heads/main {head} refs/heads/main {}\n",
            "0".repeat(40)
        );
        let by_git = hook_cmd(fx.dir.path(), &["hook", "git", "pre-push", "origin", "x"]);
        let by_claude = hook_cmd(fx.dir.path(), &["hook", "claude", "pre-tool-use"]);
        let payload = codex_payload(fx.dir.path(), "git push origin main");
        for (who, mut cmd, stdin, held) in [
            ("git", by_git, &push, 1),
            ("claude", by_claude, &payload, 2),
        ] {
            cmd.env("PRECI_TEST_FREEZE_GIT", call)
                .env("PRECI_TEST_FROZEN_MS", "500");
            let (code, stdout, stderr) = run_hook(cmd, stdin);
            let says = format!("{stdout}{stderr}").contains("preci");
            if code != held || !says {
                through.push(format!("{who}, {call}: exit {code} {stdout}{stderr}"));
            }
        }
    }
    assert!(through.is_empty(), "{}", through.join("\n"));
}

/// A repo with a passing check and a test file that is deleted, and what the hooks say when git
/// gives the guard no answer.
#[cfg(debug_assertions)]
fn guard_blind(guard: &str, call: &str, who: &str) -> (i32, String, FixtureRepo) {
    let (fx, _remote) = repo("block", 0);
    let config = std::fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    fx.write(".preci.yml", &format!("guard: {guard}\n{config}"));
    fx.write("a.test.js", "test('a', () => expect(1).toBe(1));\n");
    git_ok(fx.dir.path(), &["add", "-A"]);
    git_ok(fx.dir.path(), &["commit", "-q", "-m", "a test"]);
    std::fs::remove_file(fx.dir.path().join("a.test.js")).unwrap();
    let head = git(fx.dir.path(), &["rev-parse", "HEAD"]).stdout;
    let head = String::from_utf8_lossy(&head).trim().to_string();
    let (mut cmd, stdin) = match who {
        "git" => (
            hook_cmd(fx.dir.path(), &["hook", "git", "pre-push", "origin", "x"]),
            format!(
                "refs/heads/main {head} refs/heads/main {}\n",
                "0".repeat(40)
            ),
        ),
        "claude" => (
            hook_cmd(fx.dir.path(), &["hook", "claude", "pre-tool-use"]),
            codex_payload(fx.dir.path(), "git push origin main"),
        ),
        _ => (hook_cmd(fx.dir.path(), &["run", "--json"]), String::new()),
    };
    cmd.env("PRECI_TEST_FREEZE_GIT", call)
        .env("PRECI_TEST_FROZEN_MS", "500");
    let (code, stdout, stderr) = run_hook(cmd, &stdin);
    (code, format!("{stdout}{stderr}"), fx)
}

#[cfg(debug_assertions)]
#[test]
fn a_guard_that_cannot_look_holds_the_push_in_block_mode() {
    let mut through = Vec::new();
    for call in ["diff --text:2"] {
        for (who, held) in [("git", 1), ("claude", 2)] {
            let (code, said, _fx) = guard_blind("block", call, who);
            if code != held || !said.contains("guard could not look") {
                through.push(format!("{who}, {call}: exit {code} {said}"));
            }
        }
    }
    assert!(through.is_empty(), "{}", through.join("\n"));
}

#[cfg(debug_assertions)]
#[test]
fn a_guard_that_cannot_look_lets_warn_go_but_nothing_is_verified() {
    let (code, said, _fx) = guard_blind("warn", "diff --text:2", "git");
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("guard could not look"), "{said}");
    let (code, said, _fx) = guard_blind("warn", "diff --text:2", "run");
    let report: serde_json::Value = serde_json::from_str(said.trim()).expect(&said);
    assert_eq!(code, 0, "{said}");
    assert!(report.get("tree").is_none_or(|t| t.is_null()), "{said}");
}
