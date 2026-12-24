//! Review of texts with several lines: none may pass when a line of it failed or didn't run, and a
//! good one may not fail.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use preci_core::config::{CheckDef, CheckKind, Where};
use preci_core::report::CheckStatus::{self, Failed, Passed};
use preci_runner::{CheckExecution, ExecPlan, RunOptions, execute};
use preci_testkit::fake_tool_path;

fn check(run: &[&str]) -> CheckDef {
    CheckDef {
        run: run.iter().map(|r| (*r).to_string()).collect(),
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
    results
        .into_iter()
        .map(|r| {
            let log = std::fs::read_to_string(&r.log_path).unwrap_or_default();
            (r, log.replace("\r\n", "\n"))
        })
        .collect()
}

async fn wrong(dir: &Path, cases: &[(&str, CheckStatus, &str)]) -> Vec<String> {
    let checks = cases.iter().map(|(text, ..)| check(&[text])).collect();
    cases
        .iter()
        .zip(run_all(dir, checks).await)
        .filter(|((_, status, log), (got, said))| got.status != *status || !said.contains(log))
        .map(|((text, ..), (got, said))| format!("{text:?}: {:?} {said:?}", got.status))
        .collect()
}

#[tokio::test]
async fn a_line_that_fails_is_never_green() {
    let cases: &[(&str, CheckStatus, &str)] = &[
        // Line ends and backslashes.
        ("echo a \\\r\n b\r\nfalse\r\necho no\r\n", Failed, "a b"),
        ("echo one\nfalse \\\n", Failed, "one"),
        ("false\n\\\necho no", Failed, ""),
        ("\u{feff}false\necho no", Failed, ""),
        // Here documents.
        ("cat <<EOF\nx\nEOF\nfalse\necho no", Failed, "x"),
        ("cat <<EOF\r\nx\r\nEOF\r\nfalse\r\necho no\r\n", Failed, "x"),
        ("cat <<'EOF' | grep y\nx\nEOF\necho no", Failed, ""),
        ("bash -e <<EOF\nfalse\necho no\nEOF\necho no", Failed, ""),
        // Lists and conditions.
        ("true && false\necho no", Failed, ""),
        ("false || false\necho no", Failed, ""),
        ("if true; then\n  false\n  echo no\nfi", Failed, ""),
        (
            "for x in 1 2; do\n  echo $x\n  false\ndone\necho no",
            Failed,
            "1",
        ),
        ("while true; do\n  false\ndone\necho no", Failed, ""),
        // Subshells and functions.
        ("(false; echo no)\necho no", Failed, ""),
        ("(cd /nowhere)\necho no", Failed, ""),
        ("t() {\n  false\n  echo no\n}\nt\necho no", Failed, ""),
        ("x=$(false)\necho no", Failed, ""),
        // Input, exit and options.
        ("read x\necho no", Failed, ""),
        ("echo one\nexit 3\necho no", Failed, "one"),
        ("set +e\nfalse\nexit $?", Failed, ""),
        ("set +e\ntrue\nfalse", Failed, ""),
        // Pipes and jobs.
        ("echo x | grep y | cat\necho no", Failed, ""),
        ("false &\nwait $!\necho no", Failed, ""),
        // Programs and texts that aren't there.
        ("no-such-program\necho no", Failed, ""),
        ("'./my dir/no.sh'\necho no", Failed, ""),
        ("echo 'open\necho no", Failed, ""),
        ("echo one\nif true; then", Failed, ""),
        ("echo one\n)", Failed, ""),
        ("trap 'echo end' EXIT\nfalse\necho no", Failed, "end"),
        ("exec false\necho no", Failed, ""),
        ("rem a line for cmd\necho no", Failed, ""),
        ("if exist x (\n  del x\n)", Failed, ""),
    ];
    let dir = tempfile::tempdir().unwrap();
    let wrong = wrong(dir.path(), cases).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_good_text_is_not_red() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("my dür");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("a b.sh"), "echo ran \"$1\"\n").unwrap();
    let cases: &[(&str, CheckStatus, &str)] = &[
        (
            "echo one\ncat <<EOF\n  two \\$x\nEOF",
            Passed,
            "one\n  two $x",
        ),
        (
            "cd 'my dür'\nbash './a b.sh' 'c  \"d\" ü'",
            Passed,
            "ran c  \"d\" ü",
        ),
        ("cd \"my dür\" && pwd\nls 'a b.sh'", Passed, "a b.sh"),
        ("if false; then\n  echo no\nfi\necho yes", Passed, "yes"),
        ("! false\necho yes", Passed, "yes"),
        ("set +e\nfalse\necho yes", Passed, "yes"),
        ("case a in\n  a) echo yes ;;\nesac", Passed, "yes"),
        ("t() { echo yes; }\nt", Passed, "yes"),
        ("echo yes\nexit 0\nfalse", Passed, "yes"),
        ("x=1\nexport y=2\nbash -c 'echo $y'", Passed, "2"),
        ("a=(1 2)\necho ${#a[@]}", Passed, "2"),
        ("echo yes\n# the end", Passed, "yes"),
        (
            "printf '%s\\n' 'C:\\new\\table'\ntrue",
            Passed,
            "C:\\new\\table",
        ),
        ("/usr/bin/env true\necho /c/x", Passed, "/c/x"),
        ("grep -c . <<<yes\ntrue", Passed, "1"),
    ];
    let wrong = wrong(dir.path(), cases).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A long text still arrives whole, or doesn't pass.
#[tokio::test]
async fn a_very_long_text_is_not_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    let text = |lines: usize| format!("{}false", "true some words\n".repeat(lines));
    let (short, long) = (text(1000), text(6000));
    let got = run_all(dir.path(), vec![check(&[&short]), check(&[&long])]).await;
    assert_eq!(got[0].0.status, Failed);
    assert_ne!(got[1].0.status, Passed);
}

