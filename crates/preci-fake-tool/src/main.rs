//! A scriptable stand-in for real tools, so runner and digest tests behave the same on every OS
//! without toolchains installed. Options run in this order: write file, stdout file, stdout
//! lines, echo args, stderr lines, noise bytes, spawn child, touch file, wait for file, sleep,
//! exit.
//!
//! ```text
//! --exit N                  exit with code N (default 0)
//! --stdout-file F           copy file F to stdout
//! --stdout-lines N          print N lines `stdout line i`
//! --stderr-lines N          print N lines `stderr line i` to stderr
//! --sleep-ms N              sleep N milliseconds before exiting
//! --spawn-child-sleep-ms N  spawn a grandchild (this same binary) that sleeps N ms
//! --pid-file PATH           with --spawn-child-sleep-ms: write the grandchild's PID to PATH
//! --child-away HOW          the grandchild leaves the process group: `group` (one of its own, as
//!                           pnpm does for a script), `session` (setsid), or `orphan` (setsid, and
//!                           its parent ends at once). Its PID is added to --pid-file as a line
//! --child-clean             with --child-away: the grandchild gets no `PRECI_TREE`
//! --linger-ms N             with `orphan`: the process between lives that long first
//! --child-headless          with --child-away: the grandchild gets `--headless`
//! --headless                nothing
//! --write-file PATH --from F  copy file F to PATH
//! --bytes N                 emit N bytes of noise (includes invalid UTF-8) on stdout
//! --echo-args               print each argument on its own line (`arg: ...`) to stdout
//! --echo-rest ARGS          the same, and nothing behind it is an option
//! --touch-file PATH         create PATH (empty) once started: a "I am running" signal
//! --wait-for-file PATH      block until PATH exists. Lets a test hold a check open, or make
//!                           two checks wait for each other, without guessing durations
//! --allocate-mb N           take N MB of memory and write to all of it, then go on
//! --allocate-mb-per-worker N  the same for each worker that GOMAXPROCS allows (or each core)
//! --child-allocate-mb N     start a grandchild that takes N MB and holds them for 1.2 seconds
//! --print-env NAME          print `NAME=value`. NAME may be in lower case, because preci sees a
//!                           name in the command as a choice of the user
//! --say TEXT                print TEXT to stderr
//! --append-to PATH          add a line to PATH once started
//! --only-first PATH         --say and --exit count only while PATH is not there; it is made then
//! --count-in DIR            while running, count the tools that do the same in DIR, and keep the
//!                           highest number in DIR/most
//! --beat PATH               with --sleep-ms: add a byte to PATH every 50 ms
//! --spin                    with --wait-for-file: keep a processor busy meanwhile
//! --work N                  N million steps of arithmetic: time on a processor, not on the clock
//! --workers N               with --work: start N copies of this tool that each do all of it
//! --like-jest               under a folder called `.git`: say that no tests were found and exit 0
//! --wait-cap-ms N           give up waiting after N ms and exit 97 (default 60000)
//! --leave-beating P        leave a process behind that writes to file P for 8 seconds
//! --echo-stdin              copy stdin to stdout, byte for byte, until it ends
//! --die-by N                end by signal N (Unix)
//!
//! --upload-pack-head NAME REPO  be `git upload-pack REPO`, but say that HEAD is a symref to
//!                               NAME. Only for protocol version 2, git's default.
//! ```
//!
//! With `PRECI_FAKE_ARGS` in the environment, one option a line, the options come from there and the
//! real arguments are not read. So a copy of this tool can stand in for `pytest -q`.

