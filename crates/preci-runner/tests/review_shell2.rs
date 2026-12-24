//! Second look at the shell of a check: one line, odd characters, and the way to `bash`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Duration;

use indexmap::IndexMap;
use preci_core::config::{CheckDef, CheckKind, Where};
use preci_core::report::CheckStatus::{self, Failed, Passed};
use preci_runner::{CheckExecution, ExecPlan, RunOptions, execute};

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

/// One line, and characters that a shell or `cmd` reads in its own way.
#[tokio::test]
async fn one_line_that_fails_is_never_green() {
    let long = format!("echo {} && exit 3", "x".repeat(9000));
    let longer = format!("true\necho {}\nexit 3", "\u{fc} ".repeat(20000));
    let cases: &[(&str, CheckStatus, &str)] = &[
        ("exit 3", Failed, ""),
        ("exit 3\r\n", Failed, ""),
        ("\u{feff}exit 3", Failed, ""),
        ("echo 100% && exit 3", Failed, "100%"),
        ("echo 100% 50% && exit 3", Failed, ""),
        ("echo a^b && exit 3", Failed, ""),
        ("echo hi! && exit 3", Failed, "hi!"),
        ("printf '%s\\n' a && exit 3", Failed, "a"),
        ("echo \"a & b\" && exit 3", Failed, ""),
        ("echo a && no-such-program", Failed, "a"),
        ("no-such-program-\u{fc}", Failed, ""),
        ("[ 1 = 2 ]", Failed, ""),
        ("! true", Failed, ""),
        ("false", Failed, ""),
        ("true && false", Failed, ""),
        ("(exit 4)", Failed, ""),
        ("set -e; false; echo no", Failed, ""),
        ("set -eo pipefail\nfalse | cat", Failed, ""),
        ("true\nfalse | cat | cat", Failed, ""),
        ("true\nset +e\nfalse\nfalse", Failed, ""),
        ("echo a\r\nexit 7\r\necho no\r\n", Failed, "a"),
        ("echo a\rexit 7\recho no\nfalse", Failed, ""),
        ("true\n\"unclosed", Failed, ""),
        ("true\n/no/such/program", Failed, ""),
        ("true\nreturn 3", Failed, ""),
        ("true\nkill -9 $$", Failed, ""),
        ("true\nset -o nosuch\necho no", Failed, ""),
        ("true\n[[ a == b ]]\necho no", Failed, ""),
        ("true\n(( 0 ))\necho no", Failed, ""),
        ("true\necho \"${NOPE:?gone}\"\necho no", Failed, ""),
        ("exit 256\ntrue", Passed, ""),
        (&long, Failed, ""),
    ];
    let dir = tempfile::tempdir().unwrap();
    let wrong = wrong(dir.path(), cases).await;
    let got = run_all(dir.path(), vec![check(&[&longer])]).await;
    assert_ne!(got[0].0.status, Passed);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Not failures of the runner by its ruling: the shell itself says that all is well.
#[tokio::test]
async fn what_a_line_hides_as_on_github() {
    let dir = tempfile::tempdir().unwrap();
    let texts = [
        "false | cat",
        "true\nfalse && echo x\ntrue",
        "true\nlocal_x=1; f() { local a=$(false); }\nf",
    ];
    let got = run_all(dir.path(), texts.iter().map(|t| check(&[t])).collect()).await;
    let said: Vec<_> = texts
        .iter()
        .zip(&got)
        .map(|(t, (r, _))| (t, &r.status))
        .collect();
    println!("{said:#?}");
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
    let texts = [
        "bash.exe t.sh",
        "\"bash\" t.sh",
        "BASH t.sh",
        "env bash t.sh",
        "timeout 60 bash t.sh",
        "time bash t.sh",
        "call bash t.sh",
        "bash t.sh %OS%",
        "npm --version && bash t.sh",
        "npm --version | bash t.sh",
        "(bash t.sh)",
        "@bash t.sh",
    ];
    let lists: [&[&str]; 4] = [
        &["env", "bash", "t.sh"],
        &["cmd", "/c", "bash t.sh"],
        &["cmd", "/c", "call", "BASH.exe", "t.sh"],
        &["Bash", "t.sh"],
    ];
    let list = |run: &&[&str]| CheckDef {
        shell: false,
        ..check(run)
    };
    let checks = texts
        .iter()
        .map(|text| check(&[text]))
        .chain(lists.iter().map(list))
        .map(|mut c| {
            c.env.insert("PATH".into(), path.clone());
            c
        })
        .collect();
    let got = run_all(dir.path(), checks).await;
    let names = texts
        .iter()
        .map(|t| vec![*t])
        .chain(lists.map(<[_]>::to_vec));
    let mut wrong = vec![];
    for (name, (result, log)) in names.zip(&got) {
        // Git's bash ran it, or nothing did and the reason is there.
        let good = match name[0].contains('%') {
            true => result.not_started.is_some() && log.contains("%NAME%"),
            false => result.exit_code == Some(3),
        };
        if result.status != Failed || !good {
            wrong.push((name, result, log));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
