//! Running git and the other programs that preci starts for itself: at a push nobody waits at a
//! terminal, so one that hangs holds everything.
//!
//! - None of them stays when preci ends, however it ends. Windows: each is put into one job that is
//!   closed with preci, and what they start is in it too. Unix: a shell that reads from a pipe kills
//!   those that still run when preci is gone. Limit: it knows only the programs that preci started,
//!   not what those started; these end when they next write to preci's closed pipe.
//! - One that the system never let run is ended and started once more. That is a fact and not a
//!   time limit: after [`FROZEN_AFTER`] it has not had any processor time and its only thread is
//!   suspended (Windows), or it is stopped and has had at most one clock tick (Unix). A slow git, or
//!   one that waits for a server or a password, has run and is left alone.

use std::io::{self, Read, Write};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, PoisonError};
use std::time::{Duration, Instant};

const FROZEN_AFTER: Duration = Duration::from_secs(10);

/// What the program reads.
pub enum Input<'a> {
    Nothing,
    Bytes(&'a [u8]),
}

/// preci ended a program that the system never let run.
#[derive(Debug)]
pub struct NeverStarted(String);

impl std::fmt::Display for NeverStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NeverStarted {}

/// `Command::output` and `spawn` for a program that preci starts for itself. Checks are not
/// started this way.
pub trait Held {
    /// The output, after a second start when the first never ran.
    fn held_output(&mut self, input: Input<'_>) -> io::Result<Output>;
    /// For a program that may ask the person to log in, in a window: it, and a browser that it
    /// opens, stay when preci ends.
    fn held_asking(&mut self, input: Input<'_>) -> io::Result<Output>;
    /// For a caller that looks after the child itself. One that never ran is ended, not started
    /// again.
    fn held_spawn(&mut self) -> io::Result<HeldChild>;
}

pub struct HeldChild {
    child: Child,
    _guard: Adopted,
}

impl std::ops::Deref for HeldChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.child
    }
}

impl std::ops::DerefMut for HeldChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl HeldChild {
    /// Like [`Child::wait_with_output`], but `None` when the program has ended and its output is
    /// still open `limit` later: something that it started holds it, and preci can't see what.
    fn output_within(self, limit: Duration) -> io::Result<Option<Output>> {
        let HeldChild { mut child, _guard } = self;
        let out = read_beside(child.stdout.take());
        let err = read_beside(child.stderr.take());
        let status = child.wait()?;
        let until = Instant::now() + limit;
        let end_of = |read: Receiver<io::Result<Vec<u8>>>| {
            read.recv_timeout(until.saturating_duration_since(Instant::now()))
                .ok()
        };
        let (Some(stdout), Some(stderr)) = (end_of(out), end_of(err)) else {
            return Ok(None);
        };
        Ok(Some(Output {
            status,
            stdout: stdout?,
            stderr: stderr?,
        }))
    }

    pub fn wait_with_output(self) -> io::Result<Output> {
        let HeldChild { child, _guard } = self;
        child.wait_with_output()
    }
}

impl Held for Command {
    fn held_output(&mut self, input: Input<'_>) -> io::Result<Output> {
        output(self, input, true)
    }

    fn held_asking(&mut self, input: Input<'_>) -> io::Result<Output> {
        output(self, input, false)
    }

    fn held_spawn(&mut self) -> io::Result<HeldChild> {
        spawn(self, true)
    }
}

/// [`Held::held_output`], and without `tied` [`Held::held_asking`].
fn output(cmd: &mut Command, input: Input<'_>, tied: bool) -> io::Result<Output> {
    match input {
        Input::Nothing => {
            cmd.stdin(Stdio::null());
        }
        Input::Bytes(_) => {
            cmd.stdin(Stdio::piped());
        }
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut again = true;
    loop {
        let mut child = spawn(cmd, tied)?;
        let pipe = child.stdin.take();
        let ended = child._guard.ended.clone();
        // git answers while it still reads, so writing and reading can't take turns.
        if let (Some(mut pipe), Input::Bytes(bytes)) = (pipe, &input) {
            let bytes = bytes.to_vec();
            // A program that fails early closes its input. Its own message says more.
            std::thread::spawn(move || pipe.write_all(&bytes));
        }
        let Some(out) = child.output_within(frozen_after())? else {
            return Err(never(format!(
                "`{}` ended, but a program that it started still holds its output, so preci \
                 doesn't wait for the rest. Run `git status`, then `preci run` again.",
                named(cmd)
            )));
        };
        match ended.load(Ordering::SeqCst) {
            RAN => return Ok(out),
            // Not one step of it ran, so it has written nothing.
            ITSELF => {}
            // It ran and may have written something before it started what never ran.
            _ if only_reads(cmd) => {}
            _ => {
                return Err(never(format!(
                    "a program that `{}` started never ran, and preci ended it, so it may \
                     have done only part of its work. Run `git status`, then `preci run` again.",
                    named(cmd)
                )));
            }
        }
        if !std::mem::take(&mut again) {
            return Err(never(format!(
                "`{}` never started: the system held it before its first step, twice, so it \
                 changed nothing. Run `preci run` again.",
                named(cmd)
            )));
        }
    }
}

/// How long preci waits for output that is still open after its program has ended.
pub fn held_pipe_limit() -> Duration {
    frozen_after()
}

/// Read `pipe` to its end, beside whatever else is going on.
pub fn read_beside(pipe: Option<impl Read + Send + 'static>) -> Receiver<io::Result<Vec<u8>>> {
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = pipe.map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut bytes));
        let _ = tell.send(read.map(|_| bytes));
    });
    told
}

