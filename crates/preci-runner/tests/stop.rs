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

/// What a check started in the background, such as the daemon of a build tool, lives on when the
/// check ends by itself.
#[cfg(unix)]
#[tokio::test]
async fn a_normal_end_leaves_a_daemon() {
    for away in ["session", "orphan"] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pids");
        let done = run(dir.path(), leaving(away, &file, &[])).await;
        assert_eq!(done.status, CheckStatus::Passed, "{away}: {done:?}");
        let started = pids(&file);
        assert!(!started.is_empty(), "{away}: the check started nothing");
        for pid in started {
            std::thread::sleep(Duration::from_secs(1));
            assert!(alive(pid), "{away}: {pid} was ended");
            kill(pid);
        }
    }
}

/// An orphan with no mark, as redis is one: preci saw it while its parent lived.
#[cfg(unix)]
#[tokio::test]
async fn a_timeout_ends_what_it_saw_before_its_parent_ended() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("pids");
    let more = [
        "--child-clean",
        "--linger-ms",
        "3000",
        "--sleep-ms",
        "120000",
    ];
    let mut def = leaving("orphan", &file, &more);
    def.timeout = Some(Duration::from_secs(12));
    let done = run(dir.path(), def).await;
    assert_eq!(done.status, CheckStatus::TimedOut, "{done:?}");
    none_live_on(&file, "orphan");
    let log = std::fs::read_to_string(&done.log_path).unwrap();
    assert!(log.contains("preci also ended "), "{log}");
}

/// The fake tool under the name of a browser.
#[cfg(unix)]
fn named_as_a_browser(dir: &Path, def: &mut CheckDef) {
    let firefox = dir.join("firefox");
    std::fs::copy(fake_tool_path(), &firefox).unwrap();
    def.run[0] = firefox.to_string_lossy().into_owned();
}

/// A person's browser that a check opened lives on; one that a test drives does not.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_leaves_a_persons_browser_and_ends_a_driven_one() {
    for (driven, away) in [(false, "session"), (false, "group"), (true, "session")] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pids");
        let mut more = vec!["--sleep-ms", "120000"];
        more.extend(driven.then_some("--child-headless"));
        let mut def = leaving(away, &file, &more);
        named_as_a_browser(dir.path(), &mut def);
        def.timeout = Some(Duration::from_secs(10));
        let done = run(dir.path(), def).await;
        assert_eq!(done.status, CheckStatus::TimedOut, "{away}: {done:?}");
        if driven {
            none_live_on(&file, away);
        } else {
            std::thread::sleep(Duration::from_secs(1));
            for pid in pids(&file) {
                assert!(alive(pid), "{away}: {pid} was ended");
                kill(pid);
            }
        }
    }
}

/// An app of our own, opened as `open` opens any: launchd is its parent.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_stop_leaves_an_app_that_the_check_opened() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("Stand In.app");
    let programs = app.join("Contents/MacOS");
    std::fs::create_dir_all(&programs).unwrap();
    std::fs::copy(fake_tool_path(), programs.join("stand-in")).unwrap();
    let plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
        <key>CFBundleExecutable</key><string>stand-in</string>\
        <key>CFBundleIdentifier</key><string>dev.preci.stand-in</string>\
        <key>CFBundlePackageType</key><string>APPL</string></dict></plist>";
    std::fs::write(app.join("Contents/Info.plist"), plist).unwrap();
    let mut def = check(&[]);
    def.shell = true;
    let open = format!(
        "open -n -a '{}' --args --sleep-ms 120000; sleep 100",
        app.display()
    );
    def.run = vec![open];
    def.timeout = Some(Duration::from_secs(10));
    let done = run(dir.path(), def).await;
    assert_eq!(done.status, CheckStatus::TimedOut, "{done:?}");
    std::thread::sleep(Duration::from_secs(1));
    let found = Command::new("pgrep")
        // The number is this test's own: the other app tests run beside it.
            .args(["-f", "Contents/MacOS/stand-in --sleep-ms 120000"])
        .output()
        .unwrap();
    let found = String::from_utf8_lossy(&found.stdout);
    let all: Vec<u32> = found.lines().filter_map(|l| l.parse().ok()).collect();
    assert!(
        !all.is_empty(),
        "the app was ended, or never opened: {done:?}"
    );
    all.into_iter().for_each(kill);
}