use std::fs;
use std::io::{Read, Write};
use std::process::{Command, Stdio, exit};
use std::thread::sleep;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Opts {
    exit: i32,
    stdout_file: Option<String>,
    stdout_lines: usize,
    stderr_lines: usize,
    sleep_ms: u64,
    child_sleep_ms: Option<u64>,
    pid_file: Option<String>,
    child_away: Option<String>,
    child_clean: bool,
    child_headless: bool,
    linger_ms: u64,
    write_file: Option<String>,
    from: Option<String>,
    bytes: usize,
    echo_args: bool,
    touch_file: Option<String>,
    wait_for_file: Option<String>,
    wait_cap_ms: u64,
    like_jest: bool,
    allocate_mb: usize,
    allocate_mb_per_worker: usize,
    child_allocate_mb: Option<usize>,
    print_env: Option<String>,
    say: Option<String>,
    only_first: Option<String>,
    append_to: Option<String>,
    count_in: Option<String>,
    beat: Option<String>,
    spin: bool,
    echo_stdin: bool,
    leave_beating: Option<String>,
    die_by: Option<u32>,
    work: u64,
    workers: usize,
}

fn append(path: &str, text: &str) {
    let file = fs::OpenOptions::new().create(true).append(true).open(path);
    file.and_then(|mut f| f.write_all(text.as_bytes()))
        .unwrap_or_else(|e| die(&format!("write {path}: {e}")));
}

/// A process between this one and the sleeper, which ends after `linger_ms`.
fn orphan(exe: &std::path::Path, ms: u64, pid_file: Option<&str>, clean: bool, linger_ms: u64) {
    let mut cmd = Command::new(exe);
    cmd.args(["--sleep-ms", &linger_ms.to_string()]);
    if clean {
        cmd.arg("--child-clean");
    }
    cmd.args(["--spawn-child-sleep-ms", &ms.to_string()])
        .args(["--child-away", "session"])
        .env_remove("PRECI_FAKE_ARGS");
    if let Some(p) = pid_file {
        cmd.args(["--pid-file", p]);
    }
    if !cmd.status().is_ok_and(|s| s.success()) {
        die("the process between did not end well");
    }
}

/// Leave the group of this process. A session is made by the child itself, see `--setsid`.
fn away(cmd: &mut Command, how: &str) {
    match how {
        "group" => {
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(cmd, 0);
            // CREATE_NEW_PROCESS_GROUP
            #[cfg(windows)]
            std::os::windows::process::CommandExt::creation_flags(cmd, 0x200);
        }
        "session" => {
            cmd.arg("--setsid");
            // DETACHED_PROCESS
            #[cfg(windows)]
            std::os::windows::process::CommandExt::creation_flags(cmd, 0x8);
        }
        other => die(&format!("unknown --child-away `{other}`")),
    }
}

fn setsid() {
    #[cfg(unix)]
    if let Err(e) = rustix::process::setsid() {
        die(&format!("setsid: {e}"));
    }
}

/// A file for as long as this tool runs.
struct Counted(std::path::PathBuf);

impl Counted {
    fn new(dir: &str) -> Counted {
        let dir = std::path::Path::new(dir);
        let me = dir.join(format!("{}.now", std::process::id()));
        fs::write(&me, "").unwrap_or_else(|e| die(&format!("write {}: {e}", me.display())));
        let now = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|f| f.path().extension().is_some_and(|e| e == "now"))
            .count();
        let most = dir.join("most");
        let before = fs::read_to_string(&most)
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        if now > before {
            let _ = fs::write(&most, now.to_string());
        }
        Counted(me)
    }
}

/// Memory that is really used: every page is written. Fails as any Rust program does.
fn allocate(mb: usize) -> Vec<Vec<u8>> {
    // In steps, as tools grow, so that a watcher can see it coming.
    (0..mb.div_ceil(8))
        .map(|i| {
            sleep(Duration::from_millis(2));
            vec![(i % 251) as u8 + 1; 8 << 20]
        })
        .collect()
}

fn work(million_steps: u64) {
    let mut n = 1u64;
    for i in 0..million_steps * 1_000_000 {
        n = std::hint::black_box(n ^ i);
    }
}

/// The shell takes the place of this process. Rust has a handler of its own for signal 11, and a
/// signal that was only sent doesn't end a program that has one.
#[cfg(unix)]
fn end_by(signal: u32) {
    use std::os::unix::process::CommandExt;
    let script = format!("kill -{signal} $$; sleep 10");
    let e = Command::new("sh").args(["-c", &script]).exec();
    die(&format!("start sh: {e}"));
}

