//! `preci_core::proc::Held`: a git that never starts must not stop preci, and no git stays when
//! preci ends. Each test starts this test program again as the preci that is looked at, so that the
//! test hooks' variables are its own, and so that it can be killed.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use preci_core::git::Repo;
use preci_core::proc::{Held, Input};

const ROLE: &str = "PRECI_HELD_ROLE";

/// This test program again, as the preci in `dir` that does `role`.
fn preci(role: &str, dir: &Path, env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["role", "--exact", "--nocapture"])
        .current_dir(dir)
        .env(ROLE, role)
        .envs(env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// What it said, and whether it ended well. It may not wait forever.
fn ends(mut cmd: Command) -> (bool, String) {
    let mut child = cmd.spawn().unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(60) {
            stop(child);
            panic!("preci waits for a git that never starts");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    let said = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8_lossy(&said).into_owned(),
    )
}

fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Not a test: what the preci that a test starts does.
#[test]
// The detached one is meant to go on, and is not waited for.
#[allow(clippy::zombie_processes)]
fn role() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let repo = || Repo::discover(Path::new(".")).unwrap().unwrap();
    match role.as_str() {
        "head" => println!("head {}", repo().head().unwrap()),
        "head-fails" => println!("said {}", repo().head().unwrap_err()),
        "files" => println!("files {}", repo().files_id().unwrap()),
        "slow" => {
            let out = repo()
                .command()
                .args(["-c", "alias.slow=!sleep 3 && echo done", "slow"])
                .held_output(Input::Nothing)
                .unwrap();
            println!("slow {}", String::from_utf8_lossy(&out.stdout));
        }
        // A git whose own program never starts, the first time: the test program as `git`.
        "below" => {
            let out = Command::new(Path::new("stand-in").join(git_name()))
                .args(["rev-parse", "role", "--exact", "--nocapture"])
                .env(ROLE, "wrapper")
                .held_output(Input::Nothing)
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            println!("{}", String::from_utf8_lossy(&out.stdout));
        }
        "wrapper" => wrapper(),
        // What git was told not to look at: `hash-object` reads the paths from preci.
        "hidden" => {
            for change in repo().hidden_changes().unwrap() {
                println!("changed {}", change.path);
            }
        }
        // A git that has ended while a program of it still holds its output.
        "left" => {
            let out = Command::new(Path::new("stand-in").join(git_name()))
                .args(["rev-parse", "role", "--exact", "--nocapture"])
                .env(ROLE, "leaves")
                .held_output(Input::Nothing);
            match out {
                Ok(out) => println!("answered {out:?}"),
                Err(why) => println!("said {why}"),
            }
        }
        "leaves" => {
            Command::new(std::env::current_exe().unwrap())
                .args(["role", "--exact"])
                .env(ROLE, "holds")
                .spawn()
                .unwrap();
        }
        "holds" => std::thread::sleep(Duration::from_secs(40)),
        // A git that runs a program of its own, through its shell as for a hook or an alias.
        "through-git" => {
            let exe = std::env::current_exe().unwrap();
            let exe = exe.to_string_lossy().replace('\\', "/");
            let alias = format!("alias.stays=!'{exe}' role --exact --nocapture");
            let out = repo()
                .command()
                .args(["-c", &alias, "stays"])
                .env(ROLE, "stays")
                .held_output(Input::Nothing)
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        // git asks a person to log in, and opens a window for it.
        "asks" => {
            let exe = std::env::current_exe().unwrap();
            let exe = exe.to_string_lossy().replace('\\', "/");
            let alias = format!("alias.opens=!'{exe}' role --exact --nocapture");
            repo()
                .command()
                .args(["-c", &alias, "opens"])
                .env(ROLE, "window")
                .held_asking(Input::Nothing)
                .unwrap();
        }
        "window" => {
            std::fs::write("opened", "").unwrap();
            std::thread::sleep(Duration::from_secs(3));
            std::fs::write("survived", "").unwrap();
        }
        "stays" => {
            std::fs::write("stays-id", std::process::id().to_string()).unwrap();
            std::thread::sleep(Duration::from_secs(120));
        }
        "detaches" => {
            repo().head().unwrap();
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["role", "--exact"]).env(ROLE, "later");
            preci_core::proc::clear_repo_env(&mut cmd);
            preci_core::proc::spawn_detached(&mut cmd).unwrap();
        }
        "later" => {
            std::thread::sleep(Duration::from_secs(3));
            std::fs::write("survived", "").unwrap();
        }
        other => panic!("unknown role {other}"),
    }
}

