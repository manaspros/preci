//! Checks that really allocate memory, a few hundred MB at most and under a small limit of their
//! own. This computer's memory is never filled.

#![cfg(debug_assertions)]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use indexmap::IndexMap;
use preci_core::config::{CheckDef, CheckKind, Where};
use preci_core::report::{CheckStatus, Resource};
use preci_runner::{CheckExecution, ExecPlan, Governed, Governor, RunEvent, RunOptions, execute};
use preci_testkit::fake_tool_path;
use tempfile::TempDir;

const MB: u64 = 1 << 20;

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

/// What preci, or whoever runs the tests, may have set about workers.
const WORKERS: [&str; 8] = [
    "CARGO_BUILD_JOBS",
    "RUST_TEST_THREADS",
    "NEXTEST_TEST_THREADS",
    "GOMAXPROCS",
    "PYTEST_XDIST_AUTO_NUM_WORKERS",
    "VITEST_MAX_WORKERS",
    "PRECI_INSIDE",
    "PRECI_SET",
];

/// Runs the test `name` again in a process of its own, with none of [`WORKERS`] but what `set`
/// says. A test starts with `if in_its_own_process(..) { return; }`: `false` in that process.
fn in_its_own_process(name: &str, set: &[(&str, String)]) -> bool {
    const MARK: &str = "PRECI_TEST_OWN_PROCESS";
    if std::env::var_os(MARK).is_some() {
        return false;
    }
    let mut test = std::process::Command::new(std::env::current_exe().unwrap());
    test.args(["--exact", name, "--nocapture"]).env(MARK, "1");
    for var in WORKERS {
        test.env_remove(var);
    }
    let out = test.envs(set.iter().cloned()).output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && said.contains("1 passed"),
        "{said}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    true
}

struct Room {
    dir: TempDir,
}