#[cfg(not(unix))]
fn end_by(_signal: u32) {
    die("--die-by works on Unix only");
}

fn die(msg: &str) -> ! {
    eprintln!("preci-fake-tool: {msg}");
    exit(64);
}

fn parse(args: &[String]) -> Opts {
    let mut o = Opts {
        wait_cap_ms: 60_000,
        ..Opts::default()
    };
    let mut it = args.iter();
    fn num<T: std::str::FromStr>(flag: &str, v: Option<&String>) -> T {
        v.and_then(|s| s.parse().ok())
            .unwrap_or_else(|| die(&format!("{flag} needs a number")))
    }
    fn text(flag: &str, v: Option<&String>) -> String {
        v.cloned()
            .unwrap_or_else(|| die(&format!("{flag} needs a value")))
    }
    while let Some(a) = it.next() {
        match a.as_str() {
            "--exit" => o.exit = num("--exit", it.next()),
            "--stdout-file" => o.stdout_file = Some(text(a, it.next())),
            "--stdout-lines" => o.stdout_lines = num(a, it.next()),
            "--stderr-lines" => o.stderr_lines = num(a, it.next()),
            "--sleep-ms" => o.sleep_ms = num(a, it.next()),
            "--spawn-child-sleep-ms" => o.child_sleep_ms = Some(num(a, it.next())),
            "--pid-file" => o.pid_file = Some(text(a, it.next())),
            "--child-away" => o.child_away = Some(text(a, it.next())),
            "--child-clean" => o.child_clean = true,
            "--child-headless" => o.child_headless = true,
            "--headless" => {}
            "--linger-ms" => o.linger_ms = num(a, it.next()),
            "--write-file" => o.write_file = Some(text(a, it.next())),
            "--from" => o.from = Some(text(a, it.next())),
            "--bytes" => o.bytes = num(a, it.next()),
            "--echo-args" => o.echo_args = true,
            "--echo-rest" => {
                o.echo_args = true;
                break;
            }
            "--spin" => o.spin = true,
            "--echo-stdin" => o.echo_stdin = true,
            "--leave-beating" => o.leave_beating = Some(text(a, it.next())),
            "--die-by" => o.die_by = Some(num(a, it.next())),
            "--work" => o.work = num(a, it.next()),
            "--workers" => o.workers = num(a, it.next()),
            "--like-jest" => o.like_jest = true,
            "--touch-file" => o.touch_file = Some(text(a, it.next())),
            "--wait-for-file" => o.wait_for_file = Some(text(a, it.next())),
            "--allocate-mb" => o.allocate_mb = num(a, it.next()),
            "--allocate-mb-per-worker" => o.allocate_mb_per_worker = num(a, it.next()),
            "--child-allocate-mb" => o.child_allocate_mb = Some(num(a, it.next())),
            "--print-env" => o.print_env = Some(text(a, it.next())),
            "--say" => o.say = Some(text(a, it.next())),
            "--only-first" => o.only_first = Some(text(a, it.next())),
            "--append-to" => o.append_to = Some(text(a, it.next())),
            "--count-in" => o.count_in = Some(text(a, it.next())),
            "--beat" => o.beat = Some(text(a, it.next())),
            "--wait-cap-ms" => o.wait_cap_ms = num(a, it.next()),
            // Internal: the grandchild only sleeps.
            // Internal: the grandchild of `--child-away session`.
            "--setsid" => setsid(),
            "--child-sleep" => {
                sleep(Duration::from_millis(num(a, it.next())));
                exit(0);
            }
            other => die(&format!("unknown argument `{other}`")),
        }
    }
    o
}

