//! Spawning a check as a process tree that can be killed as a whole.
//!
//! Windows: the child starts suspended, is put in a Job Object with kill-on-close, then resumed
//! (process-wrap's `JobObject` does all three), so no grandchild can escape the job. Unix: the
//! child leads its own process group and the group is signalled (`killpg`).
//!
//! [`Tree`] owns the child. Dropping it kills the whole tree unless it was already settled, so
//! a cancelled run leaves nothing behind: `KillOnDrop` alone only signals the leader on Unix.
//! The outcome of a check is decided by the leader's exit, on every OS (see [`Tree::wait`]).

#[cfg(unix)]
use crate::own;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use preci_core::config::CheckDef;
use preci_core::report::NotStarted;
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};

use crate::governor::Share;
use crate::shell::{self, Start};
use crate::watch::Meter;

pub(crate) struct Spawned {
    pub tree: Tree,
    /// Read end of the pipe both stdout and stderr write to.
    pub output: os_pipe::PipeReader,
}

/// How the process ended.
pub(crate) enum Outcome {
    /// Exit code; `None` when a signal ended it.
    Exited {
        code: Option<i32>,
        success: bool,
        signal: Option<i32>,
    },
    TimedOut,
    /// We ended it, because of its memory.
    Stopped,
    WaitFailed(String),
}

pub(crate) fn describe(def: &CheckDef) -> String {
    def.run.join(" ")
}

/// Turn a spawn error into what is wrong and what to do. The operating system says "not found"
/// for a missing program and a missing folder alike, so look at which it is.
pub(crate) fn why_not_started(def: &CheckDef, repo_root: &Path, e: &io::Error) -> NotStarted {
    let program = match def.run.first() {
        Some(p) if !def.shell => p.clone(),
        _ if cfg!(windows) => "cmd".to_string(),
        _ => "sh".to_string(),
    };
    let cwd = def
        .cwd
        .as_ref()
        .map_or_else(|| repo_root.to_path_buf(), |c| repo_root.join(c));
    if cwd.is_dir()
        && let Some(why) = shell::missing(&def.run, def.shell)
    {
        return why;
    }
    let (reason, fix) = if !cwd.is_dir() {
        let shown = def.cwd.as_deref().unwrap_or(repo_root).display();
        (
            format!("the folder it runs in, `{shown}`, does not exist"),
            "Create it, or correct the check's `cwd` in .preci.yml".to_string(),
        )
    } else if e.kind() != io::ErrorKind::NotFound {
        (
            format!("`{program}` could not be run ({e})"),
            "Check that the file is a program you may run".to_string(),
        )
    } else if !program.contains(['/', '\\']) {
        return NotStarted::not_installed(&program);
    } else if cwd.join(&program).exists() {
        (
            format!("`{program}` needs an interpreter that is not installed"),
            "Install the program named on its first line".to_string(),
        )
    } else {
        (
            format!("`{program}` does not exist"),
            "Add that file, or correct the check's `run` in .preci.yml".to_string(),
        )
    };
    NotStarted {
        program,
        reason,
        fix,
    }
}

pub(crate) fn spawn(
    def: &CheckDef,
    repo_root: &Path,
    env: Option<&BTreeMap<OsString, OsString>>,
    share: &Share,
) -> io::Result<Spawned> {
    let start = start_of(def, env)?;
    let (output, writer) = os_pipe::pipe()?;
    let writer_err = writer.try_clone()?;
    // The closure, and with it our copies of the pipe's write end, is gone once this returns, so the
    // reader sees EOF once the whole tree has closed its output.
    let tree = start_tree(&start, def, repo_root, env, share, Group::Own, |cmd| {
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::from(writer));
        cmd.stderr(Stdio::from(writer_err));
    })?;
    Ok(Spawned { tree, output })
}