impl Room {
    fn new() -> Room {
        Room {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn budget(&self) -> std::path::PathBuf {
        self.dir.path().join("budget")
    }

    fn options(&self, governor: &Arc<Governor>) -> RunOptions {
        RunOptions {
            // Only ends a test that hangs. A busy computer can need a minute to start a process.
            default_timeout: Duration::from_secs(300),
            governed: Some(Governed {
                governor: Arc::clone(governor),
                run: "r_1".into(),
                place: "here".into(),
                scope: "repo".into(),
            }),
            ..RunOptions::default()
        }
    }

    fn plan(&self, checks: Vec<(&str, CheckDef)>) -> ExecPlan {
        ExecPlan {
            checks: checks
                .into_iter()
                .map(|(n, c)| (n.to_string(), c))
                .collect::<IndexMap<_, _>>(),
            repo_root: self.dir.path().to_path_buf(),
            run_dir: self.dir.path().join("run"),
            skip: HashMap::new(),
        }
    }

    async fn run(&self, checks: Vec<(&str, CheckDef)>) -> (Vec<CheckExecution>, Vec<RunEvent>) {
        self.run_by(Governor::new(Some(self.budget())), checks)
            .await
    }

    async fn run_by(
        &self,
        governor: Arc<Governor>,
        checks: Vec<(&str, CheckDef)>,
    ) -> (Vec<CheckExecution>, Vec<RunEvent>) {
        let events = Mutex::new(Vec::new());
        let done = execute(&self.plan(checks), &self.options(&governor), |e| {
            events.lock().unwrap().push(e);
        })
        .await;
        (done, events.into_inner().unwrap())
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_string_lossy().into_owned()
    }
}

fn log(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join("run").join(name)).unwrap_or_default()
}

#[tokio::test]
async fn the_peak_of_the_whole_tree_is_measured_and_remembered() {
    let room = Room::new();
    let def = check(&["--child-allocate-mb", "150", "--sleep-ms", "1500"]);
    let (done, _) = room.run(vec![("big", def.clone())]).await;
    assert_eq!(done[0].status, CheckStatus::Passed, "{done:?}");
    let used = done[0].resources.as_ref().unwrap();
    assert!(
        (150 * MB..400 * MB).contains(&used.peak_bytes),
        "{} MB",
        used.peak_bytes / MB
    );
    let key = preci_runner::history::key("repo", "big", &def);
    let known = preci_runner::history::recall(&room.budget(), &key).unwrap();
    assert_eq!(known.peak, used.peak_bytes);
    assert!(known.ms >= 1000);
}

#[tokio::test]
async fn a_check_over_its_own_limit_is_stopped_and_no_other() {
    let room = Room::new();
    let mut greedy = check(&["--allocate-mb", "400", "--sleep-ms", "3000"]);
    greedy.memory = Some(100 * MB);
    let calm = check(&["--sleep-ms", "1500"]);
    let (done, events) = room.run(vec![("greedy", greedy), ("calm", calm)]).await;
    assert_eq!(done[0].status, CheckStatus::Failed);
    let used = done[0].resources.as_ref().unwrap();
    let shortage = used.shortage.as_ref().unwrap_or_else(|| {
        panic!("{:?}\n{}", done[0], log(room.dir.path(), "greedy.log"));
    });
    assert_eq!(shortage.of, Resource::Memory);
    assert!(shortage.proven && !shortage.computer, "{shortage:?}");
    assert!(used.retried, "it got a second try");
    assert_eq!(done[1].status, CheckStatus::Passed, "{:?}", done[1]);
    let again = |e: &&RunEvent| matches!(e, RunEvent::Waiting(n, t) if n == "greedy" && t.contains("once more"));
    assert_eq!(events.iter().filter(again).count(), 1, "{events:?}");
}

/// Also when a shell stands between preci and the program.
#[tokio::test]
async fn a_limit_holds_for_what_a_line_of_a_shell_text_starts() {
    let room = Room::new();
    let mut greedy = check(&[]);
    let tool = greedy.run[0].replace('\\', "/");
    greedy.shell = true;
    greedy.run = vec![format!(
        "echo start\n'{tool}' --allocate-mb 400 --sleep-ms 3000\necho end"
    )];
    greedy.memory = Some(100 * MB);
    let (done, _) = room.run(vec![("greedy", greedy)]).await;
    let said = log(room.dir.path(), "greedy.log");
    assert_eq!(done[0].status, CheckStatus::Failed, "{said}");
    let used = done[0].resources.as_ref().unwrap();
    let shortage = used.shortage.as_ref().unwrap_or_else(|| panic!("{said}"));
    assert!(shortage.proven && !shortage.computer, "{shortage:?}");
    assert!(!said.contains("end\n"), "{said}");
}

/// A check that needs 60 MB for each worker it is allowed, and may have half of what every core
/// would take.
async fn passes_on_the_second_try() {
    let room = Room::new();
    // It holds what it took for a while: where the system sets no limit, preci only looks twice a
    // second, and a tool that is gone by then was never too large.
    let mut def = check(&["--allocate-mb-per-worker", "60", "--sleep-ms", "3000"]);
    let cores = preci_runner::machine::cores() as u64;
    if cores < 4 {
        return;
    }
    def.memory = Some(60 * MB * cores / 2);
    let (done, _) = room.run(vec![("t", def.clone())]).await;
    assert_eq!(done[0].status, CheckStatus::Passed, "{:?}", done[0]);
    let used = done[0].resources.as_ref().unwrap();
    assert!(used.retried && used.shortage.is_none(), "{used:?}");
    assert!(room.dir.path().join("run").join("t.first.log").exists());

    let (done, events) = room.run(vec![("t", def)]).await;
    assert_eq!(done[0].status, CheckStatus::Passed);
    assert!(!done[0].resources.as_ref().unwrap().retried, "{events:?}");
}

#[tokio::test]
async fn a_second_try_with_fewer_workers_is_a_normal_pass_and_remembered() {
    let name = "a_second_try_with_fewer_workers_is_a_normal_pass_and_remembered";
    if in_its_own_process(name, &[]) {
        return;
    }
    passes_on_the_second_try().await;
}

/// preci inside a check of another preci: the outer one has set the workers, and said so.
#[tokio::test]
async fn a_second_try_lowers_what_an_outer_preci_set() {
    let cores = preci_runner::machine::cores();
    let set = [
        ("GOMAXPROCS", cores.to_string()),
        ("PRECI_SET", format!("GOMAXPROCS={cores}")),
    ];
    if in_its_own_process("a_second_try_lowers_what_an_outer_preci_set", &set) {
        return;
    }
    passes_on_the_second_try().await;
}

#[tokio::test]
async fn an_ordinary_failure_stays_one() {
    let room = Room::new();
    let (done, events) = room.run(vec![("t", check(&["--exit", "1"]))]).await;
    assert_eq!(done[0].status, CheckStatus::Failed);
    assert_eq!(done[0].exit_code, Some(1));
    assert!(done[0].resources.as_ref().unwrap().shortage.is_none());
    let started = |e: &&RunEvent| matches!(e, RunEvent::Started(_));
    assert_eq!(events.iter().filter(started).count(), 1);
}

#[tokio::test]
async fn heavy_checks_of_two_runs_never_overlap() {
    let room = Room::new();
    let governor = |_| Governor::new(Some(room.budget()));
    let (one, two) = (governor(1), {
        std::thread::sleep(Duration::from_millis(5));
        governor(2)
    });
    // Each takes most of any computer, by its own account.
    let total = preci_runner::machine::Machine::read().unwrap().total;
    let events = Mutex::new(Vec::new());
    let run = |name: &'static str, governor: Arc<Governor>| {
        let mut def = check(&["--sleep-ms", "700"]);
        def.memory = Some(total);
        let plan = room.plan(vec![(name, def.clone())]);
        let key = preci_runner::history::key("repo", name, &def);
        preci_runner::history::remember(&room.budget(), &key, |k| {
            k.peak = total / 10 * 8;
            k.workers = 1;
        });
        let options = room.options(&governor);
        let events = &events;
        async move { execute(&plan, &options, |e| events.lock().unwrap().push(e)).await }
    };
    let (a, b) = tokio::join!(run("a", one), run("b", two));
    assert_eq!(a[0].status, CheckStatus::Passed, "{a:?}");
    assert_eq!(b[0].status, CheckStatus::Passed, "{b:?}");
    let events = events.into_inner().unwrap();
    let mut running = 0;
    for e in &events {
        match e {
            RunEvent::Started(_) => running += 1,
            RunEvent::Finished(_) => running -= 1,
            _ => {}
        }
        assert!(running <= 1, "{events:?}");
    }
    let waited = events
        .iter()
        .any(|e| matches!(e, RunEvent::Waiting(_, t) if t.contains("number 1 in line")));
    assert!(waited, "{events:?}");
}

