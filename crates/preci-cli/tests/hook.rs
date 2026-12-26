//! `preci hook claude ...` through the real binary.

use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use preci_testkit::{FixtureRepo, fixture};
use serde_json::json;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn hook(dir: &Path, sub: &str, stdin: &str, envs: &[(&str, &str)]) -> Out {
    let mut cmd = preci_testkit::preci_command();
    cmd.args(["hook", "claude", sub])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for v in AGENT_ENV {
        cmd.env_remove(v);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// Wall time of `preci --version` with the same working directory and the same three pipes
/// (stdin written, stdout and stderr read) as `hook`: process creation, pipe plumbing and exit,
/// with no hook work.
fn bare_start(dir: &Path, stdin: &str) -> Duration {
    let t = Instant::now();
    let mut child = preci_testkit::preci_command()
        .arg("--version")
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // `--version` never reads stdin, so the child may already be gone: ignore a broken pipe.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    let took = t.elapsed();
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    took
}

fn push_payload(dir: &Path) -> String {
    json!({
        "tool_name": "Bash",
        "tool_input": {"command": "git push origin main"},
        "cwd": dir.to_string_lossy(),
    })
    .to_string()
}

fn git(dir: &Path, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

fn node_repo(yml_mode: &str) -> Option<FixtureRepo> {
    let fx = fixture("node-vitest");
    if !fx.npm_install() {
        eprintln!("SKIP: npm not found");
        return None;
    }
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nmode: {yml_mode}\nchecks:\n  test:\n    run: [npm, test]\n    kind: test\n"
        ),
    );
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    Some(fx)
}

#[test]
fn fast_path_under_20ms() {
    let fx = fixture("empty");
    let payload = json!({"tool_name": "Bash", "tool_input": {"command": "ls -la"}, "cwd": fx.dir.path().to_string_lossy()}).to_string();
    // Warm up the file cache for both commands.
    hook(fx.dir.path(), "pre-tool-use", &payload, &[]);
    bare_start(fx.dir.path(), &payload);
    // The 20 ms budget is for the hook's own work, not for creating a process: that cost is
    // large on Windows and balloons when the machine is busy (other tests, other builds), which
    // made an absolute wall-clock limit flaky. So the hook is timed next to a bare
    // `preci --version` (same binary, same loader cost and pipes, no hook work), alternating
    // so both see the same load, and the budget applies to the difference.
    //
    // Scheduler noise only ever adds time, so the fastest sample of each kind is the best
    // estimate of its real cost. A regression adds its cost to every hook call, so it raises the
    // fastest hook sample as much as the median. Only a large one shows: starting git costs 24
    // to 33 ms on Windows, but opening SQLite (about 2 ms) or parsing a config (0.3 ms) is less
    // than the noise between runs. `fast_path_starts_no_process_and_reads_no_index_or_config`
    // catches those. Even so, a machine pinned at 100% CPU can delay every sample of one round, so a
    // round that is over budget is measured again (up to 3 rounds): noise does not repeat three
    // times in a row, a regression does.
    let limit = Duration::from_millis(20);
    let mut overheads = Vec::new();
    for _round in 0..3 {
        let mut hooked = Vec::new();
        let mut bare = Vec::new();
        for _ in 0..30 {
            let t = Instant::now();
            let out = hook(fx.dir.path(), "pre-tool-use", &payload, &[]);
            hooked.push(t.elapsed());
            assert_eq!(out.code, 0);
            assert!(out.stderr.is_empty(), "{}", out.stderr);
            bare.push(bare_start(fx.dir.path(), &payload));
        }
        hooked.sort();
        bare.sort();
        let overhead = hooked[0].as_secs_f64() - bare[0].as_secs_f64();
        eprintln!(
            "fast path: fastest hook {:?}, fastest bare start {:?}, overhead {:.1} ms (medians {:?} / {:?})",
            hooked[0],
            bare[0],
            overhead * 1000.0,
            hooked[15],
            bare[15]
        );
        overheads.push(overhead);
        if overhead < limit.as_secs_f64() {
            break;
        }
    }
    assert!(
        overheads.last().is_some_and(|o| *o < limit.as_secs_f64()),
        "hook costs more than a bare `preci --version` in all {} rounds (ms): {:?}; budget {limit:?}",
        overheads.len(),
        overheads
            .iter()
            .map(|o| (o * 1000.0).round())
            .collect::<Vec<_>>()
    );
    assert!(
        !fx.repo.common_dir.join("preci").exists(),
        "the fast path must not create state"
    );
}

#[test]
fn blocks_with_digest() {
    let Some(fx) = node_repo("block") else { return };
    fx.apply_break(false);
    let out = hook(
        fx.dir.path(),
        "pre-tool-use",
        &push_payload(fx.dir.path()),
        &[],
    );
    assert_eq!(out.code, 2, "stderr: {} log: {}", out.stderr, log_text(&fx));
    assert!(out.stderr.starts_with("preci ✗"), "{}", out.stderr);
}

#[test]
fn passes_through_on_green() {
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nmode: block\nchecks:\n  fake:\n    run: [{}]\n",
            serde_json::to_string(
                &preci_testkit::fake_tool_path()
                    .to_string_lossy()
                    .replace('\\', "/")
            )
            .unwrap()
        ),
    );
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    let out = hook(
        fx.dir.path(),
        "pre-tool-use",
        &push_payload(fx.dir.path()),
        &[],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

fn log_text(fx: &FixtureRepo) -> String {
    std::fs::read_to_string(fx.repo.common_dir.join("preci").join("hook-errors.log"))
        .unwrap_or_default()
}

#[test]
fn an_internal_error_holds_the_push() {
    let fx = fixture("empty");
    let out = hook(
        fx.dir.path(),
        "pre-tool-use",
        &push_payload(fx.dir.path()),
        &[("PRECI_FORCE_PANIC", "1")],
    );
    assert_eq!(out.code, 2);
    assert_eq!(out.stdout, "");
    assert!(out.stderr.contains("so this was blocked"), "{}", out.stderr);
    assert!(out.stderr.contains("run `preci doctor`"), "{}", out.stderr);
    let log = log_text(&fx);
    assert!(log.contains("PRECI_FORCE_PANIC"), "{log}");
    assert!(log.contains("panic"), "{log}");
    assert_eq!(log.lines().count(), 1, "{log}");
}

#[test]
fn malformed_config_blocks_and_names_the_file() {
    let fx = fixture("empty");
    fx.write(".preci.yml", "version: 1\nchecks: [this is: not valid\n");
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "bad config"]);
    let out = hook(
        fx.dir.path(),
        "pre-tool-use",
        &push_payload(fx.dir.path()),
        &[],
    );
    assert_eq!(out.code, 2, "{}", out.stderr);
    assert!(out.stderr.contains(".preci.yml"), "{}", out.stderr);
    assert!(!out.stderr.contains("not blocking"), "{}", out.stderr);
}

