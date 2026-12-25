//! Runner tests. Every check runs the `preci-fake-tool` binary, so behaviour is identical on
//! Windows, macOS and Linux. The peak-memory test lives in `tests/rss.rs` so no other test in
//! the same binary can move the process's memory while it measures.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use preci_core::config::{CheckDef, CheckKind, Where};
use preci_core::report::{CheckStatus, SkipReason};
use preci_runner::{CheckExecution, Deadline, ExecPlan, RunEvent, RunOptions, execute};
use preci_testkit::fake_tool_path;

fn check(args: &[&str]) -> CheckDef {
    let mut run = vec![fake_tool_path().to_string_lossy().into_owned()];
    run.extend(args.iter().map(|a| (*a).to_string()));
    CheckDef {
        run,
        shell: false,
        cwd: None,
        env: BTreeMap::new(),
        timeout: None,
        depends_on: vec![],
        paths: vec![],
        report: None,
        parser: None,
        rerun_failed: 0,
        required: true,
        r#where: Where::Local,
        os: vec![],
        kind: CheckKind::Other,
        replaces: vec![],
        eval: None,
        host: None,
        when: None,
        fix: None,
        memory: None,
    }
}

fn plan(repo: &Path, checks: Vec<(&str, CheckDef)>) -> ExecPlan {
    ExecPlan {
        checks: checks
            .into_iter()
            .map(|(n, c)| (n.to_string(), c))
            .collect::<IndexMap<_, _>>(),
        repo_root: repo.to_path_buf(),
        run_dir: repo.join("runs").join("r1"),
        skip: HashMap::new(),
    }
}

fn opts(jobs: usize) -> RunOptions {
    RunOptions {
        jobs,
        default_timeout: Duration::from_secs(60),
        ..RunOptions::default()
    }
}

fn find<'a>(results: &'a [CheckExecution], name: &str) -> &'a CheckExecution {
    results
        .iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("no result for {name}"))
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("run tasklist");
        // Without a clear answer it may still be there.
        let gone = out.status.success() && !out.stdout.is_empty();
        !gone || String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .is_ok_and(|o| o.status.success())
    }
}

#[tokio::test]
async fn runs_independent_in_parallel() {
    // Each check announces itself and then waits for the other's announcement. Run one after the
    // other, the first would wait for a partner that never starts (and give up after the cap),
    // so the checks only both pass if they were running at the same time. No stopwatch: a busy
    // machine can slow process start-up as much as it likes without changing the answer.
    let dir = tempfile::tempdir().unwrap();
    let a_up = dir.path().join("a.up");
    let b_up = dir.path().join("b.up");
    let rendezvous = |mine: &Path, theirs: &Path| {
        check(&[
            "--touch-file",
            mine.to_str().unwrap(),
            "--wait-for-file",
            theirs.to_str().unwrap(),
            "--wait-cap-ms",
            "30000",
        ])
    };
    let p = plan(
        dir.path(),
        vec![
            ("a", rendezvous(&a_up, &b_up)),
            ("b", rendezvous(&b_up, &a_up)),
        ],
    );
    let results = execute(&p, &opts(2), |_| {}).await;
    assert_eq!(
        find(&results, "a").status,
        CheckStatus::Passed,
        "a never saw b running: checks did not overlap"
    );
    assert_eq!(
        find(&results, "b").status,
        CheckStatus::Passed,
        "b never saw a running: checks did not overlap"
    );
}

#[tokio::test]
async fn jobs_limit_is_respected() {
    let dir = tempfile::tempdir().unwrap();
    let p = plan(
        dir.path(),
        vec![
            ("a", check(&["--sleep-ms", "400"])),
            ("b", check(&["--sleep-ms", "400"])),
        ],
    );
    let started = Instant::now();
    let results = execute(&p, &opts(1), |_| {}).await;
    assert!(started.elapsed() >= Duration::from_millis(800));
    assert!(results.iter().all(|r| r.status == CheckStatus::Passed));
}

#[tokio::test]
async fn depends_on_order_and_skip() {
    let dir = tempfile::tempdir().unwrap();
    let mut b = check(&[]);
    b.depends_on = vec!["a".into()];
    let mut d = check(&[]);
    d.depends_on = vec!["b".into()];
    let p = plan(
        dir.path(),
        vec![
            ("a", check(&["--exit", "1"])),
            ("b", b),
            ("c", check(&[])),
            ("d", d),
        ],
    );
    let events = Mutex::new(Vec::new());
    let results = execute(&p, &opts(4), |e| {
        if let RunEvent::Finished(x) = e {
            events.lock().unwrap().push(x.name);
        }
    })
    .await;
    let a = find(&results, "a");
    assert_eq!(a.status, CheckStatus::Failed);
    assert_eq!(a.exit_code, Some(1));
    assert_eq!(
        find(&results, "b").status,
        CheckStatus::Skipped(SkipReason::DependencyFailed)
    );
    assert_eq!(
        find(&results, "d").status,
        CheckStatus::Skipped(SkipReason::DependencyFailed),
        "skips are transitive"
    );
    assert_eq!(find(&results, "c").status, CheckStatus::Passed);
    let finished = events.into_inner().unwrap();
    assert_eq!(finished.len(), 4, "one Finished event per check");
}