#[tokio::test]
async fn tools_get_a_share_of_the_cores_unless_the_check_says_otherwise() {
    let name = "tools_get_a_share_of_the_cores_unless_the_check_says_otherwise";
    if in_its_own_process(name, &[]) {
        return;
    }
    let room = Room::new();
    // Enough for both, whatever this computer has left now.
    let machine = preci_runner::machine::Machine {
        total: 32 << 30,
        available: 24 << 30,
        room: 24 << 30,
        cores: 8,
        own_limit: false,
    };
    let governor = Governor::on(Some(machine), Some(room.budget()));
    let mut own = check(&["--print-env", "CARGO_BUILD_JOBS", "--sleep-ms", "3000"]);
    own.env.insert("CARGO_BUILD_JOBS".into(), "77".into());
    let given = check(&["--print-env", "gomaxprocs", "--sleep-ms", "300"]);
    let told = check(&["--print-env", "preci_set", "--sleep-ms", "300"]);
    let (done, _) = room
        .run_by(
            governor,
            vec![("own", own), ("given", given), ("told", told)],
        )
        .await;
    // What preci set, it says, so that a preci inside the check may lower it.
    let note = log(room.dir.path(), "told.log");
    let gomaxprocs = done[2].resources.as_ref().unwrap().limits.clone();
    let line = gomaxprocs
        .iter()
        .find(|l| l.starts_with("GOMAXPROCS="))
        .unwrap();
    assert!(note.contains(line.as_str()), "{note} {line}");
    assert!(log(room.dir.path(), "own.log").contains("CARGO_BUILD_JOBS=77"));
    let text = log(room.dir.path(), "given.log");
    let limits = &done[1].resources.as_ref().unwrap().limits;
    let line = limits
        .iter()
        .find(|l| l.starts_with("GOMAXPROCS="))
        .unwrap();
    assert!(text.contains(line.as_str()), "{text} {limits:?}");
    assert!(
        !done[0]
            .resources
            .as_ref()
            .unwrap()
            .limits
            .iter()
            .any(|l| l.starts_with("CARGO_"))
    );
}