/// Start a command with preci's own stdin, stdout and stderr, and with the environment that preci
/// got, so that it can't tell the difference.
pub(crate) fn spawn_same(def: &CheckDef, share: &Share) -> io::Result<Tree> {
    let dir = def.cwd.as_deref().unwrap_or(Path::new("."));
    let env = std::env::vars_os().collect();
    let start = shell::start_as_typed(&def.run, dir)?;
    let run = |start: &Start| {
        start_tree(start, def, dir, Some(&env), share, Group::Session, |cmd| {
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
        })
    };
    match run(&start) {
        // A script without a first line that names its shell. Shells run it all the same.
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(8) => {
            run(&Start::Program("/bin/sh".into(), def.run.clone()))
        }
        done => done,
    }
}

/// How the tree is kept together on Unix. On Windows a job object does that.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    /// A process group of its own.
    Own,
    /// A session of its own. In the session of a terminal, a group in the background that reads from
    /// the terminal is stopped, and stays so for ever. From another session it can read and write what
    /// it got, and opening `/dev/tty` fails at once.
    Session,
}

fn start_tree(
    start: &Start,
    def: &CheckDef,
    root: &Path,
    env: Option<&BTreeMap<OsString, OsString>>,
    share: &Share,
    group: Group,
    streams: impl FnOnce(&mut tokio::process::Command),
) -> io::Result<Tree> {
    let cwd = match &def.cwd {
        Some(c) => root.join(c),
        None => root.to_path_buf(),
    };
    let mut wrap = CommandWrap::with_new(from_folder(start.program(), &cwd), |cmd| {
        preci_core::proc::clear_repo_env(cmd.as_std_mut());
        if let Some(env) = env {
            cmd.env_clear().envs(env);
        }
        cmd.current_dir(&cwd);
        cmd.envs(&def.env);
        cmd.envs(&share.limits.env);
        if let Some(id) = &share.inside {
            cmd.env(crate::budget::INSIDE, id);
        }
        streams(cmd);
        start.apply(cmd);
        cmd.args(&share.limits.args);
    });
    wrap.wrap(KillOnDrop);
    #[cfg(windows)]
    {
        let _ = group;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // What a check starts inherits its priority, so the person's programs go first. `starve`
        // lifts it when they leave nothing.
        let mut flags = match share.inside {
            Some(_) => BELOW_NORMAL_PRIORITY_CLASS,
            None => 0,
        };
        if !has_console() {
            // Without one to inherit, Windows would open a window for it.
            flags |= CREATE_NO_WINDOW;
        }
        if flags != 0 {
            wrap.wrap(process_wrap::tokio::CreationFlags(flags));
        }
        wrap.wrap(process_wrap::tokio::JobObject);
    }
    // Inside a check that an outer preci has lifted, the flag above does nothing, and the new job
    // needs a limit of its own. Ask before the start: until the limit is set, the check is Normal.
    #[cfg(windows)]
    let limited = share.inside.is_some()
        && crate::win32::priority_is_limited()
            .unwrap_or_else(|| std::env::var_os(crate::budget::INSIDE).is_some());
    // What tells the check's processes apart from all others, also once they have left its group.
    #[cfg(unix)]
    let mark = own::new_mark();
    #[cfg(unix)]
    {
        let around = std::env::var(own::TREE).unwrap_or_default();
        wrap.command_mut()
            .env(own::TREE, own::value_of_tree(&around, &mark));
    }
    #[cfg(unix)]
    match group {
        Group::Own => wrap.wrap(process_wrap::tokio::ProcessGroup::leader()),
        Group::Session => wrap.wrap(process_wrap::tokio::ProcessSession),
    };
    let child = wrap.spawn()?;
    // `wrap` (and with it our copies of the pipe's write end) is dropped here, so the reader
    // sees EOF once the whole tree has closed its output.
    drop(wrap);
    #[cfg(windows)]
    if let Some(job) =
        (child.as_ref() as &dyn std::any::Any).downcast_ref::<process_wrap::tokio::JobObjectChild>()
    {
        crate::win32::hold_low(job.job_handle(), limited);
    }
    #[cfg(unix)]
    let own = child.id().map(|group| own::Own { group, mark });
    #[cfg(unix)]
    let guard = own.as_ref().and_then(|own| {
        if share.inside.is_some() {
            lower_priority(own.group);
        }
        OrphanGuard::start(own)
    });
    Ok(Tree {
        child,
        settled: false,
        #[cfg(unix)]
        own,
        ended: Vec::new(),
        #[cfg(unix)]
        _guard: guard,
    })
}