fn failing_check_repo() -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nmode: block\nchecks:\n  fake:\n    run: [{}, \"--exit\", \"1\"]\n",
            serde_json::to_string(
                &preci_testkit::fake_tool_path()
                    .to_string_lossy()
                    .replace('\\', "/")
            )
            .unwrap()
        ),
    );
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    fx
}

#[test]
fn git_dash_c_runs_the_checks_of_that_repo() {
    let fx = failing_check_repo();
    let elsewhere = tempfile::tempdir().unwrap();
    let payload = json!({
        "tool_name": "Bash",
        "tool_input": {"command": format!("git -C \"{}\" push", fx.dir.path().to_string_lossy())},
        "cwd": elsewhere.path().to_string_lossy(),
    })
    .to_string();
    let out = hook(elsewhere.path(), "pre-tool-use", &payload, &[]);
    assert_eq!(
        out.code,
        2,
        "{}{} log: {}",
        out.stdout,
        out.stderr,
        log_text(&fx)
    );
    assert!(out.stderr.starts_with("preci ✗"), "{}", out.stderr);
}

#[test]
fn stop_hook_outside_block_mode_adds_context_once() {
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        "version: 1\nmode: warn\nchecks:\n  c:\n    run: [\"true\"]\n",
    );
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    fx.write("new.txt", "change\n");
    let out = hook(fx.dir.path(), "stop", "{}", &[]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v: serde_json::Value = serde_json::from_str(out.stdout.trim()).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "Stop");
    assert!(
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("preci run")
    );
    let out = hook(fx.dir.path(), "stop", "{\"stop_hook_active\": true}", &[]);
    assert_eq!((out.code, out.stdout.as_str()), (0, ""));
}