#[tokio::test]
async fn dependent_runs_after_dependency_passes() {
    let dir = tempfile::tempdir().unwrap();
    let mut b = check(&["--sleep-ms", "100"]);
    b.depends_on = vec!["a".into()];
    let p = plan(
        dir.path(),
        vec![("a", check(&["--sleep-ms", "300"])), ("b", b)],
    );
    let order = Mutex::new(Vec::new());
    let results = execute(&p, &opts(4), |e| match e {
        RunEvent::Started(n) => order.lock().unwrap().push(format!("start {n}")),
        RunEvent::Finished(x) => order.lock().unwrap().push(format!("end {}", x.name)),
        RunEvent::Line(..) | RunEvent::Waiting(..) => {}
    })
    .await;
    assert!(results.iter().all(|r| r.status == CheckStatus::Passed));
    assert_eq!(
        order.into_inner().unwrap(),
        ["start a", "end a", "start b", "end b"]
    );
}

#[tokio::test]
async fn planned_skips_are_reported_without_running() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = plan(dir.path(), vec![("a", check(&["--exit", "9"]))]);
    p.skip.insert("a".into(), SkipReason::PathsUnaffected);
    let results = execute(&p, &opts(2), |_| {}).await;
    assert_eq!(
        find(&results, "a").status,
        CheckStatus::Skipped(SkipReason::PathsUnaffected)
    );
    assert_eq!(find(&results, "a").exit_code, None);
}

#[tokio::test]
async fn timeout_kills_tree() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("grandchild.pid");
    let mut c = check(&[
        "--spawn-child-sleep-ms",
        "60000",
        "--sleep-ms",
        "60000",
        "--pid-file",
        pid_file.to_str().unwrap(),
    ]);
    c.timeout = Some(Duration::from_secs(1));
    let p = plan(dir.path(), vec![("slow", c)]);
    let started = Instant::now();
    let results = execute(&p, &opts(1), |_| {}).await;
    let took = started.elapsed();
    assert_eq!(find(&results, "slow").status, CheckStatus::TimedOut);
    // Killed at its 1 s timeout, not left to run its 60 s sleep. The bound is loose on purpose:
    // process start-up on a busy machine can take seconds, and 60 s is what failure looks like.
    assert!(took < Duration::from_secs(30), "took {took:?}");

    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("fake tool wrote the grandchild pid")
        .trim()
        .parse()
        .unwrap();
    // The kill is asynchronous on some platforms: allow a moment for the OS to reap it.
    // `pid_alive` shells out to `tasklist` on Windows, which can itself take seconds when the
    // machine is busy, so the deadline is generous; the loop ends as soon as the process is gone.
    let deadline = Instant::now() + Duration::from_secs(30);
    while pid_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!pid_alive(pid), "grandchild {pid} survived the timeout");
}

#[tokio::test]
async fn paths_with_spaces_and_unicode() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("dir with space").join("ünï");
    std::fs::create_dir_all(&cwd).unwrap();
    let src = dir.path().join("in put.txt");
    std::fs::write(&src, "hello").unwrap();
    let mut c = check(&[
        "--write-file",
        "marker ü.txt",
        "--from",
        src.to_str().unwrap(),
        "--echo-args",
    ]);
    c.cwd = Some(PathBuf::from("dir with space").join("ünï"));
    let p = plan(dir.path(), vec![("paths", c)]);
    let results = execute(&p, &opts(1), |_| {}).await;
    let r = find(&results, "paths");
    assert_eq!(r.status, CheckStatus::Passed);
    assert_eq!(
        std::fs::read_to_string(cwd.join("marker ü.txt")).unwrap(),
        "hello"
    );
    let log = std::fs::read_to_string(&r.log_path).unwrap();
    assert!(log.contains("arg: marker ü.txt"), "{log}");
    assert!(
        log.contains(&format!("arg: {}", src.to_str().unwrap())),
        "{log}"
    );
}

