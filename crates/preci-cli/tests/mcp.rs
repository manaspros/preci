//! `preci mcp` end to end: the real binary, speaking MCP over its stdin and stdout.

use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use assert_cmd::Command as Cmd;
use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::{Value, json};

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

fn git(dir: &Path, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?} failed");
}

/// A repo whose one committed check runs the fake tool with `args` (a YAML flow-list tail).
fn repo_with_fake(args: &str) -> FixtureRepo {
    let fx = fixture("empty");
    let tool =
        serde_json::to_string(&fake_tool_path().to_string_lossy().replace('\\', "/")).unwrap();
    fx.write(
        ".preci.yml",
        &format!("version: 1\nchecks:\n  fake:\n    run: [{tool}, {args}]\n"),
    );
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    fx
}

fn preci(fx: &FixtureRepo) -> Cmd {
    let mut cmd = Cmd::from_std(preci_testkit::preci_command());
    cmd.current_dir(fx.dir.path());
    for v in AGENT_ENV {
        cmd.env_remove(v);
    }
    cmd
}

/// Send `requests` to a fresh `preci mcp` and return its responses. Closing stdin ends the server.
fn mcp_session(fx: &FixtureRepo, requests: &[Value]) -> Vec<Value> {
    let mut child = preci_testkit::preci_command()
        .arg("mcp")
        .current_dir(fx.dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start preci mcp");
    let mut stdin = child.stdin.take().unwrap();
    for r in requests {
        writeln!(stdin, "{r}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().expect("preci mcp exits");
    assert!(
        out.status.success(),
        "preci mcp exited with {:?}",
        out.status
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON ({e}): {l}")))
        .collect()
}

fn init() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},
        "clientInfo":{"name":"test","version":"0"}}})
}

fn call(id: u64, name: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})
}

fn text(resp: &Value) -> String {
    resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {resp}"))
        .to_string()
}

#[test]
fn digest_matches_cli() {
    let fx = repo_with_fake("\"--exit\", \"1\"");
    let report: Value =
        serde_json::from_slice(&preci(&fx).args(["run", "--json"]).output().unwrap().stdout)
            .unwrap();
    let id = report["id"].as_str().expect("run id").to_string();

    // `preci digest --agent` is the CLI side of the same digest.
    let cli = preci(&fx)
        .args(["digest", &id, "--agent"])
        .output()
        .unwrap();
    let cli_text = String::from_utf8(cli.stdout).unwrap();

    let out = mcp_session(
        &fx,
        &[
            init(),
            call(2, "preci_digest", json!({"run": id})),
            call(3, "preci_digest", json!({})),
        ],
    );
    assert_eq!(text(&out[1]), cli_text.trim_end());
    assert_eq!(
        text(&out[2]),
        cli_text.trim_end(),
        "latest run is the default"
    );
    assert_eq!(out[1]["result"]["isError"], false);
}

const FAILING_JUNIT: &str = r#"<?xml version="1.0"?>
<testsuites><testsuite name="s" tests="2" failures="1">
<testcase classname="billing" name="rounds cents"><failure message="expected 1 to be 1.01">trace</failure></testcase>
<testcase classname="billing" name="adds"/>
</testsuite></testsuites>
"#;

const FAILING_OUTPUT: &str = "starting suite\nAssertionError: expected 1 to be 1.01 zebramarker\n    at billing.rounds (src/billing.js:12)\ndone\n";

fn quoted(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap()
}

/// A repo whose `tests` check writes a failing JUnit report and prints `FAILING_OUTPUT`.
/// The returned temp dir holds the files the check copies from, so keep it alive.
fn repo_with_failing_tests() -> (FixtureRepo, tempfile::TempDir) {
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("junit.xml"), FAILING_JUNIT).unwrap();
    std::fs::write(src.path().join("out.txt"), FAILING_OUTPUT).unwrap();
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nchecks:\n  tests:\n    kind: test\n    run: [{tool}, \"--write-file\", \".preci/out/j.xml\", \"--from\", {junit}, \"--stdout-file\", {out}, \"--exit\", \"1\"]\n    report: {{ format: junit, path: .preci/out/j.xml }}\n",
            tool = quoted(&fake_tool_path()),
            junit = quoted(&src.path().join("junit.xml")),
            out = quoted(&src.path().join("out.txt")),
        ),
    );
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    (fx, src)
}

fn run_json(fx: &FixtureRepo) -> Value {
    serde_json::from_slice(&preci(fx).args(["run", "--json"]).output().unwrap().stdout).unwrap()
}