#[test]
fn not_a_repo_hook_never_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let out = hook(dir.path(), "pre-tool-use", &push_payload(dir.path()), &[]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let out = hook(dir.path(), "stop", "{}", &[]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let out = hook(dir.path(), "pre-tool-use", "garbage", &[]);
    assert_eq!(out.code, 0);
}

#[test]
fn stop_hook_asks_for_a_run_when_changes_are_unchecked() {
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        "version: 1\nmode: block\nchecks:\n  c:\n    run: [\"true\"]\n",
    );
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    // clean tree on the default branch: nothing to check
    let out = hook(fx.dir.path(), "stop", "{}", &[]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    fx.write("new.txt", "change\n");
    let out = hook(fx.dir.path(), "stop", "{}", &[]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("preci run"), "{}", out.stderr);
}

#[test]
fn a_push_of_another_branch_says_it_was_not_checked() {
    const NOTE: &str =
        "preci: pushing a commit other than HEAD — not checked (run preci run on it first)";
    let push = |fx: &FixtureRepo, command: &str| {
        let payload = json!({
            "tool_name": "Bash", "tool_input": {"command": command},
            "cwd": fx.dir.path().to_string_lossy(),
        });
        hook(fx.dir.path(), "pre-tool-use", &payload.to_string(), &[])
    };
    let other = |fx: &FixtureRepo| {
        git(fx.dir.path(), &["checkout", "-q", "-b", "other"]);
        git(
            fx.dir.path(),
            &["commit", "-q", "--allow-empty", "-m", "other"],
        );
        git(fx.dir.path(), &["checkout", "-q", "main"]);
    };
    let fx = failing_check_repo();
    other(&fx);
    let out = push(&fx, "git push origin other");
    assert_eq!(out.code, 2, "HEAD is still checked: {}", out.stderr);
    assert!(out.stderr.contains(NOTE), "{}", out.stderr);

    let green = std::fs::read_to_string(fx.dir.path().join(".preci.yml"))
        .unwrap()
        .replace("\"1\"", "\"0\"");
    fx.write(".preci.yml", &green);
    git(fx.dir.path(), &["commit", "-q", "-am", "green"]);
    git(fx.dir.path(), &["branch", "same"]);
    let out = push(&fx, "git push origin other");
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v: serde_json::Value = serde_json::from_str(out.stdout.trim()).expect(&out.stdout);
    let context = v["hookSpecificOutput"]["additionalContext"].as_str();
    assert!(context.unwrap().contains(NOTE), "{}", out.stdout);
    let out = push(&fx, "git push origin main +other:renamed");
    assert!(out.stdout.contains("`other`"), "{}", out.stdout);
    for command in [
        "git push",
        "git push origin main",
        "git push -u origin HEAD:refs/heads/x",
        "git push origin same",
        "git push origin --delete other",
        "git push origin :other",
        "git push origin not-created-yet",
    ] {
        let out = push(&fx, command);
        assert_eq!((out.code, out.stdout.as_str()), (0, ""), "{command}");
    }
}

/// The budget test above can only see slow work. This one has no clock: with the tripwire set,
/// starting a process, opening the index or reading the config ends preci with exit code 97.
#[cfg(debug_assertions)] // PRECI_TEST_TRIPWIRE is honoured in debug builds only (R7)
#[test]
fn fast_path_starts_no_process_and_reads_no_index_or_config() {
    let fx = failing_check_repo();
    let dir = fx.dir.path();
    let run = |agent: &str, event: &str, command: &str, wire: &str| {
        let payload = json!({
            "tool_name": "Bash", "tool_input": {"command": command}, "cwd": dir.to_string_lossy(),
        });
        let mut child = preci_testkit::preci_command()
            .args(["hook", agent, event])
            .current_dir(dir)
            .env("PRECI_TEST_TRIPWIRE", wire)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes());
        child.wait().unwrap().code()
    };
    // Each wire works: a push does all three things.
    for wire in ["process", "config", "index"] {
        assert_eq!(
            run("claude", "pre-tool-use", "git push", wire),
            Some(97),
            "the `{wire}` wire is not connected"
        );
    }
    for (agent, event) in [
        ("claude", "pre-tool-use"),
        ("claude", "rewake"),
        ("codex", "pre-tool-use"),
    ] {
        for command in ["ls -la", "git status", "gh pr view"] {
            assert_eq!(
                run(agent, event, command, "process,config,index"),
                Some(0),
                "`{command}` left the fast path of `{agent} {event}`"
            );
        }
    }
}