fn never(why: String) -> io::Error {
    io::Error::other(NeverStarted(why))
}

fn spawn(cmd: &mut Command, tied: bool) -> io::Result<HeldChild> {
    #[cfg(debug_assertions)]
    let child = match test::freeze(cmd) {
        true => test::spawn_frozen(cmd)?,
        false => {
            let child = cmd.spawn()?;
            test::note(child.id(), false);
            child
        }
    };
    #[cfg(not(debug_assertions))]
    let child = cmd.spawn()?;
    let _guard = watched_over(child.id(), tied);
    Ok(HeldChild { child, _guard })
}

/// What a command does, without what preci puts before it: `rev-parse HEAD`.
fn asked(cmd: &Command) -> Vec<String> {
    let mut args = cmd.get_args().map(|a| a.to_string_lossy().into_owned());
    let mut left = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "-C" | "--git-dir" | "--work-tree" if left.is_empty() => drop(args.next()),
            "--no-replace-objects" | "--literal-pathspecs" | "--no-optional-locks"
                if left.is_empty() => {}
            _ => left.push(arg),
        }
    }
    left
}

fn program(cmd: &Command) -> String {
    let path = std::path::Path::new(cmd.get_program());
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn named(cmd: &Command) -> String {
    let all = format!("{} {}", program(cmd), asked(cmd).join(" "));
    match all.char_indices().nth(60) {
        Some((end, _)) => format!("{}…", &all[..end]),
        None => all,
    }
}

/// Whether the command changes nothing, so that it can be asked again in any case.
fn only_reads(cmd: &Command) -> bool {
    let asked = asked(cmd);
    let has = |flag: &str| asked.iter().any(|a| a == flag);
    let Some(first) = asked.first().map(String::as_str) else {
        return false;
    };
    if first == "--version" {
        return asked.len() == 1;
    }
    program(cmd) == "git"
        && match first {
            "cat-file" | "check-ignore" | "check-ref-format" | "diff" | "for-each-ref"
            | "ls-files" | "ls-remote" | "ls-tree" | "merge-base" | "rev-list" | "rev-parse"
            | "show" | "status" | "diff-tree" | "--exec-path" => true,
            "config" => has("--get") || has("--list") || has("--get-regexp"),
            "symbolic-ref" => has("--quiet"),
            "hash-object" => !has("-w"),
            "remote" => asked.len() == 1 || asked[1] == "get-url",
            _ => false,
        }
}

// ---- the watch --------------------------------------------------------------------------------

const RAN: u8 = 0;
/// The program preci started never ran.
const ITSELF: u8 = 1;
/// A program that it started never ran.
const BELOW: u8 = 2;

struct Watched {
    key: u64,
    id: u32,
    since: Instant,
    ended: Arc<AtomicU8>,
    /// Looked frozen the last time.
    suspects: Vec<u32>,
}

static WATCHED: Mutex<Vec<Watched>> = Mutex::new(Vec::new());
static NEW: Condvar = Condvar::new();

/// While this lives, the program is watched.
pub struct Adopted {
    key: u64,
    #[cfg_attr(windows, allow(dead_code))]
    id: u32,
    ended: Arc<AtomicU8>,
}

impl Adopted {
    /// Whether preci ended the program, or one that it started, because the system never let it
    /// run. Its exit and its output then say nothing.
    pub fn never_ran(&self) -> bool {
        self.ended.load(Ordering::SeqCst) != RAN
    }
}

fn watched() -> MutexGuard<'static, Vec<Watched>> {
    WATCHED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Take in a child that was started, also by another library such as tokio. It has not been
/// waited for yet, so `id` is still its own.
pub fn adopt(id: u32) -> Adopted {
    watched_over(id, true)
}

/// [`adopt`], and without `tied` the program stays when preci ends.
fn watched_over(id: u32, tied: bool) -> Adopted {
    static KEY: AtomicU64 = AtomicU64::new(0);
    static WATCH: Once = Once::new();
    if tied {
        sys::tie(id);
    }
    let key = KEY.fetch_add(1, Ordering::Relaxed);
    let ended = Arc::new(AtomicU8::new(RAN));
    let mut all = watched();
    let first = all.is_empty();
    all.push(Watched {
        key,
        id,
        since: Instant::now(),
        ended: ended.clone(),
        suspects: Vec::new(),
    });
    drop(all);
    WATCH.call_once(|| {
        // Without it, preci waits as long as git does.
        let _ = std::thread::Builder::new().spawn(watch);
    });
    if first {
        NEW.notify_one();
    }
    Adopted { key, id, ended }
}

impl Drop for Adopted {
    fn drop(&mut self) {
        watched().retain(|w| w.key != self.key);
        #[cfg(unix)]
        sys::untie(self.id);
    }
}

fn frozen_after() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("PRECI_TEST_FROZEN_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    FROZEN_AFTER
}

fn watch() {
    let after = frozen_after();
    let pause = (after / 4).clamp(Duration::from_millis(50), Duration::from_secs(2));
    let mut all = watched();
    loop {
        all = match all.is_empty() {
            true => NEW.wait(all).unwrap_or_else(PoisonError::into_inner),
            false => {
                let waited = NEW.wait_timeout(all, pause);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
        };
        if all.iter().any(|w| w.since.elapsed() >= after) {
            let running = sys::processes();
            for one in all.iter_mut().filter(|w| w.since.elapsed() >= after) {
                end_frozen(one, &running);
            }
        }
    }
}

struct Process {
    id: u32,
    parent: u32,
    /// Grows with the time of the start. Tells a child from an older process whose parent had the
    /// same id.
    started: u64,
    frozen: bool,
}

/// End what looked frozen twice among `one` and the processes below it.
fn end_frozen(one: &mut Watched, running: &[Process]) {
    let mut tree: Vec<&Process> = running.iter().filter(|p| p.id == one.id).collect();
    let mut at = 0;
    while let Some(&parent) = tree.get(at) {
        let children = running
            .iter()
            .filter(|p| p.parent == parent.id && p.started >= parent.started && p.id != parent.id);
        for child in children {
            if !tree.iter().any(|p| p.id == child.id) {
                tree.push(child);
            }
        }
        at += 1;
    }
    let frozen: Vec<u32> = tree.iter().filter(|p| p.frozen).map(|p| p.id).collect();
    for &id in frozen.iter().filter(|id| one.suspects.contains(id)) {
        // Told before it ends, so that who waits for it knows why.
        let which = if id == one.id { ITSELF } else { BELOW };
        one.ended.store(which, Ordering::SeqCst);
        sys::end(id);
    }
    one.suspects = frozen;
}

#[cfg(windows)]
#[path = "held_windows.rs"]
mod sys;

#[cfg(unix)]
#[path = "held_unix.rs"]
mod sys;

/// Test hooks (debug builds only, R7). `PRECI_TEST_FREEZE_GIT=rev-parse --verify HEAD:2`: the first 2 starts
/// of that call never start. `PRECI_TEST_FROZEN_MS`: how long preci looks on before it acts.
/// `PRECI_TEST_GIT_PIDS=<file>` gets a line for each program.
#[cfg(debug_assertions)]
mod test {
    use std::io::{self, Write};
    use std::process::{Child, Command};
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(super) fn freeze(cmd: &Command) -> bool {
        static FROZEN: AtomicUsize = AtomicUsize::new(0);
        let Ok(spec) = std::env::var("PRECI_TEST_FREEZE_GIT") else {
            return false;
        };
        let Some((call, times)) = spec.rsplit_once(':') else {
            return false;
        };
        super::asked(cmd).join(" ").starts_with(call)
            && FROZEN.fetch_add(1, Ordering::Relaxed) < times.parse().unwrap_or(0)
    }

    /// Windows: created suspended, so no processor time and the only thread waits.
    #[cfg(windows)]
    pub(super) fn spawn_frozen(cmd: &mut Command) -> io::Result<Child> {
        use std::os::windows::process::CommandExt;
        let child = cmd.creation_flags(0x4).spawn();
        cmd.creation_flags(0);
        child.inspect(|child| note(child.id(), true))
    }

    /// Unix: a shell that stops itself before it becomes the program. It reads nothing.
    #[cfg(unix)]
    pub(super) fn spawn_frozen(cmd: &mut Command) -> io::Result<Child> {
        let mut stopped = super::super::command("/bin/sh");
        stopped.args(["-c", "kill -STOP $$; exec \"$@\"", "sh"]);
        stopped.arg(cmd.get_program()).args(cmd.get_args());
        for (name, value) in cmd.get_envs() {
            match value {
                Some(value) => stopped.env(name, value),
                None => stopped.env_remove(name),
            };
        }
        if let Some(dir) = cmd.get_current_dir() {
            stopped.current_dir(dir);
        }
        stopped.stdin(std::process::Stdio::null());
        stopped.stdout(std::process::Stdio::piped());
        stopped.stderr(std::process::Stdio::piped());
        stopped.spawn().inspect(|child| note(child.id(), true))
    }

    pub(super) fn note(id: u32, frozen: bool) {
        let Ok(file) = std::env::var("PRECI_TEST_GIT_PIDS") else {
            return;
        };
        let file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(file);
        if let Ok(mut file) = file {
            let _ = writeln!(file, "{id}{}", if frozen { " frozen" } else { "" });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_tree_only_reads() {
        let mut git = std::process::Command::new("git");
        git.args(["diff-tree", "-r", "--name-only", "HEAD"]);
        assert!(only_reads(&git));
    }
}
