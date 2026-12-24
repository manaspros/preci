//! A check beside programs that keep the processors busy. Windows gives a low priority nothing at
//! all then. All of it happens on one processor, so the computer stays usable.
#![cfg(all(windows, debug_assertions))]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use indexmap::IndexMap;
use preci_core::config::{CheckDef, CheckKind, Where};
use preci_core::report::CheckStatus;
use preci_runner::{ExecPlan, Governed, Governor, RunOptions, execute};
use preci_testkit::fake_tool_path;

/// One or two seconds of a processor, in a debug build.
const WORK: &str = "70";

fn processors() -> usize {
    std::thread::available_parallelism().unwrap().get()
}

/// What to run in a PowerShell that stays on processor `cpu`, as does all that it starts. A small
/// computer that doesn't have this one takes the first.
fn on_one(cpu: usize, script: &str) -> Vec<String> {
    let mask = 1u64 << if cpu < processors() { cpu } else { 0 };
    let script = format!(
        "$ErrorActionPreference = 'Stop'; (Get-Process -Id $PID).ProcessorAffinity = {mask}; {script}"
    );
    ["powershell", "-NoProfile", "-Command", &script]
        .map(String::from)
        .to_vec()
}

fn tool(args: &str) -> String {
    format!("& '{}' {args}", fake_tool_path().display())
}

/// Works until preci lifts the check. A fixed amount of work is over too soon on a fast computer.
/// If preci never does it, the check meets its time limit, and the log has a line for each round.
fn until_lifted(work: &str) -> String {
    format!(
        "while (($now = (Get-Process -Id $PID).PriorityClass) -eq 'BelowNormal') {{ \"$(Get-Date -Format T) $now\"; {} }}",
        tool(work)
    )
}

fn check(run: Vec<String>) -> CheckDef {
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

/// A program with normal priority that never lets go of processor `cpu`. It ends with this, and by
/// itself after a minute.
struct Busy {
    dir: tempfile::TempDir,
    child: Child,
}

impl Busy {
    fn on(cpu: usize) -> Busy {
        let dir = tempfile::tempdir().unwrap();
        let (ready, end) = (dir.path().join("ready"), dir.path().join("end"));
        let spin = format!(
            "--touch-file '{}' --wait-for-file '{}' --spin --wait-cap-ms 60000",
            ready.display(),
            end.display()
        );
        // It would inherit a low priority from the program that runs the tests.
        let normal = "(Get-Process -Id $PID).PriorityClass = 'Normal'";
        let run = on_one(cpu, &format!("{normal}; {}", tool(&spin)));
        let child = Command::new(&run[0])
            .args(&run[1..])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let busy = Busy { dir, child };
        while !ready.exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        busy
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let _ = std::fs::write(self.dir.path().join("end"), "");
        let _ = self.child.wait();
    }
}

/// The status and the output of a check that may take `limit`.
async fn run(dir: &Path, def: CheckDef, limit: Duration) -> (CheckStatus, String) {
    let plan = ExecPlan {
        checks: IndexMap::from([("t".to_string(), def)]),
        repo_root: dir.to_path_buf(),
        run_dir: dir.join("run"),
        skip: HashMap::new(),
    };
    let options = RunOptions {
        default_timeout: limit,
        governed: Some(Governed {
            governor: Governor::new(Some(dir.join("budget"))),
            run: "r_1".into(),
            place: "here".into(),
            scope: "repo".into(),
        }),
        ..RunOptions::default()
    };
    let mut done = execute(&plan, &options, |_| {}).await;
    let log = std::fs::read_to_string(dir.join("run/t.log")).unwrap_or_default();
    (done.remove(0).status, log)
}

const LIMIT: Duration = Duration::from_secs(50);

#[tokio::test]
async fn a_check_beside_a_busy_program_gets_its_turn() {
    let dir = tempfile::tempdir().unwrap();
    let _busy = Busy::on(1);
    // What it starts later has the priority, too.
    let script = format!(
        "{}; $c = Start-Process '{}' '--sleep-ms 1500' -PassThru -NoNewWindow; \"later: $($c.PriorityClass)\"",
        until_lifted(&format!("--work {WORK}")),
        fake_tool_path().display()
    );
    let (status, log) = run(dir.path(), check(on_one(1, &script)), LIMIT).await;
    assert_eq!(status, CheckStatus::Passed, "{log}");
    assert!(log.contains("later: Normal"), "{log}");
}

/// Together they get a whole processor, and each of them next to nothing.
#[tokio::test]
async fn a_check_with_many_slow_processes_gets_its_turn() {
    let dir = tempfile::tempdir().unwrap();
    // No more processes count than there are processors. With four of them a whole one is just
    // enough, so there they get a part of it.
    let _busy = (processors() <= 4).then(|| Busy::on(3));
    let script = format!(
        "{}; \"now: $((Get-Process -Id $PID).PriorityClass)\"",
        until_lifted(&format!("--work {WORK} --workers 16"))
    );
    let (status, log) = run(dir.path(), check(on_one(3, &script)), LIMIT).await;
    assert_eq!(status, CheckStatus::Passed, "{log}");
    assert!(log.contains("now: Normal"), "{log}");
}

/// Such as a hook that runs the checks from within another check.
#[tokio::test]
async fn the_checks_of_a_preci_inside_a_check_get_their_turn() {
    let dir = tempfile::tempdir().unwrap();
    let _busy = Busy::on(5);
    let me = std::env::current_exe().unwrap();
    let script = format!(
        "& '{}' --exact inner --ignored --nocapture; exit $LASTEXITCODE",
        me.display()
    );
    let (status, log) = run(dir.path(), check(on_one(5, &script)), LIMIT).await;
    assert_eq!(status, CheckStatus::Passed, "{log}");
}

#[tokio::test]
#[ignore = "the test above runs it inside a check"]
async fn inner() {
    let dir = tempfile::tempdir().unwrap();
    let tool = fake_tool_path().to_string_lossy().into_owned();
    let def = check(vec![tool, "--work".into(), WORK.into()]);
    let (status, log) = run(dir.path(), def, LIMIT).await;
    assert_eq!(status, CheckStatus::Passed, "{log}");
}