#[cfg(unix)]
fn kill(pid: u32) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
}

/// Linux cuts a name after 15 bytes, here inside a letter.
#[cfg(unix)]
#[tokio::test]
async fn a_name_cut_inside_a_letter_hides_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("pids");
    let mut def = leaving("orphan", &file, &["--sleep-ms", "120000"]);
    let tool = dir
        .path()
        .join("\u{e4}\u{e4}\u{e4}\u{e4}\u{e4}\u{e4}\u{e4}\u{e4}");
    std::fs::copy(fake_tool_path(), &tool).unwrap();
    def.run[0] = tool.to_string_lossy().into_owned();
    def.timeout = Some(Duration::from_secs(10));
    let done = run(dir.path(), def).await;
    assert_eq!(done.status, CheckStatus::TimedOut, "{done:?}");
    none_live_on(&file, "orphan");
}

/// Homebrew's and Xcode's Python run in a bundle inside a framework. That is no app of a person.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_timeout_ends_an_orphan_in_a_framework_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("pids");
    let programs = dir
        .path()
        .join("Python.framework/Versions/3.13/Resources/Python.app/Contents/MacOS");
    std::fs::create_dir_all(&programs).unwrap();
    std::fs::copy(fake_tool_path(), programs.join("Python")).unwrap();
    let mut def = leaving("orphan", &file, &["--sleep-ms", "120000"]);
    def.run[0] = programs.join("Python").to_string_lossy().into_owned();
    def.timeout = Some(Duration::from_secs(10));
    let done = run(dir.path(), def).await;
    assert_eq!(done.status, CheckStatus::TimedOut, "{done:?}");
    none_live_on(&file, "orphan");
}

/// Apps that `open` starts and that preci can't know by the path of their program: the folder of
/// one is deleted while it runs, and the program of another is a script that starts the real one.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_timeout_leaves_a_deleted_app_and_a_script_app() {
    for script in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Stand In.app");
        let programs = app.join("Contents/MacOS");
        std::fs::create_dir_all(&programs).unwrap();
        let tool = programs.join(if script { "real-thing" } else { "stand-in" });
        std::fs::copy(fake_tool_path(), &tool).unwrap();
        if script {
            use std::os::unix::fs::PermissionsExt;
            let start = programs.join("stand-in");
            std::fs::write(
                &start,
                "#!/bin/sh\n\"$(dirname \"$0\")/real-thing\" \"$@\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&start, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
            <key>CFBundleExecutable</key><string>stand-in</string>\
            <key>CFBundleIdentifier</key><string>dev.preci.stand-in-3</string>\
            <key>CFBundlePackageType</key><string>APPL</string></dict></plist>";
        std::fs::write(app.join("Contents/Info.plist"), plist).unwrap();
        let ms = if script { "120001" } else { "120002" };
        let mut def = check(&[]);
        def.shell = true;
        def.run = vec![format!(
            "open -n -a '{}' --args --sleep-ms {ms}; sleep 100",
            app.display()
        )];
        def.timeout = Some(Duration::from_secs(15));
        let opened = move || {
            let found = Command::new("pgrep")
                .args(["-f", &format!("MacOS/[a-z-]* --sleep-ms {ms}")])
                .output()
                .unwrap();
            let found = String::from_utf8_lossy(&found.stdout);
            found
                .lines()
                .filter_map(|l| l.parse().ok())
                .collect::<Vec<u32>>()
        };
        let delete = (!script).then(|| {
            let app = app.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while opened().is_empty() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(100));
                }
                std::fs::remove_dir_all(app).unwrap();
            })
        });
        let done = run(dir.path(), def).await;
        if let Some(delete) = delete {
            delete.join().unwrap();
        }
        assert_eq!(done.status, CheckStatus::TimedOut, "{script}: {done:?}");
        std::thread::sleep(Duration::from_secs(1));
        let all = opened();
        assert!(!all.is_empty(), "script {script}: the app was ended");
        all.into_iter().for_each(kill);
    }
}