fn git_name() -> &'static str {
    if cfg!(windows) { "git.exe" } else { "git" }
}

fn wrapper() {
    if std::fs::File::create_new("started-once").is_err() {
        println!("second try");
        return;
    }
    #[cfg(windows)]
    let mut frozen = {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("git");
        // CREATE_SUSPENDED: it has no processor time, and its only thread waits.
        cmd.arg("--version").creation_flags(0x4);
        cmd
    };
    #[cfg(unix)]
    let mut frozen = {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "kill -STOP $$"]);
        cmd
    };
    let status = frozen.stdout(Stdio::null()).status().unwrap();
    std::process::exit(if status.success() { 0 } else { 1 });
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A repo with one commit, and its id.
fn repo() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
    let head = Repo::discover(dir.path()).unwrap().unwrap().head().unwrap();
    (dir, head)
}

/// The hooks: the first `times` starts of `git <name>` never start, and preci looks after 500 ms.
const FREEZE: &str = "PRECI_TEST_FREEZE_GIT";
const AFTER: (&str, &str) = ("PRECI_TEST_FROZEN_MS", "500");

#[test]
fn a_git_that_never_starts_is_started_again() {
    let (dir, head) = repo();
    let (ok, said) = ends(preci(
        "head",
        dir.path(),
        &[(FREEZE, "rev-parse --verify HEAD:1"), AFTER],
    ));
    assert!(ok && said.contains(&head), "{said}");
}

#[test]
fn a_git_that_never_starts_twice_is_a_plain_error() {
    let (dir, _) = repo();
    let (ok, said) = ends(preci(
        "head-fails",
        dir.path(),
        &[(FREEZE, "rev-parse --verify HEAD:9"), AFTER],
    ));
    assert!(ok, "{said}");
    assert!(
        said.contains("`git rev-parse --verify HEAD` never started"),
        "{said}"
    );
    assert!(said.contains("Run `preci run` again."), "{said}");
}

/// It never ran, so it wrote nothing.
#[test]
fn a_writing_git_that_never_starts_is_started_again() {
    let (dir, _) = repo();
    std::fs::write(dir.path().join("new.txt"), "new").unwrap();
    let (ok, said) = ends(preci("files", dir.path(), &[(FREEZE, "add:1"), AFTER]));
    assert!(ok && said.contains("files "), "{said}");
}

#[test]
fn a_program_of_git_that_never_starts_is_ended_and_a_question_asked_again() {
    let dir = tempfile::tempdir().unwrap();
    let stand_in = dir.path().join("stand-in");
    std::fs::create_dir(&stand_in).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), stand_in.join(git_name())).unwrap();
    let (ok, said) = ends(preci("below", dir.path(), &[AFTER]));
    assert!(ok && said.contains("second try"), "{said}");
}

#[test]
fn a_slow_git_is_left_alone() {
    let (dir, _) = repo();
    let (ok, said) = ends(preci("slow", dir.path(), &[AFTER]));
    assert!(ok && said.contains("slow done"), "{said}");
}

#[test]
fn a_detached_preci_outlives_one_that_ran_git() {
    let (dir, _) = repo();
    let (ok, said) = ends(preci("detaches", dir.path(), &[]));
    assert!(ok, "{said}");
    assert!(soon(|| dir.path().join("survived").is_file()));
}

/// Unix knows only the git itself, see `preci_core::proc::Held`.
#[cfg(windows)]
#[test]
fn what_git_started_ends_with_preci_too() {
    let (dir, _) = repo();
    let mut cmd = preci("through-git", dir.path(), &[]);
    let child = cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let child = child.unwrap();
    let id = || -> Option<u32> {
        let text = std::fs::read_to_string(dir.path().join("stays-id")).ok()?;
        text.parse().ok()
    };
    assert!(soon(|| id().is_some()), "git's program did not start");
    let program = id().unwrap();
    stop(child);
    let gone = soon(|| !runs(program));
    if !gone {
        end(program);
    }
    assert!(
        gone,
        "{program}, which git started, stayed after preci was killed"
    );
}

/// Whether the process `id` is there.
fn runs(id: u32) -> bool {
    #[cfg(windows)]
    let out = Command::new("tasklist")
        .args(["/NH", "/FI", &format!("PID eq {id}")])
        .output();
    #[cfg(unix)]
    let out = Command::new("ps")
        .args(["-o", "pid=", "-p", &id.to_string()])
        .output();
    String::from_utf8_lossy(&out.unwrap().stdout)
        .split_whitespace()
        .any(|word| word == id.to_string())
}