#[test]
fn an_async_run_does_not_claim_that_the_guard_held_the_push() {
    let fx = failing_check_repo();
    let config = std::fs::read_to_string(fx.dir.path().join(".preci.yml"))
        .unwrap()
        .replace("\"1\"", "\"0\"")
        .replace("mode: block", "mode: async\nguard: block");
    // Editing .preci.yml itself is what the guard flags.
    fx.write(".preci.yml", &config);
    let preci = |args: &[&str], human: &str| {
        let out = preci_testkit::preci_command()
            .args(args)
            .current_dir(fx.dir.path())
            .env("PRECI_HUMAN", human)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let (code, digest) = preci(&["run", "--agent"], "");
    assert_eq!(code, Some(2), "{digest}");
    assert!(
        digest.starts_with("preci ✗ 1 guard flag to clear, 1 check passed"),
        "{digest}"
    );
    let id = digest
        .split("run ")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap();
    for text in [preci(&["digest", id], "1").1, preci(&["explain", id], "").1] {
        assert!(!text.contains("blocks the push"), "{text}");
        assert!(!text.contains("blocked by"), "{text}");
    }
    let explain = preci(&["explain", id], "").1;
    assert!(explain.contains("does not hold the push"), "{explain}");
    assert!(
        explain.contains(&format!("preci approve {id}")),
        "{explain}"
    );
}

/// A repo with a remote and these checks, each a line of arguments for the fake tool.
fn repo_with(top: &str, checks: &[(&str, &str)]) -> (FixtureRepo, tempfile::TempDir) {
    let fx = fixture("empty");
    let tool = preci_testkit::fake_tool_path()
        .to_string_lossy()
        .replace('\\', "/");
    let tool = serde_json::to_string(&tool).unwrap();
    let mut yml = format!("version: 1\n{top}checks:\n");
    for (name, args) in checks {
        yml.push_str(&format!("  {name}:\n    run: [{tool}{args}]\n"));
    }
    fx.write(".preci.yml", &yml);
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    let remote = tempfile::tempdir().unwrap();
    let url = remote.path().to_string_lossy().into_owned();
    git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
    git(fx.dir.path(), &["remote", "add", "origin", &url]);
    git(fx.dir.path(), &["push", "-q", "-u", "origin", "main"]);
    git(fx.dir.path(), &["switch", "-q", "-c", "feature"]);
    fx.write("work.txt", "work\n");
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "work"]);
    (fx, remote)
}

#[cfg(debug_assertions)] // PRECI_TEST_PUSH_LIMIT is honoured in debug builds only (R7)
const SHORT_LIMIT: (&str, &str) = ("PRECI_TEST_PUSH_LIMIT", "20s");
/// The limit is reached once one check has a result, not after 20 seconds of real time.
#[cfg(debug_assertions)]
const ONE_RESULT: (&str, &str) = ("PRECI_TEST_END_AFTER", "1");

#[cfg(debug_assertions)]
fn push(fx: &FixtureRepo, envs: &[(&str, &str)]) -> Out {
    let payload = json!({
        "tool_name": "Bash", "tool_input": {"command": "git push"},
        "cwd": fx.dir.path().to_string_lossy(),
    });
    hook(fx.dir.path(), "pre-tool-use", &payload.to_string(), envs)
}

#[cfg(debug_assertions)]
#[test]
fn over_the_limit_a_push_goes_ahead_and_names_what_was_not_finished() {
    let (fx, _remote) = repo_with(
        "on_no_resources: block\n",
        &[("quick", ""), ("slow", ", \"--sleep-ms\", \"120000\"")],
    );
    let out = push(&fx, &[SHORT_LIMIT, ONE_RESULT]);
    assert_eq!(out.code, 0, "{} {}", out.stderr, log_text(&fx));
    assert!(!out.stderr.contains("internal error"), "{}", out.stderr);
    assert!(
        out.stdout
            .contains("not checked: over 20 seconds. Not finished: slow."),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains('✓'), "{}", out.stdout);
    // Which one to do something about. No workflow runs it, so hosted CI is not offered.
    assert!(
        out.stdout.contains("Slowest: slow (") && !out.stdout.contains("preci ci-only"),
        "{}",
        out.stdout
    );
    // What was finished is kept: the next push doesn't run it again.
    let out = push(&fx, &[SHORT_LIMIT, ONE_RESULT]);
    let status = preci_testkit::preci_command()
        .args(["digest", "--json"])
        .current_dir(fx.dir.path())
        .output()
        .unwrap();
    let report: serde_json::Value = preci_testkit::json_of(&status);
    assert_eq!(report["checks"][0]["status"], "cached", "{}", out.stdout);
    assert_eq!(report["checks"][1]["status"], "failed", "never a pass");
}