#[test]
fn search_log_history_wait_and_rerun_work_on_a_real_failing_run() {
    let (fx, _src) = repo_with_failing_tests();
    let report = run_json(&fx);
    let id = report["id"].as_str().unwrap().to_string();
    let test_id = report["checks"][0]["failures"][0]["test_id"]
        .as_str()
        .expect("the junit failure has a test id")
        .to_string();
    assert!(test_id.contains("rounds cents"), "{test_id}");

    // Search, then read the hit's range with preci_log.
    let out = mcp_session(
        &fx,
        &[
            init(),
            call(2, "preci_search", json!({"query": "zebramarker"})),
        ],
    );
    let found = text(&out[1]);
    assert_eq!(out[1]["result"]["isError"], false, "{found}");
    assert!(
        found.contains("zebramarker"),
        "snippet text missing: {found}"
    );
    let hit = found.lines().next().unwrap();
    assert!(hit.starts_with(&format!("{id} tests lines ")), "{hit}");
    let range = hit
        .split("lines ")
        .nth(1)
        .unwrap()
        .split(':')
        .next()
        .unwrap();
    let (from, to) = range.split_once('-').unwrap();
    let (from, to): (u64, u64) = (from.parse().unwrap(), to.parse().unwrap());

    let out = mcp_session(
        &fx,
        &[
            init(),
            call(
                2,
                "preci_log",
                json!({"run": id, "check": "tests", "from": from, "to": to}),
            ),
            call(
                3,
                "preci_log",
                json!({"run": id, "check": "tests", "from": 1, "to": 200}),
            ),
            call(4, "preci_history", json!({"test": test_id})),
            call(5, "preci_wait", json!({"run": id, "timeout_s": 5})),
            call(
                6,
                "preci_rerun",
                json!({"check": "tests", "tests": [test_id]}),
            ),
            call(
                7,
                "preci_search",
                json!({"query": "zebramarker", "check": "nope"}),
            ),
        ],
    );
    let lines = text(&out[1]);
    assert!(
        lines.contains("zebramarker"),
        "log range {from}-{to}: {lines}"
    );
    let whole = text(&out[2]);
    assert_eq!(whole.lines().next(), Some("starting suite"), "{whole}");
    assert!(whole.contains("at billing.rounds"));
    let history = text(&out[3]);
    assert!(
        history.contains("failed in 1 of the last 1 runs"),
        "{history}"
    );
    assert!(history.contains(&id), "{history}");
    let cli = preci(&fx)
        .args(["digest", &id, "--agent"])
        .output()
        .unwrap();
    assert_eq!(
        text(&out[4]),
        String::from_utf8(cli.stdout).unwrap().trim_end()
    );
    let rerun = text(&out[5]);
    assert!(rerun.starts_with("preci ✗"), "{rerun}");
    assert!(rerun.contains("reran the whole check"), "{rerun}");
    assert!(
        text(&out[6]).starts_with("No log lines match"),
        "{}",
        text(&out[6])
    );
}