/// What to start for a program that is named by a path, such as `.venv/Scripts/python.exe`, for a
/// command in `cwd`. Windows looks for such a path from the folder that preci is in, and would start
/// the one of the working copy for a check on a clean copy. Unix changes the folder first.
#[cfg(windows)]
fn from_folder(program: &Path, cwd: &Path) -> std::path::PathBuf {
    let is_path = program.components().count() > 1;
    if !is_path || !cwd.is_absolute() {
        return program.to_path_buf();
    }
    let whole: std::path::PathBuf = cwd.join(program).components().collect();
    // Windows starts a program with a longer path only when it is written this way. `cmd`, which runs
    // scripts, can't read it.
    let is_script = whole
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    let on_a_drive = whole.as_os_str().as_encoded_bytes().get(1) == Some(&b':');
    if whole.as_os_str().len() < MAX_PATH || is_script || !on_a_drive {
        return whole;
    }
    let Ok(plain) = std::path::absolute(&whole) else {
        return whole;
    };
    let mut long = OsString::from(r"\\?\");
    long.push(plain);
    long.into()
}

/// With the `.exe` that Windows adds, and the end of the text.
#[cfg(windows)]
const MAX_PATH: usize = 260 - 5;

#[cfg(not(windows))]
fn from_folder<'a>(program: &'a Path, _cwd: &Path) -> &'a Path {
    program
}

#[cfg(windows)]
fn has_console() -> bool {
    let console = std::fs::OpenOptions::new().write(true).open("CONOUT$");
    console.is_ok()
}

/// Best effort: the group has just started, so what it starts later inherits this.
#[cfg(unix)]
fn lower_priority(group: u32) {
    let group = i32::try_from(group)
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    if let Ok(now) = rustix::process::getpriority_pgrp(group)
        && now < 10
    {
        let _ = rustix::process::setpriority_pgrp(group, 10);
    }
}

/// Kills the processes of a check when preci is killed and can't do it itself, also with Ctrl+C.
/// On Windows the job object does that. It is a shell that runs [`own::GUARD`].
#[cfg(unix)]
struct OrphanGuard {
    shell: std::process::Child,
}

#[cfg(unix)]
impl OrphanGuard {
    fn start(own: &own::Own) -> Option<OrphanGuard> {
        use std::os::unix::process::CommandExt;
        let mut cmd = preci_core::proc::command("/bin/sh");
        cmd.args(["-c", own::GUARD, "preci-guard"])
            .arg(own.group.to_string())
            .arg(&own.mark)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Ctrl C in the terminal reaches preci, and must not reach this.
            .process_group(0);
        cmd.spawn().ok().map(|shell| OrphanGuard { shell })
    }
}

#[cfg(unix)]
impl Drop for OrphanGuard {
    fn drop(&mut self) {
        use std::io::Write;
        if let Some(mut pipe) = self.shell.stdin.take() {
            let _ = pipe.write_all(b"done\n");
        }
        let _ = self.shell.wait();
    }
}

/// The child and everything it started.
pub(crate) struct Tree {
    child: Box<dyn ChildWrapper>,
    /// Set once the tree has been killed on purpose; then `Drop` has nothing to do.
    settled: bool,
    #[cfg(unix)]
    own: Option<own::Own>,
    /// What a stop has to say in the check's log.
    ended: Vec<String>,
    #[cfg(unix)]
    _guard: Option<OrphanGuard>,
}