#[tokio::test]
async fn logs_written() {
    let dir = tempfile::tempdir().unwrap();
    let p = plan(
        dir.path(),
        vec![(
            "out",
            check(&["--stdout-lines", "3", "--stderr-lines", "2"]),
        )],
    );
    let lines = Mutex::new(Vec::new());
    let results = execute(&p, &opts(1), |e| {
        if let RunEvent::Line(name, line) = e {
            assert_eq!(name, "out");
            lines.lock().unwrap().push(line);
        }
    })
    .await;
    let r = find(&results, "out");
    assert!(r.log_path.is_file());
    let log = std::fs::read_to_string(&r.log_path).unwrap();
    let got: Vec<&str> = log.lines().collect();
    assert_eq!(
        got,
        [
            "stdout line 0",
            "stdout line 1",
            "stdout line 2",
            "stderr line 0",
            "stderr line 1"
        ],
        "stdout then stderr, in the order the tool wrote them"
    );
    assert_eq!(lines.into_inner().unwrap(), got);
}

#[tokio::test]
async fn binary_output_keeps_raw_bytes_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let p = plan(dir.path(), vec![("bin", check(&["--bytes", "1000"]))]);
    let lines = Mutex::new(Vec::new());
    let results = execute(&p, &opts(1), |e| {
        if let RunEvent::Line(_, l) = e {
            lines.lock().unwrap().push(l);
        }
    })
    .await;
    let log = std::fs::read(&find(&results, "bin").log_path).unwrap();
    let expected: Vec<u8> = (0..1000usize).map(|i| ((i + 0x80) % 256) as u8).collect();
    assert_eq!(log, expected);
    assert!(
        lines
            .into_inner()
            .unwrap()
            .iter()
            .any(|l| l.contains('\u{FFFD}')),
        "events decode lossily"
    );
}

#[tokio::test]
async fn shell_checks_run_through_the_platform_shell() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = check(&[]);
    c.shell = true;
    c.run = vec!["echo preci-shell-works".into()];
    let p = plan(dir.path(), vec![("sh", c)]);
    let results = execute(&p, &opts(1), |_| {}).await;
    let r = find(&results, "sh");
    assert_eq!(r.status, CheckStatus::Passed);
    let log = std::fs::read_to_string(&r.log_path).unwrap();
    assert!(log.contains("preci-shell-works"), "{log}");
}

#[tokio::test]
async fn missing_program_fails_with_a_message_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = check(&[]);
    c.run = vec!["definitely-not-a-real-program-preci".into()];
    let p = plan(dir.path(), vec![("nope", c)]);
    let results = execute(&p, &opts(1), |_| {}).await;
    let r = find(&results, "nope");
    assert_eq!(r.status, CheckStatus::Failed);
    assert_eq!(r.exit_code, None);
    let log = std::fs::read_to_string(&r.log_path).unwrap();
    assert!(log.contains("definitely-not-a-real-program-preci"), "{log}");
}

