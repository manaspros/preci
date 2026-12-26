//! Review G of the planning, the line and the shortage decision. A test that is ignored shows an
//! open finding of the review: it fails until that is fixed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use preci_core::config::{CheckDef, parse_config};
use preci_core::report::CheckStatus;
use preci_runner::budget::{Answer, Claim, Need, decide};
use preci_runner::machine::Machine;
use preci_runner::tame::limits;
use preci_runner::trouble::{Evidence, Heard, Said, judge};
use preci_runner::{
    CheckExecution, ExecPlan, Governed, Governor, RunEvent, RunOptions, execute, history,
};
use preci_testkit::fake_tool_path;

const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;

fn def(run: &[&str]) -> CheckDef {
    let run = serde_json::to_string(run).unwrap();
    let text = format!("version: 1\nchecks:\n  x:\n    run: {run}\n");
    parse_config(&text).unwrap().checks["x"].clone()
}

fn tool(args: &[&str]) -> CheckDef {
    let path = fake_tool_path();
    let mut all = vec![path.to_str().unwrap()];
    all.extend(args);
    def(&all)
}

/// In the shell of this system, which is there also when no Rust is.
fn shell(line: &str) -> CheckDef {
    let mut def = def(&[line]);
    def.shell = true;
    def
}

fn machine(available: u64) -> Machine {
    Machine {
        total: 16 * GB,
        available,
        room: available,
        cores: 8,
        own_limit: false,
    }
}

struct Room {
    dir: tempfile::TempDir,
    governor: Arc<Governor>,
}

