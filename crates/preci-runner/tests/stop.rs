//! A stop ends all that a check started, also what has left its process group, and nothing else.

#![cfg(debug_assertions)]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use preci_core::config::{CheckDef, CheckKind, Where};
use preci_core::report::CheckStatus;
use preci_runner::{CheckExecution, ExecPlan, Governed, Governor, RunOptions, execute};
use preci_testkit::fake_tool_path;

/// How the process that the check starts leaves the group: see the fake tool.
const AWAY: [&str; 3] = ["group", "session", "orphan"];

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

/// A check that starts a sleeper which leaves as `away` says, and then waits.
fn leaving(away: &str, pids: &Path, more: &[&str]) -> CheckDef {
    let pids = pids.to_string_lossy();
    let mut args = vec!["--spawn-child-sleep-ms", "120000", "--child-away", away];
    args.extend(["--pid-file", &pids]);
    args.extend(more);
    check(&args)
}

async fn run(dir: &Path, def: CheckDef) -> CheckExecution {
    let plan = ExecPlan {
        checks: IndexMap::from([("away".to_string(), def)]),
        repo_root: dir.to_path_buf(),
        run_dir: dir.join("run"),
        skip: HashMap::new(),
    };
    let governor: Arc<Governor> = Governor::new(Some(dir.join("budget")));
    let opts = RunOptions {
        default_timeout: Duration::from_secs(300),
        governed: Some(Governed {
            governor,
            run: "r_1".into(),
            place: "here".into(),
            scope: "repo".into(),
        }),
        ..RunOptions::default()
    };
    execute(&plan, &opts, |_| {}).await.remove(0)
}

fn pids(file: &Path) -> Vec<u32> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    // Only whole lines: one may be under way.
    let whole = text.rsplit_once('\n').map_or("", |(whole, _)| whole);
    whole.lines().map(|line| line.parse().unwrap()).collect()
}

fn alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let filter = format!("PID eq {pid}");
        let out = Command::new("tasklist")
            .args(["/FI", &filter, "/NH", "/FO", "CSV"])
            .output()
            .expect("run tasklist");
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
    #[cfg(not(windows))]
    {
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("run ps");
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    }
}

fn none_live_on(file: &Path, away: &str) {
    let all = pids(file);
    assert!(!all.is_empty(), "{away}: the check started nothing");
    let deadline = Instant::now() + Duration::from_secs(20);
    for pid in all {
        while alive(pid) {
            assert!(Instant::now() < deadline, "{away}: {pid} lives on");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// What was there before the check, such as the daemon of a build tool that a check only talks to.
struct Bystander(Child);

impl Bystander {
    fn start() -> Bystander {
        let child = Command::new(fake_tool_path())
            .args(["--sleep-ms", "120000"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        Bystander(child)
    }

    fn lives(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Bystander {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn a_timeout_ends_what_left_the_group() {
    let mut bystander = Bystander::start();
    for away in AWAY {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pids");
        let mut def = leaving(away, &file, &["--sleep-ms", "120000"]);
        def.timeout = Some(Duration::from_secs(10));
        let done = run(dir.path(), def).await;
        assert_eq!(done.status, CheckStatus::TimedOut, "{away}: {done:?}");
        none_live_on(&file, away);
    }
    assert!(bystander.lives());
}

#[tokio::test]
async fn a_memory_stop_ends_what_left_the_group() {
    let mut bystander = Bystander::start();
    for away in AWAY {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pids");
        let more = ["--allocate-mb", "300", "--sleep-ms", "120000"];
        let mut def = leaving(away, &file, &more);
        def.memory = Some(100 << 20);
        let done = run(dir.path(), def).await;
        assert_eq!(done.status, CheckStatus::Failed, "{away}: {done:?}");
        none_live_on(&file, away);
    }
    assert!(bystander.lives());
}

/// A newer push, or a job that was cancelled: the run is dropped.
#[tokio::test]
async fn a_dropped_run_ends_what_left_the_group() {
    let mut bystander = Bystander::start();
    for away in AWAY {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pids");
        let def = leaving(away, &file, &["--sleep-ms", "120000"]);
        let root = dir.path().to_path_buf();
        let handle = tokio::spawn(async move { run(&root, def).await });
        let deadline = Instant::now() + Duration::from_secs(60);
        while pids(&file).is_empty() {
            assert!(Instant::now() < deadline, "{away}: the check never started");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
        none_live_on(&file, away);
    }
    assert!(bystander.lives());
}