fn end(id: u32) {
    let id = id.to_string();
    #[cfg(windows)]
    let _ = Command::new("taskkill").args(["/F", "/PID", &id]).output();
    #[cfg(unix)]
    let _ = Command::new("kill").args(["-9", &id]).output();
}

fn soon(mut done: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    while !done() {
        if started.elapsed() > Duration::from_secs(20) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// preci is killed while its git, which never started, still waits.
#[test]
fn no_git_stays_when_preci_is_killed() {
    let (dir, _) = repo();
    let ids: PathBuf = dir.path().join("ids");
    let env = [
        (FREEZE, "rev-parse --verify HEAD:1"),
        ("PRECI_TEST_FROZEN_MS", "600000"),
        ("PRECI_TEST_GIT_PIDS", ids.to_str().unwrap()),
    ];
    let mut cmd = preci("head", dir.path(), &env);
    let child = cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let child = child.unwrap();
    // The last line: the call that hangs.
    let frozen = || -> Option<u32> {
        let text = std::fs::read_to_string(&ids).ok()?;
        let line = text.lines().find(|l| l.ends_with(" frozen"))?;
        line.split(' ').next()?.parse().ok()
    };
    assert!(soon(|| frozen().is_some()), "no git started");
    let git = frozen().unwrap();
    assert!(runs(git));
    stop(child);
    let gone = soon(|| !runs(git));
    if !gone {
        end(git);
    }
    assert!(gone, "git {git} stayed after preci was killed");
}

/// git has read all of its input when a program that it starts for a file never runs. Asked again, it
/// must get the whole input again: with none of it, it says that no file differs.
#[test]
fn a_git_that_is_asked_again_reads_all_of_its_input_again() {
    let (dir, _) = repo();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    git(dir.path(), &["add", "a.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "a"]);
    git(dir.path(), &["update-index", "--skip-worktree", "a.txt"]);
    std::fs::write(dir.path().join("a.txt"), "two\n").unwrap();
    // The filter of the file: the first time it waits for a program that never runs.
    let exe = std::env::current_exe().unwrap();
    let exe = exe.to_string_lossy().replace('\\', "/");
    let clean = format!(
        "test -e started-once || {ROLE}=wrapper '{exe}' role --exact --nocapture >/dev/null; cat"
    );
    git(dir.path(), &["config", "filter.once.clean", &clean]);
    std::fs::write(
        dir.path().join(".git/info/attributes"),
        "a.txt filter=once\n",
    )
    .unwrap();
    let (ok, said) = ends(preci("hidden", dir.path(), &[AFTER]));
    assert!(dir.path().join("started-once").is_file(), "{said}");
    assert!(ok && said.contains("changed a.txt"), "{said}");
}

/// The git that preci started has ended, so there is nothing below it that preci could look at.
#[test]
fn a_program_that_holds_the_output_of_an_ended_git_is_not_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let stand_in = dir.path().join("stand-in");
    std::fs::create_dir(&stand_in).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), stand_in.join(git_name())).unwrap();
    let started = Instant::now();
    let (ok, said) = ends(preci("left", dir.path(), &[AFTER]));
    assert!(ok && said.contains("still holds its output"), "{said}");
    assert!(started.elapsed() < Duration::from_secs(30), "{said}");
}

/// `held_output` has started it a second time already. Nobody above it asks a third.
#[test]
fn a_git_that_stays_frozen_is_started_twice_in_all() {
    let (dir, _) = repo();
    let pids = dir.path().join("pids");
    let pids_at = pids.to_str().unwrap();
    let (ok, said) = ends(preci(
        "head-fails",
        dir.path(),
        &[
            (FREEZE, "rev-parse --verify HEAD:99"),
            ("PRECI_TEST_GIT_PIDS", pids_at),
            AFTER,
        ],
    ));
    assert!(ok && said.contains("never started"), "{said}");
    let started = std::fs::read_to_string(&pids).unwrap();
    assert_eq!(started.matches("frozen").count(), 2, "{started}");
}

/// Git Credential Manager may open the browser for a login, and that browser is the person's.
#[test]
fn a_window_that_a_person_was_asked_in_outlives_preci() {
    let (dir, _) = repo();
    let child = preci("asks", dir.path(), &[]).spawn().unwrap();
    let wait_for = |name: &str| {
        let started = Instant::now();
        while !dir.path().join(name).is_file() && started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        dir.path().join(name).is_file()
    };
    assert!(wait_for("opened"));
    stop(child);
    assert!(wait_for("survived"), "it ended with preci");
}
