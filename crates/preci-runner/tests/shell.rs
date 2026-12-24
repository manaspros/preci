//! The text of a check with `shell: true`: every line of it counts, on every system.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use preci_core::config::{CheckDef, CheckKind, Where};
use preci_core::report::CheckStatus::{self, Failed, Passed, TimedOut};
use preci_runner::{CheckExecution, ExecPlan, RunOptions, execute};
use preci_testkit::fake_tool_path;

fn check(text: &str) -> CheckDef {
    CheckDef {
        run: vec![text.to_string()],
        shell: true,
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
        memory: None,
        fix: None,
    }
}

async fn run_all(dir: &Path, checks: Vec<CheckDef>) -> Vec<(CheckExecution, String)> {
    let count = checks.len();
    let plan = ExecPlan {
        checks: checks
            .into_iter()
            .enumerate()
            .map(|(i, c)| (format!("c{i}"), c))
            .collect::<IndexMap<_, _>>(),
        repo_root: dir.to_path_buf(),
        run_dir: dir.join("runs").join("r1"),
        skip: HashMap::new(),
    };
    let options = RunOptions {
        jobs: 4,
        default_timeout: Duration::from_secs(60),
        ..RunOptions::default()
    };
    let mut results = execute(&plan, &options, |_| {}).await;
    results.sort_by_key(|r| r.name[1..].parse::<usize>().unwrap());
    assert_eq!(results.len(), count);
    results
        .into_iter()
        .map(|r| {
            let log = std::fs::read_to_string(&r.log_path).unwrap_or_default();
            (r, log.replace("\r\n", "\n"))
        })
        .collect()
}

/// The fake tool as a word of bash, also on Windows.
fn tool() -> String {
    format!(
        "'{}'",
        fake_tool_path().to_string_lossy().replace('\\', "/")
    )
}

#[tokio::test]
async fn every_line_counts() {
    let cases: &[(&str, CheckStatus, &str)] = &[
        ("echo one\necho two\n", Passed, "one\ntwo\n"),
        ("exit 7\necho no", Failed, ""),
        ("false\necho no", Failed, ""),
        ("echo one\nfalse\necho no", Failed, "one\n"),
        ("echo one\nfalse", Failed, "one\n"),
        ("false | cat\necho no", Failed, ""),
        ("echo one\r\nfalse\r\necho no\r\n", Failed, "one\n"),
        ("echo one\r\necho two\r\n", Passed, "one\ntwo\n"),
        ("echo one \\\n  two\necho three", Passed, "one two\nthree\n"),
        ("echo one \\\r\n  two\r\nfalse", Failed, "one two\n"),
        // There is nothing to read, and `cat` must not swallow the lines after it.
        ("cat\necho after\nread x\necho no", Failed, "after\n"),
        ("if true; then\n  echo yes\nfi", Passed, "yes\n"),
        ("false || true\necho two", Passed, "two\n"),
        // A blank line or a comment first is no command.
        ("\n\necho one\n", Passed, "one\n"),
        ("# note\necho one", Passed, "one\n"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let checks = cases.iter().map(|(text, ..)| check(text)).collect();
    let mut wrong = vec![];
    for ((text, status, log), (got, said)) in cases.iter().zip(run_all(dir.path(), checks).await) {
        if got.status != *status || said != *log {
            wrong.push(format!("{text:?}: {:?} {said:?}", got.status));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn the_text_reaches_the_shell_unchanged() {
    let args = r#"'C:\a\\b "q" *' "it's \"x\"  y" 'a & b | c > d' '%PATH%' '^x$' 'ü' "$((1+1))""#;
    let want = [
        r#"arg: C:\a\\b "q" *"#,
        r#"arg: it's "x"  y"#,
        "arg: a & b | c > d",
        "arg: %PATH%",
        "arg: ^x$",
        "arg: ü",
        "arg: 2",
    ];
    let line = format!("printf 'arg: %s\\n' {args}");
    let dir = tempfile::tempdir().unwrap();
    // `env` must not show how the text got here.
    let checks = vec![
        check(&format!("true\n{line}")),
        check(&line),
        check("true\nenv | grep -c PRECI_SHELL_TEXT"),
    ];
    let got = run_all(dir.path(), checks).await;
    for (_, log) in &got[..2] {
        assert_eq!(log.lines().collect::<Vec<_>>(), want, "{log}");
    }
    assert_eq!(got[2].1.trim(), "0");
}

/// Texts that `cmd` can't read, on one line.
#[tokio::test]
async fn one_line_in_the_language_of_a_shell_runs_in_one() {
    let cases = [
        ("test -n \"$HOME\" && echo yes", "yes"),
        ("[ 1 = 1 ] && echo yes", "yes"),
        ("echo 'a & b'", "a & b"),
        ("X=1 && echo $X", "1"),
        ("export X=2; echo ${X}", "2"),
        ("false; echo yes", "yes"),
        ("./say.sh", "said"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("say.sh");
    std::fs::write(&script, "#!/bin/sh\necho said\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let checks = cases.iter().map(|(text, _)| check(text)).collect();
    for ((text, want), (got, log)) in cases.iter().zip(run_all(dir.path(), checks).await) {
        assert_eq!((got.status, log.trim()), (Passed, *want), "{text}");
    }
}

#[cfg(windows)]
#[tokio::test]
async fn one_line_for_cmd_still_runs_in_cmd() {
    let dir = tempfile::tempdir().unwrap();
    let mut var = check("echo %GREETING%");
    var.env.insert("GREETING".into(), "hi".into());
    let checks = vec![
        var,
        check("if exist nothing (echo no) else (echo yes)"),
        check("ver"),
        check("echo a^&b"),
    ];
    let got = run_all(dir.path(), checks).await;
    for ((r, log), want) in got.iter().zip(["hi", "yes", "Windows", "a&b"]) {
        assert!(r.status == Passed && log.contains(want), "{log}");
    }
}

#[tokio::test]
async fn a_timeout_ends_everything_below_the_shell() {
    let dir = tempfile::tempdir().unwrap();
    let mut slow = check(&format!(
        "true\n{} --spawn-child-sleep-ms 60000 --sleep-ms 60000 --pid-file child.pid\necho no",
        tool()
    ));
    slow.timeout = Some(Duration::from_secs(5));
    let started = Instant::now();
    let got = run_all(dir.path(), vec![slow]).await;
    assert_eq!(got[0].0.status, TimedOut, "{}", got[0].1);
    assert!(started.elapsed() < Duration::from_secs(40));
    let pid = std::fs::read_to_string(dir.path().join("child.pid")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while alive(pid.trim()) {
        assert!(Instant::now() < deadline, "{pid} survived");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn alive(pid: &str) -> bool {
    let (program, args) = match cfg!(windows) {
        true => (
            "tasklist",
            vec!["/FI".into(), format!("PID eq {pid}"), "/NH".into()],
        ),
        false => ("kill", vec!["-0".into(), pid.to_string()]),
    };
    let out = std::process::Command::new(program).args(args).output();
    out.is_ok_and(|o| {
        o.status.success() && (cfg!(unix) || String::from_utf8_lossy(&o.stdout).contains(pid))
    })
}