async fn wait_dead(pid: u32) -> bool {
    // Generous for the same reason as in `timeout_kills_tree`; returns as soon as it is gone.
    let deadline = Instant::now() + Duration::from_secs(30);
    // Gone once is gone: a second look could find a new process with the same number.
    while pid_alive(pid) {
        if Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

fn read_pid(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .expect("fake tool wrote the grandchild pid")
        .trim()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn lingering_grandchild_does_not_decide_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("gc.pid");
    // The tool exits 0 at once; its grandchild keeps the output pipe open for a minute.
    let c = check(&[
        "--spawn-child-sleep-ms",
        "60000",
        "--pid-file",
        pid_file.to_str().unwrap(),
    ]);
    let p = plan(dir.path(), vec![("daemon", c)]);
    let started = Instant::now();
    let results = execute(&p, &opts(1), |_| {}).await;
    let took = started.elapsed();
    let r = find(&results, "daemon");
    assert_eq!(r.status, CheckStatus::Passed);
    assert_eq!(r.exit_code, Some(0));
    // The grandchild holds the pipe for 60 s; the result must not wait for it. Loose bound, as
    // above: 60 s is what failure looks like.
    assert!(took < Duration::from_secs(30), "took {took:?}");
    assert!(wait_dead(read_pid(&pid_file)).await, "grandchild survived");
}

#[tokio::test]
async fn dropping_the_run_kills_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("gc.pid");
    let c = check(&[
        "--spawn-child-sleep-ms",
        "60000",
        "--sleep-ms",
        "60000",
        "--pid-file",
        pid_file.to_str().unwrap(),
    ]);
    let p = plan(dir.path(), vec![("long", c)]);
    let handle = tokio::spawn(async move { execute(&p, &opts(1), |_| {}).await });
    let deadline = Instant::now() + Duration::from_secs(60);
    while !pid_file.is_file() || std::fs::read_to_string(&pid_file).unwrap().is_empty() {
        assert!(Instant::now() < deadline, "tool never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pid = read_pid(&pid_file);
    assert!(pid_alive(pid));
    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());
    assert!(
        wait_dead(pid).await,
        "grandchild {pid} survived cancellation"
    );
}

#[tokio::test]
async fn shell_keeps_quoted_program_and_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let spaced = dir.path().join("dir with space");
    std::fs::create_dir_all(&spaced).unwrap();
    let tool = spaced.join(format!("fake tool{}", std::env::consts::EXE_SUFFIX));
    preci_testkit::install_program(fake_tool_path(), &tool);
    let input = spaced.join("in put.txt");
    std::fs::write(&input, "quoted-arg-arrived").unwrap();
    let mut c = check(&[]);
    c.shell = true;
    c.run = vec![format!(
        "\"{}\" --stdout-file \"{}\"",
        tool.display(),
        input.display()
    )];
    let p = plan(dir.path(), vec![("q", c)]);
    let results = execute(&p, &opts(1), |_| {}).await;
    let r = find(&results, "q");
    let log = std::fs::read_to_string(&r.log_path).unwrap();
    assert_eq!(r.status, CheckStatus::Passed, "{log}");
    assert!(log.contains("quoted-arg-arrived"), "{log}");
}

#[tokio::test]
async fn timeout_note_is_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = check(&["--stdout-lines", "1", "--sleep-ms", "60000"]);
    c.timeout = Some(Duration::from_secs(1));
    let p = plan(dir.path(), vec![("slow", c)]);
    let results = execute(&p, &opts(1), |_| {}).await;
    let r = find(&results, "slow");
    assert_eq!(r.status, CheckStatus::TimedOut);
    let log = std::fs::read_to_string(&r.log_path).unwrap();
    assert!(log.contains("stdout line 0"), "{log}");
    assert!(log.contains("preci: killed after the 1s timeout"), "{log}");
}

/// A push waits only so long. What is done by then counts, and the rest has no result.
#[tokio::test]
async fn at_the_deadline_finished_checks_keep_their_result_and_the_others_are_named() {
    let dir = tempfile::tempdir().unwrap();
    let mut after = check(&[]);
    after.depends_on = vec!["slow".into()];
    let p = plan(
        dir.path(),
        vec![
            ("good", check(&[])),
            ("bad", check(&["--exit", "1"])),
            ("slow", check(&["--sleep-ms", "60000"])),
            ("after", after),
        ],
    );
    let limit = Duration::from_secs(8);
    let options = RunOptions {
        deadline: Some(Deadline::after(limit)),
        ..opts(4)
    };
    let started = Instant::now();
    let results = execute(&p, &options, |_| {}).await;
    assert!(started.elapsed() < Duration::from_secs(40));
    assert_eq!(find(&results, "good").status, CheckStatus::Passed);
    assert_eq!(find(&results, "bad").status, CheckStatus::Failed);
    assert!(!find(&results, "bad").unfinished());
    for name in ["slow", "after"] {
        let cut = find(&results, name);
        // Never a pass, and never taken for one.
        assert_eq!(cut.status, CheckStatus::Failed, "{name}");
        assert!(cut.unfinished(), "{name}");
        let short = cut.resources.as_ref().unwrap().shortage.as_ref().unwrap();
        assert_eq!(short.why, "over 8 seconds");
    }
}

#[tokio::test]
async fn nothing_starts_after_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let mark = dir.path().join("ran");
    let p = plan(
        dir.path(),
        vec![("a", check(&["--touch-file", mark.to_str().unwrap()]))],
    );
    let options = RunOptions {
        deadline: Some(Deadline::after(Duration::ZERO)),
        ..opts(1)
    };
    let results = execute(&p, &options, |_| {}).await;
    assert!(find(&results, "a").unfinished());
    assert!(!mark.exists());
}

/// The log is what the digest reads, so one check must never write that of another.
#[tokio::test]
async fn checks_with_similar_names_have_logs_of_their_own() {
    let dir = tempfile::tempdir().unwrap();
    let names = ["test:unit", "test/unit", "Test_unit"];
    let checks = names.map(|name| (name, check(&["--say", name])));
    let results = execute(&plan(dir.path(), checks.into()), &opts(3), |_| {}).await;
    for name in names {
        let log = std::fs::read_to_string(&find(&results, name).log_path).unwrap();
        assert_eq!(log.trim(), name);
    }
    // The usual name stays as it was.
    assert!(find(&results, names[0]).log_path.ends_with("test_unit.log"));
}