/// A git server that names its default branch as it likes.
fn upload_pack_head(name: &str, repo: &str) -> ! {
    let mut git = Command::new("git")
        .args(["upload-pack", repo])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| die(&format!("git upload-pack: {e}")));
    let mut to_git = git.stdin.take().expect("piped");
    let mut from_git = git.stdout.take().expect("piped");
    std::thread::spawn(move || std::io::copy(&mut std::io::stdin().lock(), &mut to_git));
    // Everything that a server of protocol 2 says is pkt-lines: four hex digits of length, then
    // the text. 0000 to 0002 are marks without one.
    let mut stdout = std::io::stdout().lock();
    let mut length = [0u8; 4];
    while from_git.read_exact(&mut length).is_ok() {
        let size = std::str::from_utf8(&length)
            .ok()
            .and_then(|hex| usize::from_str_radix(hex, 16).ok())
            .unwrap_or_else(|| die("not a pkt-line"));
        let mut line = vec![0; size.saturating_sub(4)];
        from_git
            .read_exact(&mut line)
            .unwrap_or_else(|e| die(&format!("read: {e}")));
        let key = " symref-target:";
        let renamed = std::str::from_utf8(&line).ok().and_then(|text| {
            let start = text.find(key)? + key.len();
            let end = start
                + text[start..]
                    .find([' ', '\n'])
                    .unwrap_or(text.len() - start);
            Some([&text[..start], name, &text[end..]].concat())
        });
        let out = match &renamed {
            Some(text) => [
                format!("{:04x}", text.len() + 4).as_bytes(),
                text.as_bytes(),
            ]
            .concat(),
            None => [&length[..], &line].concat(),
        };
        if stdout
            .write_all(&out)
            .and_then(|()| stdout.flush())
            .is_err()
        {
            break;
        }
    }
    exit(git.wait().ok().and_then(|s| s.code()).unwrap_or(1));
}

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, name, repo] = raw.as_slice()
        && flag == "--upload-pack-head"
    {
        upload_pack_head(name, repo);
    }
    let given = std::env::var("PRECI_FAKE_ARGS").ok();
    let given = given.map(|g| g.lines().map(str::to_string).collect::<Vec<_>>());
    let mut o = parse(given.as_ref().unwrap_or(&raw));
    // Jest skips every file whose path has such a folder in it, wherever its own root is.
    if o.like_jest
        && std::env::current_dir().is_ok_and(|d| d.components().any(|c| c.as_os_str() == ".git"))
    {
        println!("No tests found, exiting with code 0");
        exit(0);
    }
    let mut stdout = std::io::stdout().lock();

    if let Some(path) = &o.write_file {
        let from = o
            .from
            .as_deref()
            .unwrap_or_else(|| die("--write-file needs --from"));
        let data = fs::read(from).unwrap_or_else(|e| die(&format!("read {from}: {e}")));
        fs::write(path, data).unwrap_or_else(|e| die(&format!("write {path}: {e}")));
    }
    if let Some(f) = &o.stdout_file {
        let data = fs::read(f).unwrap_or_else(|e| die(&format!("read {f}: {e}")));
        let _ = stdout.write_all(&data);
    }
    for i in 0..o.stdout_lines {
        let _ = writeln!(stdout, "stdout line {i}");
    }
    if o.echo_args {
        for a in &raw {
            let _ = writeln!(stdout, "arg: {a}");
        }
    }
    if let Some(name) = o.print_env.as_ref().map(|n| n.to_uppercase()) {
        let _ = writeln!(
            stdout,
            "{name}={}",
            std::env::var(&name).unwrap_or_default()
        );
    }
    if let Some(path) = &o.only_first
        && fs::File::create_new(path).is_err()
    {
        (o.say, o.exit) = (None, 0);
    }
    if let Some(words) = &o.say {
        eprintln!("{words}");
    }
    if let Some(path) = &o.append_to {
        append(path, "started\n");
    }
    let counted = o.count_in.as_deref().map(Counted::new);
    for i in 0..o.stderr_lines {
        eprintln!("stderr line {i}");
    }
    if o.bytes > 0 {
        // Deterministic noise: byte values counting up from 0x80, so invalid UTF-8 (a lone
        // continuation byte) comes first even for N = 1, and NUL appears once N > 128.
        let noise: Vec<u8> = (0..o.bytes).map(|i| ((i + 0x80) % 256) as u8).collect();
        let _ = stdout.write_all(&noise);
    }
    if o.echo_stdin {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut stdout);
    }
    let _ = stdout.flush();
    drop(stdout);

    if let Some(ms) = o.child_sleep_ms {
        let exe = std::env::current_exe().unwrap_or_else(|e| die(&format!("current_exe: {e}")));
        // Deliberately not waited on: the grandchild outlives us unless the whole tree is killed.
        if o.child_away.as_deref() == Some("orphan") {
            orphan(&exe, ms, o.pid_file.as_deref(), o.child_clean, o.linger_ms);
        } else {
            let mut cmd = Command::new(exe);
            if let Some(how) = &o.child_away {
                away(&mut cmd, how);
            }
            #[allow(clippy::zombie_processes)]
            if o.child_clean {
                cmd.env_remove("PRECI_TREE");
            }
            if o.child_headless {
                cmd.arg("--headless");
            }
            let child = cmd
                .args(["--child-sleep", &ms.to_string()])
                .env_remove("PRECI_FAKE_ARGS")
                .spawn()
                .unwrap_or_else(|e| die(&format!("spawn child: {e}")));
            match &o.pid_file {
                Some(p) if o.child_away.is_some() => append(p, &format!("{}\n", child.id())),
                Some(p) => fs::write(p, child.id().to_string())
                    .unwrap_or_else(|e| die(&format!("write {p}: {e}"))),
                None => {}
            }
        }
    }
    if let Some(path) = &o.leave_beating {
        let exe = std::env::current_exe().unwrap_or_else(|e| die(&format!("current_exe: {e}")));
        #[allow(clippy::zombie_processes)]
        Command::new(exe)
            .args(["--beat", path, "--sleep-ms", "8000"])
            .env_remove("PRECI_FAKE_ARGS")
            .spawn()
            .unwrap_or_else(|e| die(&format!("spawn child: {e}")));
    }
    let workers = std::env::var("GOMAXPROCS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from));
    let held = allocate(o.allocate_mb + o.allocate_mb_per_worker * workers);
    if let Some(mb) = o.child_allocate_mb {
        let exe = std::env::current_exe().unwrap_or_else(|e| die(&format!("current_exe: {e}")));
        let mb = mb.to_string();
        let done = Command::new(exe)
            .args(["--allocate-mb", &mb, "--sleep-ms", "1200"])
            .env_remove("PRECI_FAKE_ARGS")
            .status()
            .unwrap_or_else(|e| die(&format!("spawn child: {e}")));
        if !done.success() {
            exit(1);
        }
    }
    if let Some(p) = &o.touch_file {
        fs::write(p, "").unwrap_or_else(|e| die(&format!("write {p}: {e}")));
    }
    if let Some(p) = &o.wait_for_file {
        let give_up = Instant::now() + Duration::from_millis(o.wait_cap_ms);
        while !std::path::Path::new(p).exists() {
            if Instant::now() >= give_up {
                eprintln!("preci-fake-tool: gave up waiting for {p}");
                exit(97);
            }
            if !o.spin {
                sleep(Duration::from_millis(10));
            }
        }
    }
    if o.workers > 0 {
        let exe = std::env::current_exe().unwrap_or_else(|e| die(&format!("current_exe: {e}")));
        let start = |_| {
            Command::new(&exe)
                .args(["--work", &o.work.to_string()])
                .env_remove("PRECI_FAKE_ARGS")
                .spawn()
        };
        let all: Vec<_> = (0..o.workers).map(start).collect();
        for child in all {
            if !child.and_then(|mut c| c.wait()).is_ok_and(|s| s.success()) {
                exit(1);
            }
        }
    } else {
        work(o.work);
    }
    if o.sleep_ms > 0 {
        let end = Instant::now() + Duration::from_millis(o.sleep_ms);
        while let Some(path) = o.beat.as_deref().filter(|_| Instant::now() < end) {
            append(path, ".");
            sleep(Duration::from_millis(50));
        }
        sleep(end.saturating_duration_since(Instant::now()));
    }
    if let Some(Counted(file)) = counted {
        let _ = fs::remove_file(file);
    }
    std::hint::black_box(&held);
    if let Some(signal) = o.die_by {
        end_by(signal);
    }
    exit(o.exit);
}
