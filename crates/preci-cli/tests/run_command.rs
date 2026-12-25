//! `preci -- <command>` through the real binary. What the computer "has" comes from a file that
//! only debug builds read, so nothing here fills its memory.

#![cfg(debug_assertions)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use preci_testkit::{
    fake_tool_path, fixture, install_program, preci_command, preci_exe, sandboxed, write_program,
};
use serde_json::Value;
use tempfile::TempDir;

const HANG: Duration = Duration::from_secs(120);

/// A computer of our own making, and folders that are no repos.
struct Desk {
    dir: TempDir,
}

impl Desk {
    fn new() -> Desk {
        let desk = Desk {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(desk.path("a")).unwrap();
        std::fs::create_dir_all(desk.path("b")).unwrap();
        desk.computer(16_000, 12_000);
        desk
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn text(&self, name: &str) -> String {
        self.path(name).to_string_lossy().into_owned()
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn computer(&self, total_mb: u64, left_mb: u64) {
        // In one step, because it is read all the time.
        let new = self.path("computer.new");
        std::fs::write(&new, format!("{total_mb} {left_mb} {}", cores())).unwrap();
        until("the numbers are in place", || {
            std::fs::rename(&new, self.path("computer")).is_ok()
        });
    }

    fn with_env(&self, mut cmd: Command, dir: &Path) -> Command {
        cmd.env("PRECI_TEST_MACHINE", self.path("computer"))
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .current_dir(dir);
        for name in ["CLAUDECODE", "CODEX_SANDBOX", "GOMAXPROCS", "PRECI_INSIDE"] {
            cmd.env_remove(name);
        }
        cmd
    }

    /// `preci -- <words>` in the folder `a`.
    fn run(&self, words: &[&str]) -> Command {
        self.run_in(&self.path("a"), words)
    }

    fn run_in(&self, dir: &Path, words: &[&str]) -> Command {
        let mut cmd = self.with_env(preci_command(), dir);
        cmd.arg("--").args(words);
        cmd
    }

    fn tool(&self, args: &[&str]) -> Command {
        let tool = fake_tool_path().to_string_lossy().into_owned();
        self.run(&[&[tool.as_str()], args].concat())
    }

    /// `pytest -q`, which preci knows, and which does what `args` say.
    fn pytest(&self, args: &[&str]) -> Command {
        let bin = self.path("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let name = format!("pytest{}", std::env::consts::EXE_SUFFIX);
        install_program(fake_tool_path(), bin.join(name));
        let mut path = vec![bin];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let mut cmd = self.run(&["pytest", "-q"]);
        cmd.env("PATH", std::env::join_paths(path).unwrap())
            .env("PRECI_FAKE_ARGS", args.join("\n"));
        cmd
    }
}

/// stderr in a file, because behind a pipe nobody knows what was written.
fn said(desk: &Desk) -> Stdio {
    std::fs::File::create(desk.path("said")).unwrap().into()
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(4, usize::from)
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < HANG, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn piped(cmd: &mut Command) -> Child {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn err(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn is_quiet(beat: &Path) -> bool {
    let read = || std::fs::read(beat).unwrap_or_default();
    let before = read();
    std::thread::sleep(Duration::from_millis(700));
    before == read()
}

/// Whoever allowed `preci run *` allowed the checks, and no command of anybody's choice.
#[test]
fn preci_run_never_takes_a_command() {
    let desk = Desk::new();
    let tool = fake_tool_path().to_string_lossy().into_owned();
    let ran = desk.text("ran");
    let command = [tool.as_str(), "--touch-file", &ran];
    for before in [
        &["run", "--"][..],
        &["run"],
        &["run", "--agent", "--"],
        &["run", "--only", "x", "--"],
    ] {
        let mut cmd = desk.with_env(preci_command(), &desk.path("a"));
        let out = cmd.args(before).args(command).output().unwrap();
        let text = err(&out);
        assert_eq!(out.status.code(), Some(1), "{before:?}: {text}");
        assert_eq!(text.lines().count(), 1, "{before:?}: {text}");
        assert!(text.contains(": preci -- "), "{before:?}: {text}");
        assert!(out.stdout.is_empty());
        assert!(!Path::new(&ran).exists(), "{before:?}: it ran");
    }
}

/// What preci suggests is pasted into the shell it was started from, and has to mean the same there.
#[test]
fn a_suggested_line_means_the_same_when_it_is_pasted() {
    let desk = Desk::new();
    let words = [
        "it's $(touch pwned) `x`",
        "a’; echo SECOND #",
        "‘‚‛“”",
        "C:\\a\\b",
        "a b",
        "$HOME",
        "~",
        "*",
        "a;b&c|d",
        "-a.b:c",
        "x,y",
        "@z",
        "#h",
    ];
    let posix = |line: &str| {
        let mut cmd = desk.with_env(sandboxed(posix_shell()), &desk.path("a"));
        cmd.args(["-c", &format!("{line}; exit $?")]);
        cmd
    };
    let power = |line: &str| {
        let mut cmd = desk.with_env(sandboxed("powershell"), &desk.path("a"));
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", line]);
        cmd
    };
    type Shell<'a> = (&'a dyn Fn(&str) -> Command, &'a str);
    let mut shells: Vec<Shell> = vec![(&posix, "")];
    if cfg!(windows) {
        shells.push((&power, "& "));
    }
    for (shell, call) in shells {
        let slashes = |p: PathBuf| p.to_string_lossy().replace('\\', "/");
        let typed = words.map(|w| {
            let mut typed = String::new();
            for c in w.chars() {
                match (call, c) {
                    // PowerShell ends a string at each of these.
                    ("& ", '\'' | '‘' | '’' | '‚' | '‛') => typed.extend([c, c]),
                    (_, '\'') => typed.push_str("'\\''"),
                    _ => typed.push(c),
                }
            }
            format!("'{typed}'")
        });
        let line = format!(
            "{call}'{}' -- no-such-program-x {}",
            slashes(preci_exe()),
            typed.join(" ")
        );
        let out = shell(&line).output().unwrap();
        let text = err(&out);
        let (_, again) = text
            .split_once("preci -- no-such-program-x ")
            .unwrap_or_else(|| panic!("{text}"));
        let line = format!(
            "{call}'{}' --echo-rest {}",
            slashes(fake_tool_path()),
            again.trim_end()
        );
        let out = shell(&line).output().unwrap();
        let got = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        let want: String = words.iter().map(|w| format!("arg: {w}\n")).collect();
        assert!(got.ends_with(&want), "{again}\n{got}\n{}", err(&out));
        assert!(!desk.path("a/pwned").exists());
    }
}

/// No quotes keep cmd from ending a string at `"`, or from reading `%NAME%`.
#[cfg(windows)]
#[test]
fn for_cmd_no_line_is_printed_that_could_do_something_else() {
    use std::os::windows::process::CommandExt;
    let desk = Desk::new();
    for (typed, word) in [
        ("\"a\\\"^&echo SECOND\"", "a\"&echo SECOND"),
        ("\"%NO_SUCH_NAME%\"", "%NO_SUCH_NAME%"),
        ("\"a b\"", ""),
    ] {
        let preci = preci_exe();
        for start in ["--", "run --"] {
            let mut cmd = desk.with_env(sandboxed("cmd"), &desk.path("a"));
            let line = format!(
                "/D /S /C \"\"{}\" {start} no-such-program-x {typed}\"",
                preci.display()
            );
            let out = cmd.raw_arg(line).output().unwrap();
            let text = err(&out);
            assert_eq!(
                text.contains("no-such-program-x \"a b\""),
                word.is_empty(),
                "{text}"
            );
            if !word.is_empty() {
                assert!(!text.contains(word), "{text}");
                assert!(text.contains("by hand"), "{text}");
            }
        }
    }
}

/// PowerShell hands `--` on to a program, so preci's own and the one of the command both arrive.
#[cfg(windows)]
#[test]
fn in_powershell_the_words_arrive_as_without_preci() {
    let desk = Desk::new();
    let run = |start: String| {
        let line = format!("{start}--echo-rest test -- --flag -- x");
        let mut cmd = desk.with_env(sandboxed("powershell"), &desk.path("a"));
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &line]);
        let out = cmd.output().unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    let tool = format!("'{}' ", fake_tool_path().display());
    let alone = run(format!("& {tool}"));
    assert!(alone.1.contains("arg: --flag"), "{alone:?}");
    let with = run(format!("& '{}' -- {tool}", preci_exe().display()));
    assert_eq!(with, alone);
}

/// In a script, what runs in the background has SIGINT ignored: Ctrl C is not for it.
#[cfg(unix)]
#[test]
fn a_signal_that_was_ignored_stays_ignored() {
    let desk = Desk::new();
    let line = format!(
        "trap '' INT; {} -- sh -c 'kill -INT $$; echo alive'",
        quoted(preci_exe())
    );
    let out = in_shell(&desk, &line).output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(said.trim(), "alive", "{}", err(&out));
}

/// All three streams lead elsewhere, but there is a terminal, and the command asks there.
#[cfg(unix)]
#[test]
fn a_command_that_asks_on_the_terminal_does_not_hang() {
    let desk = Desk::new();
    let line = format!(
        "{} -- sh -c 'read -r x < /dev/tty; echo over > {}' < /dev/null > /dev/null 2>&1",
        quoted(preci_exe()),
        desk.text("over")
    );
    let mut cmd = desk.with_env(sandboxed("python3"), &desk.path("a"));
    cmd.args(["-c", "import pty,sys; pty.spawn(sys.argv[1:])", "sh", "-c"]);
    let mut run = cmd
        .arg(&line)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !desk.path("over").exists() && started.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = run.kill();
    let _ = run.wait();
    assert!(desk.path("over").exists(), "it waits for ever");
}

// ---- nobody can tell the difference ----

/// Git Bash reports a signal in a number whose last 8 bits are 0, and the next shell keeps only these.
#[cfg(windows)]
#[test]
fn a_program_of_git_bash_that_a_signal_ended_has_failed() {
    let desk = Desk::new();
    let bash = preci_core::git::program_of_git("usr/bin/bash.exe").unwrap();
    let bash = bash.to_string_lossy().replace('\\', "/");
    let preci = preci_exe().to_string_lossy().replace('\\', "/");
    for (signal, code) in [("KILL", 137), ("SEGV", 139), ("TERM", 143), ("ABRT", 134)] {
        std::fs::write(desk.path("a/t.sh"), format!("kill -{signal} $$\n")).unwrap();
        let out = desk.run(&[&bash, "t.sh"]).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{signal}: {}", err(&out));
        let line = format!("'{preci}' -- '{bash}' t.sh && echo PASSED; echo $?");
        let mut shell = desk.with_env(sandboxed(&bash), &desk.path("a"));
        let out = shell.args(["-c", &line]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert_eq!(said.trim(), code.to_string(), "{signal}");
    }
    let out = desk.run(&["cmd", "/c", "exit 65536"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", err(&out));
    // A check is judged by the same code.
    let repo = fixture("empty");
    repo.write("t.sh", "kill -SEGV $$\n");
    repo.write(
        ".preci.yml",
        "version: 1\nchecks:\n  t: { run: [bash, t.sh] }\n",
    );
    let mut run = desk.with_env(preci_command(), repo.dir.path());
    let out = run.args(["run", "--json"]).output().unwrap();
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    let check = &said["checks"][0];
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert_eq!(check["status"], "failed", "{said}");
    assert_eq!(check["exit_code"], 139, "{said}");
}

#[test]
fn output_and_exit_code_are_those_of_the_command() {
    let desk = Desk::new();
    let args = [
        "--stdout-lines",
        "3",
        "--bytes",
        "70000",
        "--say",
        "MemoryError: out of memory",
        "--stderr-lines",
        "2",
        "--echo-args",
        "--print-env",
        "git_dir",
        "--exit",
    ];
    for code in ["0", "1", "3", "137"] {
        let args = [&args[..], &[code]].concat();
        let mut alone = sandboxed(fake_tool_path());
        alone.args(&args).env("GIT_DIR", "x").stdin(Stdio::null());
        let alone = alone.output().unwrap();
        let out = desk.tool(&args).env("GIT_DIR", "x").output().unwrap();
        assert_eq!(out.status.code(), alone.status.code());
        assert_eq!(out.status.code().unwrap().to_string(), code);
        assert!(out.stdout == alone.stdout, "stdout differs");
        assert_eq!(err(&out), err(&alone));
    }
}

#[test]
fn stdin_goes_through_and_output_comes_at_once() {
    let desk = Desk::new();
    let mut run = piped(
        desk.tool(&["--echo-stdin", "--exit", "5"])
            .stdin(Stdio::piped()),
    );
    let sent: Vec<u8> = (0..200_000u32).map(|i| (i % 253) as u8).collect();
    let mut stdin = run.stdin.take().unwrap();
    let copy = sent.clone();
    let writer = std::thread::spawn(move || stdin.write_all(&copy).unwrap());
    let out = run.wait_with_output().unwrap();
    writer.join().unwrap();
    assert_eq!((out.status.code(), err(&out)), (Some(5), String::new()));
    assert!(out.stdout == sent, "{} bytes", out.stdout.len());

    let go = desk.text("go");
    let args = ["--stdout-lines", "1", "--wait-for-file", &go];
    let mut run = piped(&mut desk.tool(&args));
    let mut first = [0; 13];
    std::io::Read::read_exact(run.stdout.as_mut().unwrap(), &mut first).unwrap();
    assert_eq!(&first, b"stdout line 0");
    std::fs::write(&go, "").unwrap();
    assert!(run.wait().unwrap().success());
}

#[test]
fn a_program_that_is_not_there_is_no_failed_test() {
    let desk = Desk::new();
    let out = desk.run(&["no-such-program-x", "test"]).output().unwrap();
    assert_eq!(out.status.code(), Some(127));
    let text = err(&out);
    assert!(text.contains("is not installed"), "{text}");
    assert!(
        text.trim_end().ends_with("preci -- no-such-program-x test"),
        "{text}"
    );
}

/// What a shell finds and Windows itself doesn't: `npm` is `npm.cmd`, and `./gradlew` a script.
#[test]
fn scripts_start_as_they_do_in_a_shell() {
    let desk = Desk::new();
    let script = desk.path("a").join("tool.sh");
    write_program(
        &script,
        "#!/bin/sh\nfor a in \"$@\"; do echo \"[$a]\"; done\nexit 7\n",
    );
    std::fs::write(desk.path("a").join("x1.txt"), "").unwrap();
    let args = [
        "./tool.sh",
        "a b",
        "",
        "x*.txt",
        "say \"hi\"",
        "back\\slash\\",
        "$HOME",
    ];
    let out = desk.run(&args).output().unwrap();
    assert_eq!(out.status.code(), Some(7), "{}", err(&out));
    let expected: String = args[1..].iter().map(|a| format!("[{a}]\n")).collect();
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);

    #[cfg(windows)]
    {
        std::fs::write(
            desk.path("b").join("mytool.cmd"),
            "@echo got %1\r\n@exit /b 4\r\n",
        )
        .unwrap();
        let mut path = vec![desk.path("b")];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let path = std::env::join_paths(path).unwrap();
        let out = desk
            .run(&["mytool", "one"])
            .env("PATH", path)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(4), "{}", err(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "got one");
    }
}

#[cfg(unix)]
#[test]
fn signals_reach_the_command_and_show_in_the_exit_code() {
    let desk = Desk::new();
    for signal in [9, 11, 15] {
        let out = desk
            .tool(&["--die-by", &signal.to_string()])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(128 + signal), "{}", err(&out));
        assert_eq!(err(&out), "");
    }
    // Ctrl C and `kill` reach only preci. The command decides what to do with them.
    let up = desk.text("up");
    let script = format!("trap 'echo bye; exit 9' TERM; : > '{up}'; while :; do sleep 0.1; done");
    let run = piped(&mut desk.run(&["sh", "-c", &script]));
    until("the command runs", || Path::new(&up).exists());
    let id = run.id().to_string();
    assert!(Command::new("kill").arg(&id).status().unwrap().success());
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(9), "{}", err(&out));
    assert_eq!(out.stdout, b"bye\n");
}

// ---- memory ----

/// Takes 150 MB, says so, and would go on for 25 seconds.
fn greedy(desk: &Desk) -> Vec<String> {
    let args = [
        "--append-to",
        &desk.text("starts"),
        "--allocate-mb",
        "150",
        "--touch-file",
        &desk.text("up"),
        "--sleep-ms",
        "25000",
    ];
    args.iter().map(|a| (*a).to_string()).collect()
}

#[test]
fn too_much_is_stopped_with_three_lines_and_an_unknown_command_never_runs_twice() {
    let desk = Desk::new();
    // Room for both of them, also when the first one is planned with every core of this computer.
    desk.computer(10_000, 100_000);
    let args = greedy(&desk);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let big = piped(&mut desk.tool(&args));
    let go = desk.text("go");
    let small = piped(&mut desk.tool(&[
        "--touch-file",
        &desk.text("small"),
        "--wait-for-file",
        &go,
        "--stdout-lines",
        "1",
    ]));
    until("both run", || {
        desk.path("up").exists() && desk.path("small").exists()
    });
    desk.computer(10_000, 40);
    let out = big.wait_with_output().unwrap();
    let text = err(&out);
    assert_eq!(out.status.code(), Some(3), "{text}");
    assert!(out.stdout.is_empty(), "preci adds nothing to stdout");
    // Before that it can have said that it waits, or that it gets fewer workers.
    let about = text.lines().skip_while(|l| !l.contains("not enough"));
    let lines: Vec<&str> = about.collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(lines[0].contains("not enough memory"), "{text}");
    assert!(lines[0].contains("not a failure of the code"), "{text}");
    assert!(
        lines[1].contains("Most of the memory was used by "),
        "{text}"
    );
    assert!(lines[2].contains("may have changed something"), "{text}");
    assert!(lines[2].contains(": preci -- "), "{text}");
    assert_eq!(desk.read("starts").lines().count(), 1, "it ran twice");
    // The other one is small, and never noticed.
    std::fs::write(&go, "").unwrap();
    let out = small.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    assert!(!err(&out).contains("not enough"), "{}", err(&out));
}

#[test]
fn a_known_command_runs_again_with_fewer_workers_and_passes() {
    let desk = Desk::new();
    desk.computer(2_000, 100_000);
    // Up to 200 MB with all workers, and at most 50 with a quarter of them. preci stops nothing below
    // 64. A single worker must stay below that too, on a computer with only three.
    let each = (200 / cores()).clamp(1, 50).to_string();
    let mut run = desk
        .pytest(&[
            "--append-to",
            &desk.text("starts"),
            "--allocate-mb-per-worker",
            &each,
            "--touch-file",
            &desk.text("up"),
            "--sleep-ms",
            "9000",
        ])
        .stdout(Stdio::null())
        .stderr(said(&desk))
        .spawn()
        .unwrap();
    until("it has its memory", || desk.path("up").exists());
    desk.computer(2_000, 40);
    let status = run.wait().unwrap();
    let text = desk.read("said");
    assert_eq!(status.code(), Some(0), "{text}");
    assert_eq!(desk.read("starts").lines().count(), 2, "{text}");
    assert!(text.contains("It runs once more"), "{text}");
    let last = text.lines().last().unwrap().split("at most ").nth(1);
    let workers = last.and_then(|l| l.split(' ').next()?.parse::<usize>().ok());
    let workers = workers.unwrap_or_else(|| panic!("no limit: {text}"));
    assert!((1..=(cores() / 4).max(1)).contains(&workers), "{text}");
}

#[test]
fn a_known_command_that_never_fits_has_no_result() {
    let desk = Desk::new();
    desk.computer(2_000, 100_000);
    let args = greedy(&desk);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut run = desk
        .pytest(&args)
        .stdout(Stdio::null())
        .stderr(said(&desk))
        .spawn()
        .unwrap();
    until("it has its memory", || desk.path("up").exists());
    desk.computer(2_000, 40);
    let status = run.wait().unwrap();
    let text = desk.read("said");
    assert_eq!(status.code(), Some(3), "{text}");
    assert_eq!(desk.read("starts").lines().count(), 2, "{text}");
    assert!(
        text.trim_end().ends_with("then run: preci -- pytest -q"),
        "{text}"
    );
}

#[test]
fn an_ordinary_failure_stays_one_with_a_hint_when_memory_was_low() {
    let desk = Desk::new();
    desk.computer(2_000, 200);
    let args = [
        "--append-to",
        &desk.text("starts"),
        "--say",
        "MemoryError",
        "--sleep-ms",
        "600",
        "--exit",
        "1",
    ];
    let out = desk.pytest(&args).output().unwrap();
    let text = err(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert_eq!(desk.read("starts").lines().count(), 1, "{text}");
    assert!(
        text.contains("200 MB of memory was left while this ran"),
        "{text}"
    );
    assert!(!text.contains("not a failure"), "{text}");
}

#[test]
fn commands_in_different_folders_and_repos_share_one_budget() {
    let desk = Desk::new();
    let repo = fixture("empty");
    // Room for one of them, as in `six_runs_in_six_worktrees_share_one_budget`.
    desk.computer(8_000, 1_064);
    std::fs::create_dir_all(desk.path("count")).unwrap();
    let tool = fake_tool_path().to_string_lossy().into_owned();
    let count = desk.text("count");
    let words = [
        tool.as_str(),
        "--count-in",
        &count,
        "--allocate-mb",
        "60",
        "--sleep-ms",
        "900",
    ];
    let folders = [
        desk.path("a"),
        desk.path("b"),
        repo.dir.path().to_path_buf(),
    ];
    let runs: Vec<Child> = folders
        .iter()
        .map(|dir| piped(&mut desk.run_in(dir, &words)))
        .collect();
    let mut said = String::new();
    for run in runs {
        let out = run.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", err(&out));
        said.push_str(&err(&out));
    }
    assert_eq!(
        desk.read("count/most").trim(),
        "1",
        "so many ran at the same time"
    );
    assert!(
        said.contains("preci: waiting for memory, number 1 in line, after `"),
        "{said}"
    );
}

#[test]
fn a_wait_that_is_too_long_has_no_result_either() {
    let desk = Desk::new();
    desk.computer(8_000, 880);
    let up = desk.text("up");
    let mut first = piped(&mut desk.tool(&["--touch-file", &up, "--sleep-ms", "60000"]));
    until("the first one runs", || Path::new(&up).exists());
    let out = desk
        .tool(&["--exit", "0"])
        .env("PRECI_TEST_WAIT_MS", "1500")
        .output()
        .unwrap();
    let text = err(&out);
    assert_eq!(out.status.code(), Some(3), "{text}");
    assert!(text.contains("did not start"), "{text}");
    first.kill().unwrap();
    first.wait().unwrap();
}

#[test]
fn preci_inside_preci_does_not_wait_for_itself() {
    let desk = Desk::new();
    desk.computer(8_000, 880);
    let (preci, tool) = (preci_exe(), fake_tool_path());
    let words = [
        &preci.to_string_lossy(),
        "--",
        &tool.to_string_lossy(),
        "--stdout-lines",
        "1",
    ];
    let out = desk
        .run(&words)
        .env("PRECI_TEST_WAIT_MS", "3000")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    assert!(!err(&out).contains("waiting"), "{}", err(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "stdout line 0");
}

// ---- a second try only when it means the same ----

/// `pytest` that does `own`, and that is stopped for memory once. Its exit code, what is in the file
/// `said`, and how often it was started.
fn short_of_memory(
    desk: &Desk,
    own: &[&str],
    [stdin, stdout, stderr]: [Stdio; 3],
) -> (Option<i32>, String, usize) {
    desk.computer(2_000, 100_000);
    let each = (200 / cores()).clamp(1, 50).to_string();
    let (starts, up) = (desk.text("starts"), desk.text("up"));
    let args = [
        "--append-to",
        &starts,
        "--allocate-mb-per-worker",
        &each,
        "--touch-file",
        &up,
        "--sleep-ms",
        "7000",
    ];
    let mut cmd = desk.pytest(&[&args, own].concat());
    cmd.stdin(stdin).stdout(stdout).stderr(stderr);
    let mut run = cmd.spawn().unwrap();
    // It has read this before the memory runs out.
    if let Some(mut pipe) = run.stdin.take() {
        pipe.write_all(b"bad code").unwrap();
    }
    until("it has its memory", || desk.path("up").exists());
    desk.computer(2_000, 40);
    let out = run.wait_with_output().unwrap();
    let count = desk.read("starts").lines().count();
    let text = format!("{}{}", desk.read("said"), err(&out));
    (out.status.code(), text, count)
}

/// The first try has read what was piped in. A second one would see an empty input, and pass.
#[test]
fn piped_input_allows_no_second_try() {
    let desk = Desk::new();
    let streams = [Stdio::piped(), Stdio::null(), said(&desk)];
    let (code, text, starts) = short_of_memory(&desk, &["--echo-stdin"], streams);
    assert_eq!((code, starts), (Some(3), 1), "{text}");
    assert!(text.contains("not run again"), "{text}");
    assert!(text.trim_end().ends_with("preci -- pytest -q"), "{text}");

    let desk = Desk::new();
    std::fs::write(desk.path("input"), "bad code").unwrap();
    let file = std::fs::File::open(desk.path("input")).unwrap();
    let streams = [file.into(), Stdio::null(), said(&desk)];
    let (code, text, starts) = short_of_memory(&desk, &["--echo-stdin"], streams);
    assert_eq!((code, starts), (Some(3), 1), "{text}");
}

/// A report with the output of both tries is broken, so it must not come with a pass.
#[test]
fn output_of_a_stopped_try_never_becomes_part_of_a_pass() {
    let says = ["--stdout-lines", "1"];
    let desk = Desk::new();
    let streams = [Stdio::null(), Stdio::piped(), said(&desk)];
    let (code, text, starts) = short_of_memory(&desk, &says, streams);
    assert_eq!((code, starts), (Some(3), 1), "{text}");

    let desk = Desk::new();
    let file = std::fs::File::create(desk.path("report")).unwrap();
    let streams = [Stdio::null(), file.into(), said(&desk)];
    let (code, text, starts) = short_of_memory(&desk, &says, streams);
    assert_eq!((code, starts), (Some(3), 1), "{text}");
    assert_eq!(desk.read("report").matches("stdout line 0").count(), 1);

    // Nothing is in the file yet, so the second try makes a whole one.
    let desk = Desk::new();
    let file = std::fs::File::create(desk.path("report")).unwrap();
    let streams = [Stdio::null(), file.into(), said(&desk)];
    let (code, text, starts) = short_of_memory(&desk, &[], streams);
    assert_eq!((code, starts), (Some(0), 2), "{text}");
}

/// Some tools write their report to stderr.
#[test]
fn stderr_of_a_stopped_try_never_becomes_part_of_a_pass() {
    let desk = Desk::new();
    let streams = [Stdio::null(), Stdio::null(), Stdio::piped()];
    let (code, text, starts) = short_of_memory(&desk, &[], streams);
    assert_eq!((code, starts), (Some(3), 1), "{text}");
    assert!(text.contains("not run again"), "{text}");

    let desk = Desk::new();
    let streams = [Stdio::null(), Stdio::null(), said(&desk)];
    let (code, text, starts) = short_of_memory(&desk, &["--stderr-lines", "1"], streams);
    assert_eq!((code, starts), (Some(3), 1), "{text}");
    assert_eq!(text.matches("stderr line 0").count(), 1, "{text}");
}

/// After a stop the next run of the command gets fewer workers, since there was no second try.
#[test]
fn the_next_run_after_a_stop_gets_fewer_workers() {
    let desk = Desk::new();
    let streams = [Stdio::piped(), Stdio::null(), said(&desk)];
    let (code, text, _) = short_of_memory(&desk, &[], streams);
    assert_eq!(code, Some(3), "{text}");
    desk.computer(16_000, 12_000);
    let out = desk
        .pytest(&["--print-env", "GOMAXPROCS"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let workers = format!("GOMAXPROCS={}", (cores() / 4).max(1));
    assert_eq!(said.trim(), workers);
}

// ---- commands that need each other ----

/// `text` in the shell of this system.
fn in_shell(desk: &Desk, text: &str) -> Command {
    #[cfg(windows)]
    let cmd = {
        use std::os::windows::process::CommandExt;
        let mut cmd = sandboxed("cmd");
        cmd.raw_arg(format!("/D /S /C \"{text}\""));
        cmd
    };
    #[cfg(unix)]
    let cmd = {
        let mut cmd = sandboxed("sh");
        cmd.args(["-c", text]);
        cmd
    };
    desk.with_env(cmd, &desk.path("a"))
}

/// On Windows the one of git, and not the one in its `bin`, which only starts this one.
fn posix_shell() -> PathBuf {
    #[cfg(windows)]
    return preci_core::git::program_of_git("usr/bin/bash.exe").unwrap();
    #[cfg(unix)]
    "sh".into()
}

fn quoted(path: impl AsRef<Path>) -> String {
    format!("\"{}\"", path.as_ref().display())
}

/// Each waits for the other: the second for the output of the first, and the first for the room of
/// the second, or the second for that of the first, which can't write any more.
#[test]
fn two_runs_in_a_pipe_do_not_wait_for_each_other() {
    let desk = Desk::new();
    // Room for one.
    desk.computer(8_000, 880);
    let (preci, tool) = (quoted(preci_exe()), quoted(fake_tool_path()));
    let started = Instant::now();
    // More than a pipe holds.
    let first = format!("{preci} -- {tool} --stdout-lines 3 --bytes 300000");
    let line = format!("{first} | {preci} -- {tool} --echo-stdin --exit 4");
    let mut cmd = in_shell(&desk, &line);
    let out = cmd.env("PRECI_TEST_WAIT_MS", "90000").output().unwrap();
    assert_eq!(out.status.code(), Some(4), "{}", err(&out));
    assert!(
        out.stdout.len() >= 300_000,
        "{} {}",
        out.stdout.len(),
        err(&out)
    );
    assert!(started.elapsed() < Duration::from_secs(60), "{}", err(&out));
}

/// Two that only share an output are no pipeline, and keep to the budget.
#[test]
fn two_runs_beside_each_other_still_share_the_budget() {
    let desk = Desk::new();
    desk.computer(8_000, 1_064);
    std::fs::create_dir_all(desk.path("count")).unwrap();
    let count = quoted(desk.path("count"));
    let count = count.replace('\\', "/");
    let one = format!(
        "{} -- {} --count-in {count} --sleep-ms 900",
        quoted(preci_exe()).replace('\\', "/"),
        quoted(fake_tool_path()).replace('\\', "/")
    );
    let out = desk
        .with_env(sandboxed(posix_shell()), &desk.path("a"))
        .args(["-c", &format!("{one} & {one}; wait")])
        .output()
        .unwrap();
    assert_eq!(desk.read("count/most").trim(), "1", "{}", err(&out));
}

/// Tests that need a server must not wait for the server to end.
#[test]
fn a_dev_server_holds_nobody_up() {
    let desk = Desk::new();
    desk.computer(8_000, 880);
    let bin = desk.path("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let name = format!("nodemon{}", std::env::consts::EXE_SUFFIX);
    install_program(fake_tool_path(), bin.join(name));
    let up = desk.text("up");
    let mut server = desk.run(&["nodemon", "server.js"]);
    let args = ["--touch-file", &up, "--sleep-ms", "60000"].join("\n");
    let mut path = vec![bin];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    server
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("PRECI_FAKE_ARGS", args);
    let mut server = piped(&mut server);
    until("the server runs", || Path::new(&up).exists());
    let out = desk
        .tool(&["--exit", "0"])
        .env("PRECI_TEST_WAIT_MS", "4000")
        .output()
        .unwrap();
    server.kill().unwrap();
    server.wait().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    assert!(!err(&out).contains("waiting"), "{}", err(&out));
}

/// preci can't know that `my-server` goes on for ever, but it can say what to do.
#[test]
fn behind_an_unknown_command_the_line_says_what_to_do_at_once() {
    let desk = Desk::new();
    desk.computer(8_000, 880);
    let up = desk.text("up");
    let mut first = piped(&mut desk.tool(&["--touch-file", &up, "--sleep-ms", "60000"]));
    until("the first one runs", || Path::new(&up).exists());
    let mut second = desk.tool(&["--exit", "0"]);
    let out = second.env("PRECI_TEST_WAIT_MS", "1500").output().unwrap();
    first.kill().unwrap();
    first.wait().unwrap();
    let text = err(&out);
    let line = text.lines().find(|l| l.contains("waiting")).expect(&text);
    assert!(line.contains("If that is a server"), "{text}");
    assert!(line.contains("without preci"), "{text}");
}

/// sccache, Gradle and MSBuild leave a server behind on purpose.
#[test]
fn a_server_that_the_command_left_behind_lives_on() {
    let desk = Desk::new();
    let beat = desk.path("beat");
    // The tool itself ends, and what it started goes on for some seconds.
    let args = ["--leave-beating", &desk.text("beat"), "--exit", "0"];
    let out = desk
        .tool(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(out.success());
    until("it beats", || beat.exists());
    assert!(!is_quiet(&beat), "preci ended it");
}

// ---- whoever waited is gone ----

#[test]
fn a_killed_agent_leaves_nothing_behind() {
    let desk = Desk::new();
    let beat = desk.path("beat");
    let args = ["--beat", &desk.text("beat"), "--sleep-ms", "60000"];
    let mut run = piped(&mut desk.tool(&args));
    until("the command runs", || beat.exists());
    run.kill().unwrap();
    run.wait().unwrap();
    until("the command has ended", || is_quiet(&beat));

    // Only the shell in between is killed, and preci with it lives on for a moment.
    std::fs::remove_file(&beat).unwrap();
    let line = |quote: &str| {
        let words = [preci_exe(), fake_tool_path(), beat.clone()];
        let [preci, tool, beat] = words.map(|w| format!("{quote}{}{quote}", w.display()));
        format!("{preci} -- {tool} --beat {beat} --sleep-ms 60000")
    };
    #[cfg(windows)]
    let mut shell = {
        use std::os::windows::process::CommandExt;
        let mut cmd = sandboxed("cmd");
        cmd.raw_arg(format!("/D /S /C \"{} & echo done\"", line("\"")));
        cmd
    };
    #[cfg(unix)]
    let mut shell = {
        let mut cmd = sandboxed("sh");
        cmd.args(["-c", &format!("{}; echo done", line("'"))]);
        cmd
    };
    shell = desk.with_env(shell, &desk.path("a"));
    let mut shell = shell
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("the command runs", || beat.exists());
    shell.kill().unwrap();
    shell.wait().unwrap();
    until("the command has ended", || is_quiet(&beat));
}

/// A background command that is stopped with its shell says so, and has no result.
#[test]
fn an_abandoned_command_says_so_and_has_no_result() {
    let desk = Desk::new();
    let beat = desk.path("beat");
    let said = desk.path("said");
    let preci = quoted(preci_exe());
    let line = format!(
        "{preci} -- {} --beat {} --sleep-ms 60000",
        quoted(fake_tool_path()),
        quoted(&beat)
    );
    // What comes last keeps this shell from being replaced by preci, as the `sh` of macOS does.
    let line = format!("{line} {} echo over", if cfg!(windows) { "&" } else { ";" });
    let mut cmd = in_shell(&desk, &line);
    cmd.stdout(Stdio::null());
    cmd.stderr(std::fs::File::create(&said).unwrap());
    let mut shell = cmd.spawn().unwrap();
    until("the command runs", || beat.exists());
    shell.kill().unwrap();
    shell.wait().unwrap();
    until("preci has said it", || {
        desk.read("said").contains("stopped")
    });
    let text = desk.read("said");
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("no result"), "{text}");
    assert!(text.contains(" preci -- "), "{text}");
    until("the command has ended", || is_quiet(&beat));
}

/// The shell that started it lives on and sees the exit code. Only the one above that is killed.
#[test]
fn an_abandoned_command_ends_with_3() {
    let desk = Desk::new();
    // Not Git Bash: Windows doesn't know who started what there.
    let (name, code) = match cfg!(windows) {
        true => ("inner.cmd", "%ERRORLEVEL%"),
        false => ("inner", "$?"),
    };
    let inner = format!(
        "{} -- {} --beat {} --sleep-ms 60000\necho {code} > {}\n",
        quoted(preci_exe()),
        quoted(fake_tool_path()),
        quoted(desk.path("beat")),
        quoted(desk.path("code"))
    );
    std::fs::write(desk.path(name), inner).unwrap();
    let shell = if cfg!(windows) { "cmd /D /C" } else { "sh" };
    // What comes last keeps this shell from being replaced by the inner one.
    let line = format!("{shell} {} & echo over", quoted(desk.path(name)));
    let line = if cfg!(windows) {
        line
    } else {
        line.replace(" & ", "; ")
    };
    let mut cmd = in_shell(&desk, &line);
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let mut shell = cmd.spawn().unwrap();
    until("the command runs", || desk.path("beat").exists());
    shell.kill().unwrap();
    shell.wait().unwrap();
    until("the inner shell has the code", || {
        !desk.read("code").trim().is_empty()
    });
    assert_eq!(desk.read("code").trim(), "3");
}

/// `nohup` says that the command is to go on without whoever started it.
#[test]
fn with_nohup_it_lives_on() {
    let desk = Desk::new();
    let beat = desk.path("beat");
    let bash = posix_shell();
    let path = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let line = format!(
        "/usr/bin/nohup '{}' -- '{}' --beat '{}' --sleep-ms 9000 > /dev/null 2>&1 & read -r wait",
        path(&preci_exe()),
        path(&fake_tool_path()),
        path(&beat)
    );
    let mut cmd = desk.with_env(sandboxed(bash), &desk.path("a"));
    cmd.args(["-c", &line])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut shell = cmd.spawn().unwrap();
    until("the command runs", || beat.exists());
    shell.kill().unwrap();
    shell.wait().unwrap();
    std::thread::sleep(Duration::from_secs(4));
    assert!(!is_quiet(&beat), "it was stopped");
}

/// Agents start preci without a console. Windows would then open a window for the command.
#[cfg(windows)]
#[test]
fn no_console_window_opens() {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x8;
    let look = "Add-Type -Name W -Namespace P -MemberDefinition '[DllImport(\"kernel32\")] public static extern System.IntPtr GetConsoleWindow(); [DllImport(\"user32\")] public static extern bool IsWindowVisible(System.IntPtr w);'; 'visible: ' + [P.W]::IsWindowVisible([P.W]::GetConsoleWindow())";
    let desk = Desk::new();
    let file = desk.path("look.ps1");
    std::fs::write(&file, look).unwrap();
    let file = file.to_string_lossy();
    let args = [
        "powershell",
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        &file,
    ];
    let mut cmd = desk.run(&args);
    let out = cmd.creation_flags(DETACHED_PROCESS).output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(said.trim(), "visible: False", "{}", err(&out));
}

// ---- it is no run of the checks ----

#[test]
fn it_never_counts_as_a_run_of_the_checks() {
    let desk = Desk::new();
    let repo = fixture("empty");
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    repo.write(
        ".preci.yml",
        &format!("version: 1\nchecks:\n  test:\n    run: [\"{tool}\", \"--exit\", \"0\"]\n    kind: test\n"),
    );
    for args in [&["add", "-A"][..], &["commit", "-q", "-m", "x"]] {
        let mut git = sandboxed("git");
        git.arg("-C").arg(repo.dir.path());
        git.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
        assert!(git.args(args).status().unwrap().success());
    }
    let dir = repo.dir.path();
    let out = desk.run_in(dir, &[&tool, "--exit", "0"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    assert!(
        !repo.repo.common_dir.join("preci").exists(),
        "it left a record"
    );
    let json = |args: &[&str]| -> Value {
        let mut cmd = desk.with_env(preci_command(), dir);
        let out = cmd.args(args).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", err(&out)))
    };
    assert!(json(&["status", "--json"])["last_run"].is_null());
    assert_eq!(json(&["run", "--json"])["checks"][0]["status"], "passed");
}