fn signal_of(status: std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    return std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

/// Git Bash reports a program that signal 11 ended as 139 * 256 or 11 * 256. A shell keeps only the last
/// 8 bits of a code, and there these are 0, as after a pass. So nothing hands such a code on.
fn whole_code(code: i32) -> i32 {
    if !cfg!(windows) || code == 0 || code & 0xff != 0 {
        return code;
    }
    match code >> 8 {
        signal @ 1..=64 => 128 + signal,
        code @ 129..=192 => code,
        _ => 1,
    }
}

impl Tree {
    /// What measures the memory of the whole tree.
    pub fn meter(&self) -> Meter {
        #[cfg(windows)]
        {
            let child: &dyn std::any::Any = self.child.as_ref();
            child
                .downcast_ref::<process_wrap::tokio::JobObjectChild>()
                .map_or(Meter::Nothing, |job| Meter::Job(job.job_handle().clone()))
        }
        #[cfg(unix)]
        self.own.clone().map_or(Meter::Nothing, Meter::Group)
    }

    /// Wait for the leader to exit, killing the tree after `limit`.
    ///
    /// Waits on the leader only. The outer wrapper's own `wait` also waits for every other
    /// process in the job (Windows) or group (Unix), so a tool that exits but leaves a daemon
    /// behind would be held until the timeout. The wrapper one level in is the plain leader.
    pub async fn wait(&mut self, limit: Duration) -> Outcome {
        match tokio::time::timeout(limit, self.child.inner_mut().wait()).await {
            Ok(Ok(status)) => Outcome::Exited {
                code: status.code().map(whole_code),
                success: status.success(),
                signal: signal_of(status),
            },
            Ok(Err(e)) => Outcome::WaitFailed(e.to_string()),
            Err(_) => {
                self.kill();
                let _ = self.child.inner_mut().wait().await;
                Outcome::TimedOut
            }
        }
    }

    /// Pass a signal on to everything in the tree.
    #[cfg(unix)]
    pub fn signal(&self, signal: i32) {
        let group = self.child.id().and_then(|id| i32::try_from(id).ok());
        if let Some(group) = group.and_then(rustix::process::Pid::from_raw)
            && let Some(signal) = rustix::process::Signal::from_named_raw(signal)
        {
            let _ = rustix::process::kill_process_group(group, signal);
        }
    }

    /// The command has ended by itself. What it left behind on purpose, such as the server of a build
    /// tool, lives on, as it does without preci.
    pub fn release(&mut self) {
        #[cfg(windows)]
        if let Meter::Job(job) = self.meter() {
            crate::win32::release_job(&job);
        }
        self.settled = true;
    }

    /// Stop the check: kill all of its processes (best effort) and mark it settled.
    pub fn kill(&mut self) {
        #[cfg(unix)]
        if !self.settled
            && let Some(own) = &self.own
        {
            self.ended.extend(own::end(own));
        }
        let _ = self.child.start_kill();
        self.settled = true;
    }

    /// What the stop of the check ended beyond its group.
    pub fn ended(&mut self) -> Vec<String> {
        std::mem::take(&mut self.ended)
    }

    /// The check has ended by itself: end what it left in its group, or on Windows in its job. On
    /// Linux and macOS, what it put outside of the group, such as the daemon of a build tool, lives on.
    pub fn clear(&mut self) {
        if !self.settled {
            let _ = self.child.start_kill();
            self.settled = true;
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if !self.settled {
            self.kill();
        }
    }
}

fn start_of(def: &CheckDef, env: Option<&BTreeMap<OsString, OsString>>) -> io::Result<Start> {
    if def.run.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the check has an empty `run` list",
        ));
    }
    if def.shell {
        return shell::start(&def.run, env);
    }
    shell::start_list(&def.run[0], &def.run[1..])
}