#[test]
fn the_repo_and_the_user_win() {
    use preci_runner::tame::limits;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let none = |_: &str| None;
    let mut def = check(&[]);
    def.run = vec!["npx".into(), "jest".into()];
    let all = limits(&def, root, 2, 8, None, none);
    assert_eq!(all.env["VITEST_MAX_WORKERS"], "2");
    assert_eq!(all.args, ["--maxWorkers=2"]);
    assert_eq!(limits(&def, root, 8, 8, None, none), Default::default());

    let write = |file: &str, text: &str| {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(".cargo/config.toml", "[build]\njobs = 5\n");
    write("vitest.config.ts", "maxWorkers: 3");
    write("jest.config.js", "maxWorkers: 3");
    let user = |name: &str| (name == "GOMAXPROCS").then(|| "9".to_string());
    let some = limits(&def, root, 2, 8, None, user);
    assert!(some.args.is_empty());
    for name in ["CARGO_BUILD_JOBS", "VITEST_MAX_WORKERS", "GOMAXPROCS"] {
        assert!(!some.env.contains_key(name), "{name}");
    }
    assert!(some.env.contains_key("RUST_TEST_THREADS"));

    let heap = |now: Option<&str>| {
        let now = now.map(String::from);
        let get = move |name: &str| now.clone().filter(|_| name == "NODE_OPTIONS");
        limits(&def, root, 8, 8, Some(4096), get)
            .env
            .get("NODE_OPTIONS")
            .cloned()
    };
    assert_eq!(heap(None).unwrap(), "--max-old-space-size=4096");
    assert_eq!(
        heap(Some("--no-warnings")).unwrap(),
        "--no-warnings --max-old-space-size=4096"
    );
    assert_eq!(heap(Some("--max_old_space_size=100")), None);
}

#[test]
fn what_an_outer_preci_set_may_be_lowered_and_never_raised() {
    use preci_runner::tame::limits;
    let dir = tempfile::tempdir().unwrap();
    let def = check(&[]);
    let with = |value: &'static str, note: &'static str| {
        move |name: &str| match name {
            "GOMAXPROCS" | "CARGO_BUILD_JOBS" => Some(value.to_string()),
            "PRECI_SET" => Some(note.to_string()),
            _ => None,
        }
    };
    let note = "CARGO_BUILD_JOBS=4;GOMAXPROCS=4";
    let lower = limits(&def, dir.path(), 2, 8, None, with("4", note));
    assert_eq!(lower.env["GOMAXPROCS"], "2");
    assert_eq!(lower.env["CARGO_BUILD_JOBS"], "2");

    // More room here than the outer preci gave: its value stays.
    let more = limits(&def, dir.path(), 6, 8, None, with("4", note));
    assert!(!more.env.contains_key("GOMAXPROCS"), "{:?}", more.env);
    assert!(!more.env.contains_key("CARGO_BUILD_JOBS"), "{:?}", more.env);

    // Changed since preci set it: now it is the person's.
    let theirs = limits(&def, dir.path(), 2, 8, None, with("9", note));
    assert!(!theirs.env.contains_key("GOMAXPROCS"), "{:?}", theirs.env);
    assert!(
        !theirs.env.contains_key("CARGO_BUILD_JOBS"),
        "{:?}",
        theirs.env
    );
}

/// A value that the check's `env` sets is the person's. An old note must not name it any more.
#[test]
fn a_note_that_no_longer_holds_is_taken_back() {
    use preci_runner::tame::limits;
    let dir = tempfile::tempdir().unwrap();
    let mut def = check(&[]);
    def.env.insert("GOMAXPROCS".into(), "5".into());
    let get = |name: &str| match name {
        "GOMAXPROCS" => Some("4".to_string()),
        "PRECI_SET" => Some("GOMAXPROCS=5".to_string()),
        _ => None,
    };
    let got = limits(&def, dir.path(), 8, 8, None, get);
    assert_eq!(got.env["PRECI_SET"], "");
}

/// Windows takes a variable in any case.
#[cfg(windows)]
#[test]
fn a_variable_of_the_check_in_another_case_wins() {
    use preci_runner::tame::limits;
    let dir = tempfile::tempdir().unwrap();
    let mut def = check(&[]);
    def.env.insert("gomaxprocs".into(), "3".into());
    let got = limits(&def, dir.path(), 2, 8, None, |_| None);
    assert!(!got.env.contains_key("GOMAXPROCS"), "{:?}", got.env);
}

/// The outer preci gave one worker: nothing is left to lower, and preci doesn't say so.
#[tokio::test]
async fn a_second_try_of_a_check_with_one_worker_says_how_many_it_has() {
    let name = "a_second_try_of_a_check_with_one_worker_says_how_many_it_has";
    let set = [
        ("GOMAXPROCS", "1".to_string()),
        ("PRECI_SET", "GOMAXPROCS=1".to_string()),
    ];
    if in_its_own_process(name, &set) {
        return;
    }
    let room = Room::new();
    let mut def = check(&["--allocate-mb", "200", "--sleep-ms", "3000"]);
    def.memory = Some(60 * MB);
    let (done, events) = room.run(vec![("t", def)]).await;
    assert_eq!(done[0].status, CheckStatus::Failed, "{:?}", done[0]);
    let told: Vec<&String> = events
        .iter()
        .filter_map(|e| match e {
            RunEvent::Waiting(_, t) if t.contains("once more") => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(told.len(), 1, "{events:?}");
    assert!(
        told[0].ends_with("It runs once more, alone, with 1 worker"),
        "{}",
        told[0]
    );
}

#[tokio::test]
async fn a_cancelled_run_gives_its_memory_back_and_leaves_no_process() {
    let room = Room::new();
    let governor = Governor::new(Some(room.budget()));
    let up = room.path("up");
    let def = check(&["--touch-file", &up, "--sleep-ms", "60000"]);
    let plan = room.plan(vec![("long", def)]);
    let options = room.options(&governor);
    let run = execute(&plan, &options, |_| {});
    let started = async {
        while !Path::new(&up).exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        _ = run => panic!("it can't be done"),
        () = started => {}
    }
    // The thread that watched the check gives the memory back, a moment later.
    for _ in 0..100 {
        if preci_runner::budget::look(&room.budget()).is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let left = preci_runner::budget::look(&room.budget());
    panic!("still there after 5 seconds: {left:?}");
}