#[test]
fn wait_times_out_politely_then_returns_the_digest() {
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("open");
    let fx = repo_with_fake(&format!(
        "\"--wait-for-file\", {}, \"--exit\", \"1\"",
        quoted(&gate)
    ));
    // Read just the id line: on Windows the background run may inherit the pipe, so waiting for
    // end-of-output would wait for the whole run.
    let mut starter = preci_testkit::preci_command()
        .args(["run", "--detach"])
        .current_dir(fx.dir.path())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut id = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(starter.stdout.take().unwrap()),
        &mut id,
    )
    .unwrap();
    starter.wait().unwrap();
    let id = id.trim().to_string();
    assert!(id.starts_with("r_"), "{id:?}");
    // One session with stdin kept open until both answers are read.
    let mut child = preci_testkit::preci_command()
        .arg("mcp")
        .current_dir(fx.dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut read = || -> Value {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line:?}"))
    };
    writeln!(stdin, "{}", init()).unwrap();
    assert_eq!(read()["id"], 1);

    let t = std::time::Instant::now();
    writeln!(
        stdin,
        "{}",
        call(2, "preci_wait", json!({"run": id, "timeout_s": 1}))
    )
    .unwrap();
    let first = read();
    assert!(
        t.elapsed() >= std::time::Duration::from_millis(900),
        "{:?}",
        t.elapsed()
    );
    let first_text = text(&first);
    assert!(
        first_text.contains("still running") && first_text.contains("Call preci_wait again"),
        "{first_text}"
    );
    assert_eq!(first["result"]["isError"], false);

    // The run is still blocked on its gate, as the first answer said. Let it finish: this wait is
    // woken by the run finishing, not by its timeout.
    std::fs::write(&gate, "").unwrap();
    writeln!(
        stdin,
        "{}",
        call(3, "preci_wait", json!({"run": id, "timeout_s": 60}))
    )
    .unwrap();
    let second = read();
    assert!(text(&second).starts_with("preci ✗"), "{}", text(&second));
    assert!(
        t.elapsed() < std::time::Duration::from_secs(55),
        "the wait ran to its timeout instead of waking on completion"
    );

    writeln!(
        stdin,
        "{}",
        call(4, "preci_wait", json!({"run": id, "timeout_s": 0}))
    )
    .unwrap();
    let bad = read();
    assert_eq!(bad["result"]["isError"], true);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn status_and_errors_work_on_a_real_run() {
    let fx = repo_with_fake("\"--exit\", \"1\"");
    let id = run_json(&fx)["id"].as_str().unwrap().to_string();
    let out = mcp_session(
        &fx,
        &[
            init(),
            call(2, "preci_status", json!({})),
            call(3, "preci_digest", json!({"run": "../../etc"})),
        ],
    );
    assert!(text(&out[1]).contains(&id), "{}", text(&out[1]));
    assert_eq!(out[2]["result"]["isError"], true);
    assert!(text(&out[2]).contains("no run called"));
}

#[test]
fn outside_a_repo_the_tools_explain_what_to_do() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = preci_testkit::preci_command()
        .arg("mcp")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{}", call(1, "preci_status", json!({}))).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let resp: Value =
        serde_json::from_slice(out.stdout.split(|b| *b == b'\n').next().unwrap()).unwrap();
    assert_eq!(resp["result"]["isError"], true);
    assert!(text(&resp).contains("git init"));
}

#[test]
fn closing_stdin_during_a_wait_ends_the_server_cleanly() {
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("open");
    let fx = repo_with_fake(&format!(
        "\"--wait-for-file\", {}, \"--exit\", \"1\"",
        quoted(&gate)
    ));
    let mut starter = preci_testkit::preci_command()
        .args(["run", "--detach"])
        .current_dir(fx.dir.path())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut id = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(starter.stdout.take().unwrap()),
        &mut id,
    )
    .unwrap();
    starter.wait().unwrap();
    let id = id.trim().to_string();

    let mut child = preci_testkit::preci_command()
        .arg("mcp")
        .current_dir(fx.dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{}", init()).unwrap();
    writeln!(
        stdin,
        "{}",
        call(2, "preci_wait", json!({"run": id, "timeout_s": 120}))
    )
    .unwrap();
    writeln!(stdin, "{}", call(3, "preci_status", json!({}))).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(800));
    let closed = std::time::Instant::now();
    drop(stdin); // no cancel: the client just goes away

    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "exit status {:?}", out.status);
    // The run is held on its gate and the wait asked for 120 s, so a server that did not notice
    // the close would still be waiting here. The bound is loose for a busy machine.
    assert!(
        closed.elapsed() < std::time::Duration::from_secs(30),
        "took {:?} to stop after stdin closed",
        closed.elapsed()
    );
    std::fs::write(&gate, "").unwrap(); // let the background run finish
    // Requests queued before the close are still answered.
    let ids: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].clone())
        .collect();
    assert_eq!(ids, [json!(1), json!(2), json!(3)]);
}

/// Only a person can approve commands, so calling a tool again does not help.
#[test]
fn a_run_that_waits_for_approval_does_not_suggest_a_rerun() {
    let fx = repo_with_fake("\"--exit\", \"0\"");
    let dir = fx.repo.common_dir.join("preci/runs/r_aaaaaaaa");
    let why =
        "these commands must be approved by a person. Ask the user to run: preci approve policy";
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("started"), "").unwrap();
    preci_cli::pipeline::mark_blocked(&dir, why);
    let out = mcp_session(
        &fx,
        &[
            init(),
            call(2, "preci_status", json!({})),
            call(3, "preci_wait", json!({"run": "r_aaaaaaaa"})),
        ],
    );
    for answer in &out[1..] {
        assert_eq!(text(answer), format!("preci: {why}"));
        assert_eq!(answer["result"]["isError"], true);
    }
}