/// The text ends, but a program that it left in the background doesn't.
#[tokio::test]
async fn a_job_that_stays_behind_is_ended() {
    let dir = tempfile::tempdir().unwrap();
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    let text = format!(
        "'{tool}' --spawn-child-sleep-ms 50000 --sleep-ms 50000 --pid-file child.pid &\nsleep 3\necho yes"
    );
    let started = Instant::now();
    let got = run_all(dir.path(), vec![check(&[&text])]).await;
    assert_eq!(got[0].0.status, Passed, "{}", got[0].1);
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    let pid = std::fs::read_to_string(dir.path().join("child.pid")).unwrap();
    let alive = std::process::Command::new(if cfg!(windows) { "tasklist" } else { "true" })
        .args(if cfg!(windows) {
            vec!["/FI".into(), format!("PID eq {}", pid.trim()), "/NH".into()]
        } else {
            vec![]
        })
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&alive.stdout).contains(pid.trim()));
}

/// An eval gets the place for its results as further parts of `run`, as `tools/mod.rs` and
/// `quote_added` in `evals/mod.rs` write them: with `/`, and in quotes when there is a space.
#[tokio::test]
async fn the_path_that_an_eval_adds_arrives_whole() {
    let dir = tempfile::tempdir().unwrap();
    for path in ["C:/Users/new/out.json", "\"C:/Users/n e w/out.json\""] {
        let checks = vec![
            check(&["echo", "--output", path]),
            check(&["X=1 echo", "--output", path]),
            check(&["true\necho", "--output", path]),
        ];
        for (_, log) in run_all(dir.path(), checks).await {
            assert!(log.contains(path.trim_matches('"')), "{log}");
        }
    }
}

/// Another `bash` stands first in the PATH, as WSL's does on many computers. It says that all is
/// well, so a text that it gets would pass.
#[cfg(windows)]
#[tokio::test]
async fn a_script_runs_in_the_bash_of_git_whatever_the_path_says() {
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let source = other.join("bash.rs");
    std::fs::write(&source, "fn main() { println!(\"other bash\") }").unwrap();
    let built = std::process::Command::new("rustc")
        .arg(&source)
        .arg("-o")
        .arg(other.join("bash.exe"))
        .status()
        .unwrap();
    assert!(built.success());
    std::fs::write(dir.path().join("t.sh"), "exit 3\n").unwrap();
    let path = format!("{};{}", other.display(), std::env::var("PATH").unwrap());
    let texts = ["true\nbash t.sh", "X=1 && bash t.sh", "bash t.sh"];
    let checks = texts
        .iter()
        .map(|text| {
            let mut c = check(&[text]);
            c.env.insert("PATH".into(), path.clone());
            c
        })
        .collect();
    let got = run_all(dir.path(), checks).await;
    let passed: Vec<_> = texts
        .iter()
        .zip(&got)
        .filter(|(_, (r, _))| r.status != Failed)
        .collect();
    assert!(passed.is_empty(), "{passed:#?}");
}