#[cfg(debug_assertions)]
#[test]
fn over_the_limit_a_check_that_failed_holds_the_push() {
    let (fx, _remote) = repo_with(
        "",
        &[
            ("broken", ", \"--exit\", \"1\""),
            ("slow", ", \"--sleep-ms\", \"120000\""),
        ],
    );
    let out = push(&fx, &[SHORT_LIMIT, ONE_RESULT]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("1 of 2 checks failed"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr
            .contains("not checked: over 20 seconds. Not finished: slow."),
        "{}",
        out.stderr
    );
}

/// Two agents push the same commit: the second one waits for the run of the first.
#[cfg(debug_assertions)]
#[test]
fn over_the_limit_a_failure_that_the_other_run_knows_holds_the_push() {
    let (fx, _remote) = repo_with(
        "",
        &[
            ("broken", ", \"--say\", \"boom-4711\", \"--exit\", \"1\""),
            ("slow", ", \"--sleep-ms\", \"240000\""),
        ],
    );
    let payload = json!({
        "tool_name": "Bash", "tool_input": {"command": "git push"},
        "cwd": fx.dir.path().to_string_lossy(),
    });
    let mut first = preci_testkit::preci_command()
        .args(["hook", "claude", "pre-tool-use"])
        .current_dir(fx.dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut pipe = first.stdin.take().unwrap();
    std::io::Write::write_all(&mut pipe, payload.to_string().as_bytes()).unwrap();
    drop(pipe);
    let runs = fx.dir.path().join(".git/preci/runs");
    let knows = || {
        let dirs = std::fs::read_dir(&runs).into_iter().flatten().flatten();
        dirs.map(|d| std::fs::read_to_string(d.path().join("finished.txt")).unwrap_or_default())
            .any(|text| text.contains("failed\tbroken"))
    };
    let start = Instant::now();
    while !knows() && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let known = knows();
    let out = push(&fx, &[SHORT_LIMIT]);
    first.kill().unwrap();
    first.wait().unwrap();
    assert!(known, "the first run never said that the check failed");
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("boom-4711"), "{}", out.stderr);
    assert!(out.stderr.contains("Not finished: slow."), "{}", out.stderr);
}

/// A run that is killed, as an agent does after its own time limit, keeps what was done by then.
#[test]
fn a_pass_is_saved_the_moment_the_check_is_done() {
    let (fx, _remote) = repo_with(
        "",
        &[("quick", ""), ("slow", ", \"--sleep-ms\", \"120000\"")],
    );
    let mut child = preci_testkit::preci_command()
        .args(["run", "--agent"])
        .current_dir(fx.dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let passes = fx.dir.path().join(".git/preci/cache/pass");
    let saved = || std::fs::read_dir(&passes).is_ok_and(|mut files| files.next().is_some());
    let start = Instant::now();
    while !saved() && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let in_time = saved();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(in_time, "nothing was saved while the slow check ran");
    let out = preci_testkit::preci_command()
        .args(["run", "--only", "quick", "--json"])
        .current_dir(fx.dir.path())
        .output()
        .unwrap();
    let report: serde_json::Value = preci_testkit::json_of(&out);
    assert_eq!(report["checks"][0]["status"], "cached", "{report}");
}

/// Whoever only read something on a branch that is already pushed has nothing to check.
#[test]
fn the_stop_hook_is_silent_when_everything_is_pushed() {
    let (fx, _remote) = repo_with("", &[("quick", "")]);
    let dir = fx.dir.path();
    let stop = || hook(dir, "stop", "{}", &[]);
    assert_eq!(stop().code, 2, "the commit is not pushed yet");
    git(dir, &["push", "-q", "--no-verify", "origin", "feature"]);
    let out = stop();
    assert_eq!((out.code, out.stdout.as_str()), (0, ""), "{}", out.stderr);
    fx.write("new.txt", "change\n");
    assert_eq!(stop().code, 2, "a new file is something to check");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "more"]);
    assert_eq!(stop().code, 2, "a new commit too");
}