impl Room {
    fn new(machine: Option<Machine>) -> Room {
        let dir = tempfile::tempdir().unwrap();
        let governor = Governor::on(machine, Some(dir.path().join("budget")));
        Room { dir, governor }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn text(&self, name: &str) -> String {
        std::fs::read_to_string(self.file(name)).unwrap_or_default()
    }

    async fn run(&self, checks: Vec<(&str, CheckDef)>) -> (Vec<CheckExecution>, Vec<RunEvent>) {
        self.run_with(checks, |_| ()).await
    }

    async fn run_with(
        &self,
        checks: Vec<(&str, CheckDef)>,
        set: impl FnOnce(&mut RunOptions),
    ) -> (Vec<CheckExecution>, Vec<RunEvent>) {
        let plan = ExecPlan {
            checks: checks.into_iter().map(|(n, c)| (n.into(), c)).collect(),
            repo_root: self.dir.path().to_path_buf(),
            run_dir: self.file("run"),
            skip: HashMap::new(),
        };
        let mut options = RunOptions {
            default_timeout: Duration::from_secs(300),
            governed: Some(Governed {
                governor: Arc::clone(&self.governor),
                run: "r_1".into(),
                place: "here".into(),
                scope: "repo".into(),
            }),
            ..RunOptions::default()
        };
        set(&mut options);
        let events = Mutex::new(Vec::new());
        let done = execute(&plan, &options, |e| events.lock().unwrap().push(e)).await;
        (done, events.into_inner().unwrap())
    }
}

fn starts(events: &[RunEvent], check: &str) -> usize {
    let started = |e: &&RunEvent| matches!(e, RunEvent::Started(n) if n == check);
    events.iter().filter(started).count()
}

// ---- open findings ----

/// `dash`, the `sh` of Debian and Ubuntu, reads `kill -9 -- -123` as a signal to the process `--`.
#[tokio::test]
async fn a_killed_preci_leaves_no_check_behind() {
    const DIR: &str = "REVIEW_G_DIR";
    let beat = |dir: &Path| dir.join("beat").to_string_lossy().into_owned();
    if let Some(dir) = std::env::var_os(DIR) {
        // The preci that gets killed.
        let def = match cfg!(windows) {
            true => tool(&["--beat", &beat(Path::new(&dir)), "--sleep-ms", "60000"]),
            false => shell(&format!(
                "for i in $(seq 300); do echo x >> '{}'; sleep 0.1; done",
                beat(Path::new(&dir))
            )),
        };
        Room::new(None).run(vec![("long", def)]).await;
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut preci = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_killed_preci_leaves_no_check_behind",
            "--include-ignored",
        ])
        .env(DIR, dir.path())
        .spawn()
        .unwrap();
    let beats = || std::fs::metadata(beat(dir.path())).map_or(0, |m| m.len());
    // At low priority on a busy machine the start can take minutes, so there is no time limit here.
    // A check that never starts ends by its own, and that preci with it.
    while beats() == 0 {
        assert!(
            preci.try_wait().unwrap().is_none(),
            "the check never started"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    preci.kill().unwrap();
    preci.wait().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let before = beats();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(before, beats(), "the check still runs");
}

/// The count of the kernel covers the whole system and every cgroup. `docker run -m 512m` around a
/// test is enough for a kill, and it ends with 137.
#[test]
fn a_kernel_kill_with_plenty_of_memory_left_is_no_shortage_of_the_computer() {
    let e = Evidence {
        exit_code: Some(137),
        kernel_killed: true,
        least: Some(machine(12 * GB)),
        ..Evidence::default()
    };
    assert!(!judge(&e, None).unwrap().computer);
}

/// One allocation of 500 MB on top of 600 MB fails at a limit of 1 GB, far below the limit.
#[test]
fn an_own_limit_is_the_reason_also_when_one_large_allocation_failed() {
    let e = Evidence {
        exit_code: Some(101),
        own_limit: Some(GB),
        peak: 600 * MB,
        least: Some(machine(300 * MB)),
        ..Evidence::default()
    };
    assert!(!judge(&e, Some(Said::Memory("Rust"))).unwrap().computer);
}

#[test]
fn only_jest_itself_gets_its_flag() {
    let dir = tempfile::tempdir().unwrap();
    for run in [
        &["eslint", "jest.config.js"][..],
        &["cargo", "test", "jest"],
        &["npm", "run", "jest"],
    ] {
        let got = limits(&def(run), dir.path(), 2, 8, None, |_| None);
        assert!(got.args.is_empty(), "{run:?} {:?}", got.args);
    }
}

#[test]
fn the_users_own_cargo_config_wins() {
    let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(home.path().join("config.toml"), "[build]\njobs = 1\n").unwrap();
    let get =
        |name: &str| (name == "CARGO_HOME").then(|| home.path().to_string_lossy().into_owned());
    let got = limits(&def(&["cargo", "test"]), root.path(), 4, 8, None, get);
    assert!(!got.env.contains_key("CARGO_BUILD_JOBS"), "{got:?}");
}

/// Git Bash sets `HOME` on Windows, too, and cargo doesn't look at it there.
#[test]
fn cargos_home_is_found_the_way_cargo_does_it() {
    let (root, homes) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let sets_jobs_with_config_in = |of: &str| {
        for name in ["HOME", "USERPROFILE"] {
            let cargo = homes.path().join(name).join(".cargo");
            std::fs::create_dir_all(&cargo).unwrap();
            let text = if name == of {
                "[build]\njobs = 1\n"
            } else {
                ""
            };
            std::fs::write(cargo.join("config.toml"), text).unwrap();
        }
        let get = |name: &str| {
            let known = ["HOME", "USERPROFILE"].contains(&name);
            known.then(|| homes.path().join(name).to_string_lossy().into_owned())
        };
        let got = limits(&def(&["cargo", "test"]), root.path(), 4, 8, None, get);
        got.env.contains_key("CARGO_BUILD_JOBS")
    };
    let (cargos, other) = if cfg!(windows) {
        ("USERPROFILE", "HOME")
    } else {
        ("HOME", "USERPROFILE")
    };
    assert!(!sets_jobs_with_config_in(cargos));
    assert!(sets_jobs_with_config_in(other));
}

/// cargo reads the config of every folder above the one it runs in.
#[test]
fn a_cargo_config_above_the_repo_wins_too() {
    let above = tempfile::tempdir().unwrap();
    let root = above.path().join("work/repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir(above.path().join(".cargo")).unwrap();
    let config = above.path().join(".cargo/config.toml");
    std::fs::write(config, "[build]\njobs = 2\n").unwrap();
    let got = limits(&def(&["cargo", "test"]), &root, 4, 8, None, |_| None);
    assert!(!got.env.contains_key("CARGO_BUILD_JOBS"), "{got:?}");
}

#[test]
fn a_number_of_jobs_in_the_command_wins() {
    let root = tempfile::tempdir().unwrap();
    let sets_jobs = |run: &[&str]| {
        let got = limits(&def(run), root.path(), 2, 8, None, |_| None);
        got.env.contains_key("CARGO_BUILD_JOBS")
    };
    for own in [
        &["cargo", "build", "-j", "6"][..],
        &["cargo", "build", "-j6"],
        &["cargo", "build", "--jobs", "6"],
        &["cargo", "build", "--jobs=6"],
        &["cargo", "nextest", "run", "--build-jobs", "6"],
        &["sh", "-c", "cd x && cargo build -j 6"],
    ] {
        assert!(!sets_jobs(own), "{own:?}");
    }
    for other in [
        &["cargo", "build"][..],
        // Of the tests, not of the build.
        &["cargo", "nextest", "run", "-j", "6"],
        &["cargo", "test", "--", "-j", "6"],
        &["npm", "test", "-j", "6"],
    ] {
        assert!(sets_jobs(other), "{other:?}");
    }
}

/// Fewer workers would not make them smaller, so they must not be planned as if they did.
#[tokio::test]
async fn heavy_checks_with_a_number_of_their_own_run_one_after_the_other() {
    let room = Room::new(Some(machine(14 * GB)));
    let count = room.file("count");
    std::fs::create_dir_all(&count).unwrap();
    let heavy = |name: &str| {
        let count = count.to_string_lossy();
        let args = [
            "--count-in",
            &count,
            "--sleep-ms",
            "1500",
            "--say",
            "cargo build -j 8",
        ];
        let check = tool(&args);
        let key = history::key("repo", name, &check);
        history::remember(&room.file("budget"), &key, |k| {
            k.peak = 8 * GB;
            k.workers = 8;
            k.measured_at = u64::MAX;
        });
        check
    };
    let (done, _) = room.run(vec![("a", heavy("a")), ("b", heavy("b"))]).await;
    assert!(done.iter().all(|d| d.status == CheckStatus::Passed));
    assert_eq!(room.text("count/most").trim(), "1");
}

/// Plenty of memory is free, so the words prove nothing and the pass excuses nothing.
#[tokio::test]
async fn without_a_measurement_the_first_failure_stands() {
    let room = Room::new(Some(machine(14 * GB)));
    let once = room.file("once").to_string_lossy().replace('\\', "/");
    let script = format!(
        "!if [ -f '{once}' ]; then echo second; exit 0; fi; touch '{once}'; echo first; echo MemoryError; exit 3"
    );
    let check = def(&["git", "-c", &format!("alias.p={script}"), "p"]);
    std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(room.dir.path())
        .status()
        .unwrap();
    let (done, _) = room.run(vec![("t", check)]).await;
    assert_eq!(done[0].status, CheckStatus::Failed, "{done:?}");
    assert_eq!(done[0].exit_code, Some(3));
    let used = done[0].resources.as_ref().unwrap();
    assert!(used.shortage.is_none(), "{used:?}");
    assert!(room.text("run/t.log").contains("first"));
}

// ---- what no test noticed ----

fn claim(n: u64, need: Need) -> Claim {
    Claim {
        n,
        owner: format!("p{n}"),
        run: "r".into(),
        what: format!("c{n}"),
        since: n,
        running: false,
        need,
        measured: false,
        most_workers: usize::MAX,
        alone: false,
        limited: false,
        workers: 0,
        planned: 0,
        used: 0,
        typed: None,
        passed: 0,
        asked: 0,
    }
}

fn small(n: u64) -> Claim {
    claim(
        n,
        Need {
            base: 100 * MB,
            per_worker: 0,
        },
    )
}

fn running(mut c: Claim) -> Claim {
    c.running = true;
    c.planned = c.need.with(1);
    c
}

#[test]
fn beside_others_a_check_gets_at_least_half_its_workers_or_waits() {
    let other = running(small(1));
    let need = Need {
        base: 0,
        per_worker: GB,
    };
    let me = claim(2, need);
    let all = [other, me.clone()];
    // Two share 8 cores. 1.6 GB stay free and 0.1 GB are promised.
    let with = |gb: u64| decide(&me, &all, &machine(gb * GB), 3);
    assert!(
        matches!(with(4), Answer::Start { workers: 2, .. }),
        "{:?}",
        with(4)
    );
    assert!(matches!(with(3), Answer::Wait(_)), "{:?}", with(3));
}

#[test]
fn a_check_marked_alone_runs_beside_nothing() {
    let mut alone = small(2);
    alone.alone = true;
    let other = running(small(1));
    let answer = decide(&alone, &[other, alone.clone()], &machine(14 * GB), 3);
    assert!(matches!(answer, Answer::Wait(_)), "{answer:?}");
    let next = small(3);
    let answer = decide(&next, &[running(alone), next.clone()], &machine(14 * GB), 3);
    assert!(matches!(answer, Answer::Wait(_)), "{answer:?}");
}

#[test]
fn a_kernel_kill_in_a_cgroup_of_the_user_is_not_the_computers() {
    let mut own = machine(100 * MB);
    own.own_limit = true;
    let e = Evidence {
        signal: Some(9),
        kernel_killed: true,
        least: Some(own),
        ..Evidence::default()
    };
    let found = judge(&e, None).unwrap();
    assert!(found.proven && !found.computer, "{found:?}");
}

#[test]
fn of_a_large_output_only_the_end_counts() {
    let said_in = |lines: &[&str]| {
        let mut heard = Heard::default();
        lines.iter().for_each(|line| heard.line(line));
        heard.at_the_end()
    };
    let noise = vec!["0123456789abcde"; 300_000];
    assert_eq!(said_in(&[&["MemoryError"], &noise[..]].concat()), None);
    let last = said_in(&[&noise[..], &["MemoryError"]].concat());
    assert_eq!(last, Some(Said::Memory("Python")));
}

#[test]
fn a_name_in_the_command_is_the_users_choice() {
    let mut own = def(&["GOMAXPROCS=3 go test ./..."]);
    own.shell = true;
    let got = limits(&own, Path::new("."), 2, 8, None, |_| None);
    assert!(!got.env.contains_key("GOMAXPROCS"), "{got:?}");
    assert!(got.env.contains_key("CARGO_BUILD_JOBS"), "{got:?}");
}

#[test]
fn what_the_check_sets_itself_stays() {
    let mut own = def(&["go", "test"]);
    own.env.insert("GOMAXPROCS".into(), "3".into());
    let got = limits(&own, Path::new("."), 2, 8, None, |_| None);
    assert!(!got.env.contains_key("GOMAXPROCS"), "{got:?}");
}

#[tokio::test]
async fn a_check_cannot_say_that_it_belongs_to_another_preci() {
    let room = Room::new(None);
    let mut check = tool(&["--print-env", "preci_inside"]);
    check.env.insert("PRECI_INSIDE".into(), "made-up".into());
    let (done, _) = room.run(vec![("t", check)]).await;
    assert_eq!(done[0].status, CheckStatus::Passed);
    let log = room.text("run/t.log");
    let id = log.trim().strip_prefix("PRECI_INSIDE=").unwrap();
    assert!(id.starts_with(&std::process::id().to_string()), "{log}");
}

/// The first try needs too much JavaScript heap, the second one gets more, and there is no third.
#[tokio::test]
async fn the_second_try_gets_more_heap_and_is_the_last() {
    if Machine::read().is_none() {
        return;
    }
    let room = Room::new(None);
    let check = tool(&[
        "--print-env",
        "node_options",
        "--say",
        "FATAL ERROR: JavaScript heap out of memory",
        "--exit",
        "134",
    ]);
    let (done, events) = room.run(vec![("t", check)]).await;
    assert_eq!(starts(&events, "t"), 2, "{events:?}");
    assert!(!room.text("run/t.first.log").contains("max-old-space"));
    assert!(room.text("run/t.log").contains("--max-old-space-size="));
    let used = done[0].resources.as_ref().unwrap();
    // Only words: they add a hint to the failure and don't replace it.
    assert!(used.retried && used.shortage.is_none(), "{used:?}");
    assert!(used.hint.is_some(), "{used:?}");
}

#[tokio::test]
async fn the_second_try_waits_until_it_is_alone() {
    let room = Room::new(Some(machine(14 * GB)));
    let short = tool(&["--say", "MemoryError", "--exit", "1"]);
    let other = tool(&["--sleep-ms", "3000"]);
    let (_, events) = room.run(vec![("other", other), ("short", short)]).await;
    let last_start = events
        .iter()
        .rposition(|e| matches!(e, RunEvent::Started(n) if n == "short"));
    let other_done = events
        .iter()
        .position(|e| matches!(e, RunEvent::Finished(d) if d.name == "other"));
    assert_eq!(starts(&events, "short"), 2, "{events:?}");
    assert!(last_start > other_done, "{events:?}");
}

#[tokio::test]
async fn a_full_disk_is_not_tried_again() {
    let room = Room::new(None);
    let check = tool(&["--say", "No space left on device", "--exit", "1"]);
    let (_, events) = room.run(vec![("t", check)]).await;
    assert_eq!(starts(&events, "t"), 1, "{events:?}");
}

#[tokio::test]
async fn an_early_failure_teaches_nothing_about_the_need() {
    let room = Room::new(None);
    let budget = room.file("budget");
    let check = tool(&["--exit", "1"]);
    let key = history::key("repo", "t", &check);
    // Measured so long ago that a new number would replace it.
    history::remember(&budget, &key, |k| {
        k.peak = 3 * GB;
        k.workers = 1;
        k.measured_at = 1;
    });
    room.run(vec![("t", check)]).await;
    assert_eq!(history::recall(&budget, &key).unwrap().peak, 3 * GB);
}

/// By what they used before, only one fits. By their own limit both do, and each waits for the
/// other.
#[tokio::test]
async fn an_own_limit_bounds_what_is_planned() {
    let room = Room::new(Some(machine(14 * GB)));
    let path = |name: &str| room.file(name).to_string_lossy().into_owned();
    let one = |mine: &str, theirs: &str| {
        let mut check = tool(&[
            "--touch-file",
            &path(mine),
            "--wait-for-file",
            &path(theirs),
            "--wait-cap-ms",
            "20000",
        ]);
        check.memory = Some(500 * MB);
        let key = history::key("repo", mine, &check);
        history::remember(&room.file("budget"), &key, |k| {
            k.peak = 12 * GB;
            k.workers = 1;
        });
        check
    };
    let checks = vec![("a", one("a", "b")), ("b", one("b", "a"))];
    let (done, _) = room.run(checks).await;
    assert!(
        done.iter().all(|d| d.status == CheckStatus::Passed),
        "{done:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn checks_run_with_a_low_priority() {
    let room = Room::new(None);
    // preci lowers it just after the start. The `nice` of macOS doesn't tell it.
    let asks = shell("sleep 1; ps -o nice= -p $$");
    let (done, _) = room.run(vec![("t", asks)]).await;
    assert_eq!(done[0].status, CheckStatus::Passed, "{done:?}");
    assert_eq!(room.text("run/t.log").trim(), "10");
}

/// Puts this PowerShell into a job with a normal priority limit, which is what a preci outside
/// does to a check that it lifts, and then runs the test binary in it.
#[cfg(windows)]
const IN_A_NORMAL_JOB: &str = r#"
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class Job {
    [StructLayout(LayoutKind.Sequential)] struct Basic {
        public long a, b; public uint Flags; public UIntPtr c, d; public uint e; public UIntPtr f;
        public uint Priority, g; }
    [StructLayout(LayoutKind.Sequential)] struct Extended {
        public Basic B; public ulong a, b, c, d, e, f; public UIntPtr g, h, i, j; }
    [DllImport("kernel32.dll")] static extern IntPtr CreateJobObject(IntPtr a, string n);
    [DllImport("kernel32.dll")] static extern bool SetInformationJobObject(IntPtr j, int c, ref Extended i, int n);
    [DllImport("kernel32.dll")] static extern bool AssignProcessToJobObject(IntPtr j, IntPtr p);
    [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
    public static bool Enter() {
        IntPtr job = CreateJobObject(IntPtr.Zero, null);
        var info = new Extended();
        info.B.Flags = 0x20; info.B.Priority = 0x20;
        return SetInformationJobObject(job, 9, ref info, Marshal.SizeOf(info))
            && AssignProcessToJobObject(job, GetCurrentProcess());
    }
}
'@
if (-not [Job]::Enter()) { exit 9 }
& $env:PRECI_TEST_EXE --exact $env:PRECI_TEST_NAME --nocapture
exit $LASTEXITCODE
"#;

/// preci inside a check that the outer preci has lifted: its own checks still start low, and are
/// lifted when they get nothing done themselves.
#[cfg(windows)]
#[tokio::test]
async fn a_check_in_a_lifted_job_is_lifted_after_its_own_wait() {
    let name = "a_check_in_a_lifted_job_is_lifted_after_its_own_wait";
    if std::env::var_os("PRECI_TEST_EXE").is_none() {
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", IN_A_NORMAL_JOB])
            .env("PRECI_TEST_EXE", std::env::current_exe().unwrap())
            .env("PRECI_TEST_NAME", name)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && said.contains("1 passed"),
            "{said}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let room = Room::new(None);
    // It waits, so it gets next to no processor time: after 10 to 20 seconds preci lifts it, and
    // only then does it end. That it starts below normal is read from its job, in win32.rs.
    let asks = def(&[
        "powershell",
        "-NoProfile",
        "-Command",
        "while ((Get-Process -Id $PID).PriorityClass -ne 'Normal') { Start-Sleep 1 }",
    ]);
    let (done, _) = room.run(vec![("t", asks)]).await;
    assert_eq!(done[0].status, CheckStatus::Passed, "{done:?}");
}

/// Another process holds the folder and hangs. A check starts all the same.
#[tokio::test]
#[ignore = "takes 40 seconds"]
async fn a_folder_that_stays_locked_keeps_no_check_from_running() {
    let room = Room::new(Some(machine(14 * GB)));
    let lock = std::fs::File::create(room.file("budget/lock")).unwrap();
    lock.lock().unwrap();
    let run = room.run(vec![("t", tool(&[]))]);
    let (done, _) = tokio::time::timeout(Duration::from_secs(120), run)
        .await
        .expect("it waits for ever");
    assert_eq!(done[0].status, CheckStatus::Passed);
}

// ---- a check that missed a file beside another one ----

/// Says `said`, fails, and waits for `theirs`, which the other check makes: so both ran at once.
fn failing(room: &Room, said: &str, mine: &str, theirs: &str, more: &[&str]) -> CheckDef {
    let path = |name: &str| room.file(name).to_string_lossy().into_owned();
    let (mine, theirs) = (path(mine), path(theirs));
    let mut args = vec!["--say", said, "--exit", "1", "--touch-file", &mine];
    args.extend(["--wait-for-file", &theirs]);
    args.extend(more);
    tool(&args)
}

fn beside(room: &Room) -> CheckDef {
    let path = |name: &str| room.file(name).to_string_lossy().into_owned();
    let (mine, theirs) = (path("b"), path("a"));
    tool(&["--touch-file", &mine, "--wait-for-file", &theirs])
}

fn missed(options: &mut RunOptions) {
    options.vanished = Some(Arc::new(|_| Some("gone.tmp".into())));
}

#[tokio::test]
async fn a_held_check_is_not_done_before_it_ran_alone() {
    let room = Room::new(Some(machine(14 * GB)));
    let once = room.file("once").to_string_lossy().into_owned();
    let lint = failing(&room, "x", "a", "b", &["--only-first", &once]);
    let mut after = tool(&[]);
    after.depends_on = vec!["lint".into()];
    let checks = vec![("lint", lint), ("other", beside(&room)), ("after", after)];
    let (done, events) = room.run_with(checks, missed).await;
    let finished: Vec<usize> = (0..events.len())
        .filter(|&i| matches!(&events[i], RunEvent::Finished(d) if d.name == "lint"))
        .collect();
    let second = events
        .iter()
        .rposition(|e| matches!(e, RunEvent::Started(n) if n == "lint"));
    let after_starts = events
        .iter()
        .position(|e| matches!(e, RunEvent::Started(n) if n == "after"));
    assert_eq!(finished.len(), 1, "{events:?}");
    assert!(second < Some(finished[0]), "{events:?}");
    assert!(after_starts > Some(finished[0]), "{events:?}");
    assert_eq!(done[0].status, CheckStatus::Passed, "{events:?}");
}

/// The first run stopped for memory and ran again: no third run for the file.
#[tokio::test]
async fn a_memory_stop_leaves_no_third_run_for_a_missing_file() {
    let room = Room::new(Some(machine(14 * GB)));
    let lint = failing(&room, "MemoryError", "a", "b", &[]);
    let checks = vec![("lint", lint), ("other", beside(&room))];
    let (_, events) = room.run_with(checks, missed).await;
    assert_eq!(starts(&events, "lint"), 2, "{events:?}");
}

/// The run alone then lacks memory: it is the second run, so there is no third.
#[tokio::test]
async fn a_run_alone_is_the_last_also_when_it_lacks_memory() {
    let room = Room::new(Some(machine(14 * GB)));
    let said = room.file("said");
    std::fs::write(&said, "x\n").unwrap();
    let path = said.to_string_lossy().into_owned();
    let lint = failing(&room, "x", "a", "b", &["--stdout-file", &path]);
    let checks = vec![("lint", lint), ("other", beside(&room))];
    let (_, events) = room
        .run_with(checks, |options| {
            options.vanished = Some(Arc::new(move |_| {
                std::fs::write(&said, "MemoryError\n").unwrap();
                Some("gone.tmp".into())
            }));
        })
        .await;
    assert_eq!(starts(&events, "lint"), 2, "{events:?}");
}
