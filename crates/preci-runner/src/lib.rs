//! Runs the checks of one plan: a ready queue over the `depends_on` graph, each check as a
//! process tree with a timeout, output captured to `<run_dir>/<check>.log`.
//!
//! A check blocks its dependents when it fails or times out. Dependents of a blocked check are
//! reported as `Skipped(DependencyFailed)`, transitively. A check skipped on purpose (see
//! [`ExecPlan::skip`]) or served from cache releases its dependents instead.

pub mod budget;
pub mod cache;
mod capture;
pub mod command;
mod dag;
mod governor;
pub mod history;
pub mod machine;
mod own;
mod process;
mod shell;
#[cfg(windows)]
mod starve;
mod streams;
pub mod tame;
pub mod trouble;
mod watch;
#[cfg(windows)]
mod win32;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::File;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use indexmap::IndexMap;
use preci_core::config::CheckDef;
use preci_core::report::{
    CheckStatus, NotStarted, Resource, ResourceUse, Shortage, SkipReason, count_of,
};

use crate::dag::Dag;
pub use crate::governor::{Governed, Governor};
use crate::governor::{Share, Turn};
use crate::process::Outcome;
use crate::trouble::{Evidence, Heard, Said, Stopped};
use crate::watch::{Seen, Watcher};

/// What to run. Checks keep the order of `checks` when results are returned.
pub struct ExecPlan {
    pub checks: IndexMap<String, CheckDef>,
    /// Checks run here unless their `cwd` says otherwise (relative `cwd` is joined to it).
    pub repo_root: PathBuf,
    /// Logs go here, one file per check. Created if missing.
    pub run_dir: PathBuf,
    /// Checks that must not run, and why. They are reported as skipped without starting.
    pub skip: HashMap<String, SkipReason>,
}

pub struct RunOptions {
    /// Most checks running at once. Zero is treated as one.
    pub jobs: usize,
    /// Used for checks with no `timeout` of their own.
    pub default_timeout: Duration,
    /// Everything a check finds in its environment, apart from its own `env`. `None`: what this
    /// process has.
    pub env: Option<BTreeMap<OsString, OsString>>,
    /// Keeps the checks within what this computer has. `None`: `jobs` is the only limit.
    pub governed: Option<Governed>,
    /// Asked about a check that failed and seems to have lacked memory or disk space. Without it
    /// only the lines of the output say whether something else is wrong.
    pub findings: Option<ReadFindings>,
    /// Makes the definition for each start of a check from the one in the plan. A check that runs
    /// again gets another one.
    pub each_try: Option<EachTry>,
    /// When the caller stops waiting. A check that isn't done by then is stopped and has no
    /// result: see [`CheckExecution::unfinished`].
    pub deadline: Option<Deadline>,
    /// The checks whose failure keeps no other check from running.
    pub blocks_nothing: HashSet<String>,
    /// Asked about a check that failed while another one ran: the file that was there only for a
    /// moment, if that is what it failed on. Such a check runs once more, alone.
    pub vanished: Option<ReadVanished>,
}

/// The end of the time that a push waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline {
    pub at: Instant,
    /// How long that is from the start, for messages.
    pub limit: Duration,
}

impl Deadline {
    pub fn after(limit: Duration) -> Deadline {
        Deadline {
            at: Instant::now() + limit,
            limit,
        }
    }

    pub fn is_over(&self) -> bool {
        Instant::now() >= self.at
    }

    /// Why a check has no result: `over 25 minutes`.
    pub fn shortage(&self) -> Shortage {
        let secs = self.limit.as_secs();
        let (n, unit) = match secs {
            60.. => (secs / 60, "minute"),
            _ => (secs, "second"),
        };
        let n = usize::try_from(n).unwrap_or(usize::MAX);
        Shortage {
            of: Resource::Time,
            proven: true,
            computer: true,
            why: format!("over {}", count_of(n, unit)),
            running: Vec::new(),
        }
    }

    /// The result of `work`, or `None` once the time is over.
    pub async fn bound<T>(this: Option<Deadline>, work: impl Future<Output = T>) -> Option<T> {
        match this {
            Some(d) => tokio::time::timeout_at(d.at.into(), work).await.ok(),
            None => Some(work.await),
        }
    }
}

impl RunOptions {
    fn def_for_a_try(&self, name: &str, def: &CheckDef) -> CheckDef {
        match &self.each_try {
            Some(make) => make(name, def),
            None => def.clone(),
        }
    }

    /// A variable as a check finds it, apart from its own `env`.
    fn var(&self, name: &str) -> Option<String> {
        match &self.env {
            Some(env) => env
                .get(std::ffi::OsStr::new(name))
                .map(|v| v.to_string_lossy().into_owned()),
            None => std::env::var(name).ok(),
        }
    }
}

/// What the output of a failed check says about the code, for whoever can read its format.
#[derive(Debug, Clone, Default)]
pub struct Findings {
    /// It has a failure that has nothing to do with memory or disk space.
    pub real: bool,
    /// Names of the tests that failed because memory or disk space ran out.
    pub for_lack: Vec<String>,
}

pub type EachTry = Arc<dyn Fn(&str, &CheckDef) -> CheckDef + Send + Sync>;
pub type ReadFindings = Arc<dyn Fn(&CheckExecution) -> Findings + Send + Sync>;
pub type ReadVanished = Arc<dyn Fn(&CheckExecution) -> Option<String> + Send + Sync>;

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            jobs: num_cpus::get(),
            default_timeout: Duration::from_secs(30 * 60),
            env: None,
            governed: None,
            findings: None,
            each_try: None,
            deadline: None,
            blocks_nothing: HashSet::new(),
            vanished: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckExecution {
    pub name: String,
    pub status: CheckStatus,
    /// `None` when the check never ran, was killed, or could not start.
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub log_path: PathBuf,
    /// Set when the command could not be started at all.
    pub not_started: Option<NotStarted>,
    pub resources: Option<Box<ResourceUse>>,
    /// The check missed this file beside another check, ran once more, alone, and this is that
    /// result.
    pub alone_for: Option<String>,
}

impl CheckExecution {
    /// Whether the check was stopped, or never started, because the time was over.
    pub fn unfinished(&self) -> bool {
        let shortage = self.resources.as_ref().and_then(|r| r.shortage.as_ref());
        shortage.is_some_and(|s| s.of == Resource::Time)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    /// Comes twice for a check that ran out of memory and runs again.
    Started(String),
    /// A check doesn't run yet, or runs again, and why.
    Waiting(String, String),
    /// One line of output from the check (stdout and stderr, in arrival order). Decoded
    /// lossily; the log file has the raw bytes.
    Line(String, String),
    Finished(CheckExecution),
}

/// Run every check in `plan` and return one result per check, in plan order.
pub async fn execute(
    plan: &ExecPlan,
    opts: &RunOptions,
    on_event: impl Fn(RunEvent) + Send + Sync,
) -> Vec<CheckExecution> {
    let on_event = &on_event;
    // A missing dir shows up as a clear error when a check's log cannot be created.
    let _ = std::fs::create_dir_all(&plan.run_dir);

    let names: Vec<String> = plan.checks.keys().cloned().collect();
    let specs: Vec<(String, Vec<String>)> = plan
        .checks
        .iter()
        .map(|(n, c)| (n.clone(), c.depends_on.clone()))
        .collect();
    let mut dag = Dag::new(&specs);
    let mut results: HashMap<String, CheckExecution> = HashMap::new();
    let mut ready: VecDeque<String> = dag.initial_ready().into();

    let skipped_without_running =
        |name: &str, reason: SkipReason, results: &mut HashMap<String, CheckExecution>| {
            let exec = CheckExecution {
                name: name.to_string(),
                status: CheckStatus::Skipped(reason),
                exit_code: None,
                duration_ms: 0,
                log_path: log_path(plan, name),
                not_started: None,
                resources: None,
                alone_for: None,
            };
            on_event(RunEvent::Finished(exec.clone()));
            results.insert(name.to_string(), exec);
        };

    // Planned skips release their dependents, as if they had passed.
    for name in &names {
        if let Some(reason) = plan.skip.get(name) {
            skipped_without_running(name, *reason, &mut results);
            ready.extend(dag.settle(name, false).ready);
        }
    }

    let jobs = opts.jobs.max(1);
    // Which checks run now, and which ran while another one did.
    let company = Mutex::new((HashSet::new(), HashSet::new()));
    let heard = |event: RunEvent| {
        if let RunEvent::Started(name) = &event
            && let Ok(mut company) = company.lock()
        {
            let (now, beside) = &mut *company;
            now.insert(name.clone());
            if now.len() > 1 {
                beside.extend(now.iter().cloned());
            }
        }
        on_event(event);
    };
    let heard = &heard;
    let mut running = FuturesUnordered::new();
    let start = |name: String, alone: bool| {
        let (key, def) = plan
            .checks
            .get_key_value(&name)
            .expect("a check of the plan");
        let get = |var: &str| opts.var(var);
        let turn = opts
            .governed
            .as_ref()
            .map(|by| Turn::join(by, key, def, &plan.repo_root, None, get));
        run_in_turn(name, def, plan, opts, turn, alone, heard)
    };
    // Checks that run once more when no other one runs, and the one that does so now.
    let mut held: VecDeque<(String, String)> = VecDeque::new();
    let mut alone: Option<(String, String)> = None;
    let mut started: HashMap<String, Instant> = HashMap::new();
    let mut deadline = opts.deadline;
    let ends_after = deadline.and_then(|_| ends_after());
    loop {
        if let (Some(d), Some(n)) = (&mut deadline, ends_after)
            && results.len() >= n
        {
            d.at = d.at.min(Instant::now());
        }
        let is_over = || deadline.is_some_and(|d| d.is_over());
        while alone.is_none() && running.len() < jobs && !is_over() {
            let Some(name) = ready.pop_front() else { break };
            if results.contains_key(&name) {
                continue;
            }
            started.insert(name.clone(), Instant::now());
            running.push(start(name, false));
        }
        if running.is_empty()
            && !is_over()
            && let Some((name, file)) = held.pop_front()
        {
            let log = log_path(plan, &name);
            let _ = std::fs::rename(&log, log.with_extension("first.log"));
            started.insert(name.clone(), Instant::now());
            running.push(start(name.clone(), true));
            alone = Some((name, file));
        }
        let Some(Some((mut done, twice))) = Deadline::bound(deadline, running.next()).await else {
            break;
        };
        let beside = company.lock().is_ok_and(|mut company| {
            company.0.remove(&done.name);
            company.1.contains(&done.name)
        });
        if alone.as_ref().is_some_and(|(name, _)| *name == done.name) {
            done.alone_for = alone.take().map(|(_, file)| file);
        } else if beside
            && !twice
            && done.status == CheckStatus::Failed
            && done.exit_code.is_some()
            && done.not_started.is_none()
            && done.resources.as_ref().is_none_or(|r| r.shortage.is_none())
            && let Some(file) = opts.vanished.as_ref().and_then(|read| read(&done))
        {
            // Not settled: what needs it waits, and nobody takes it for done.
            let why =
                format!("`{file}` is missing and git doesn't know it. It runs once more, alone");
            on_event(RunEvent::Waiting(done.name.clone(), why));
            held.push_back((done.name, file));
            continue;
        }
        on_event(RunEvent::Finished(done.clone()));
        let blocks = matches!(done.status, CheckStatus::Failed | CheckStatus::TimedOut)
            && !opts.blocks_nothing.contains(&done.name);
        let settled = dag.settle(&done.name, blocks);
        results.insert(done.name.clone(), done);
        ready.extend(settled.ready);
        for name in settled.blocked {
            if !results.contains_key(&name) {
                skipped_without_running(&name, SkipReason::DependencyFailed, &mut results);
            }
        }
    }

    // This stops what still runs, with all that it started.
    drop(running);
    if let Some(deadline) = deadline.filter(Deadline::is_over) {
        for name in &names {
            if results.contains_key(name) {
                continue;
            }
            let ran_for = started.get(name).map_or(Duration::ZERO, Instant::elapsed);
            let exec = cut_off(name, plan, deadline, ran_for);
            on_event(RunEvent::Finished(exec.clone()));
            results.insert(name.clone(), exec);
        }
    }

    // Anything left is in a dependency cycle (config validation should have caught it).
    for name in &names {
        if !results.contains_key(name) {
            skipped_without_running(name, SkipReason::DependencyFailed, &mut results);
        }
    }
    names.iter().filter_map(|n| results.remove(n)).collect()
}

/// Debug builds only: the deadline is over once this many checks have a result, so that a test
/// doesn't wait for real time.
fn ends_after() -> Option<usize> {
    #[cfg(debug_assertions)]
    if let Ok(text) = std::env::var("PRECI_TEST_END_AFTER") {
        return text.parse().ok();
    }
    None
}

/// The result of a check that wasn't done at the deadline. Its status is `Failed`, because nobody
/// may take it for a pass.
fn cut_off(name: &str, plan: &ExecPlan, deadline: Deadline, ran_for: Duration) -> CheckExecution {
    use std::io::Write;
    let shortage = deadline.shortage();
    let log_path = log_path(plan, name);
    let log = File::options().create(true).append(true).open(&log_path);
    if let Ok(mut log) = log {
        let _ = writeln!(
            log,
            "preci: not finished: {}, the limit of a push",
            shortage.why
        );
    }
    CheckExecution {
        name: name.to_string(),
        status: CheckStatus::Failed,
        exit_code: None,
        duration_ms: u64::try_from(ran_for.as_millis()).unwrap_or(u64::MAX),
        log_path,
        not_started: None,
        resources: Some(Box::new(ResourceUse {
            shortage: Some(shortage),
            ..ResourceUse::default()
        })),
        alone_for: None,
    }
}

/// `<run_dir>/<check>.log`, with characters that file systems reject replaced by `_`. A number keeps
/// checks apart whose names then differ in nothing, or only in upper and lower case.
fn log_path(plan: &ExecPlan, check: &str) -> PathBuf {
    let safe = safe_name(check);
    let same = |other: &&String| safe_name(other).to_lowercase() == safe.to_lowercase();
    let before = plan.checks.keys().take_while(|name| *name != check);
    match before.filter(same).count() {
        0 => plan.run_dir.join(format!("{safe}.log")),
        n => plan.run_dir.join(format!("{safe}~{}.log", n + 1)),
    }
}

/// A check's name as the name of a file or folder.
pub fn safe_name(check: &str) -> String {
    check
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect()
}

/// How long to keep reading output after the leader has exited. A grandchild that outlives
/// its parent and keeps the pipe open must not hold the check up; the tree is killed after this.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Run a check when its turn comes, and once more if it ran out of memory, unless this is its
/// second try already (`last`). Also returns whether it ran twice.
async fn run_in_turn(
    name: String,
    def: &CheckDef,
    plan: &ExecPlan,
    opts: &RunOptions,
    turn: Option<Turn>,
    last: bool,
    on_event: &(impl Fn(RunEvent) + Send + Sync),
) -> (CheckExecution, bool) {
    let Some(mut turn) = turn else {
        let none = Share::default();
        let def = opts.def_for_a_try(&name, def);
        let (exec, _) = run_check(&name, &def, plan, opts, &none, None, on_event).await;
        return (exec, false);
    };
    let get = |var: &str| opts.var(var);
    let log = log_path(plan, &name);
    let first_log = log.with_extension("first.log");
    // The first try, when it failed as if memory had run out and preci measured nothing like it.
    let mut unproven: Option<(CheckExecution, String)> = None;
    // The second try can't excuse a failure that nothing but words explained.
    let first_stands = |(mut first, why): (CheckExecution, String), then: &str| {
        let _ = std::fs::rename(&log, log.with_extension("second.log"));
        let _ = std::fs::rename(&first_log, &log);
        if let Some(r) = &mut first.resources {
            r.hint = Some(format!(
                "{why}. {then}, but preci measured no shortage the first time, so that failure counts"
            ));
        }
        (first, true)
    };
    // Why the check runs a second time.
    let mut again: Option<String> = None;
    loop {
        let tell = |line: String| on_event(RunEvent::Waiting(name.clone(), line));
        let share = match turn.wait(def, &plan.repo_root, get, tell).await {
            Ok(share) => share,
            Err(shortage) => {
                if let Some(first) = unproven {
                    return first_stands(first, "It could not run again, alone, in time");
                }
                let _ = std::fs::write(&log, format!("preci: not run: {}\n", shortage.why));
                let mut resources = turn.report(0, &tame::Limits::default());
                resources.shortage = Some(shortage);
                let exec = CheckExecution {
                    name,
                    status: CheckStatus::Failed,
                    exit_code: None,
                    duration_ms: 0,
                    log_path: log,
                    not_started: None,
                    resources: Some(Box::new(resources)),
                    alone_for: None,
                };
                return (exec, false);
            }
        };
        // Said now, when the number of workers is known.
        if let Some(why) = again.take() {
            let n = share.workers;
            let s = if n == 1 { "" } else { "s" };
            let line = format!("{why}. It runs once more, alone, with {n} worker{s}");
            on_event(RunEvent::Waiting(name.clone(), line));
        }
        let this = opts.def_for_a_try(&name, def);
        let (mut exec, ended) =
            run_check(&name, &this, plan, opts, &share, Some(&turn), on_event).await;
        let peak = ended.seen.peak;
        let mut resources = turn.report(peak, &share.limits);
        let mut said = None;
        let mut guess = None;
        let mut never_fits = None;
        if exec.status == CheckStatus::Failed && exec.not_started.is_none() {
            let heard = Heard::read(&log, ended.lost.as_deref().unwrap_or_default());
            if heard.no_more_processes() {
                resources.hint = Some(
                    "the system may have refused to start another process or thread. A sandbox or \
                     container can limit how many there are (`docker run --pids-limit`, `ulimit -u`)"
                        .into(),
                );
            }
            said = heard
                .at_the_end()
                .or(ended.lost.is_some().then_some(Said::Disk));
            let evidence = Evidence {
                exit_code: exec.exit_code,
                signal: ended.signal,
                stopped: ended.stopped,
                kernel_killed: ended.seen.kernel_killed,
                own_limit: def.memory,
                peak,
                usual_peak: turn.usual_peak(),
                least: ended.seen.least,
                least_disk: match ended.lost.is_some() {
                    true => machine::disk_free(&plan.run_dir)
                        .into_iter()
                        .chain(ended.seen.least_disk)
                        .min(),
                    false => ended.seen.least_disk,
                },
                log_lost: ended.lost.is_some(),
            };
            never_fits = trouble::never_fits(&evidence);
            // A failure that the shortage doesn't explain is a failure like any other: nothing
            // runs again for memory then, and only `rerun_failed` may call it flaky.
            let found = trouble::judge(&evidence, said).filter(|_| {
                let read = opts.findings.as_ref();
                let found = read.map(|read| read(&exec)).unwrap_or_default();
                !found.real && !heard.tells_of_more(&found.for_lack)
            });
            match found {
                Some(s) if trouble::measured(&evidence, s.of) => resources.shortage = Some(s),
                found => guess = found,
            }
        }
        if let Some(first) = unproven.take() {
            if exec.status == CheckStatus::Passed {
                turn.learn(true, peak, exec.duration_ms, share.workers);
                turn.leave();
                let then = "It passed when it ran again, alone";
                return first_stands(first, then);
            }
            if let Some(shortage) = &mut resources.shortage {
                if !heap_ended_it(&first) {
                    turn.leave();
                    return first_stands(first, "It ran out of memory when it ran again");
                }
                // Node ended itself at its limit and a larger one did not fit: no result. A limit
                // of this check, so it holds the push.
                (shortage.proven, shortage.computer) = (true, false);
                if let Some(why) = never_fits {
                    shortage.why = why;
                }
            }
        }
        if let Some(guess) = guess {
            let of = match guess.of {
                Resource::Memory => "memory",
                Resource::Disk => "disk space",
                Resource::Time => "time",
            };
            let why = format!("it may have run out of {of}: {}", guess.why);
            if guess.of == Resource::Memory
                && !last
                && turn.again(share.workers, said == Some(Said::JsHeap))
            {
                let _ = std::fs::rename(&log, &first_log);
                again = Some(why.clone());
                exec.resources = Some(Box::new(resources));
                unproven = Some((exec, why));
                continue;
            }
            resources.hint = Some(format!(
                "{why}. preci measured no shortage, so this is a failure like any other"
            ));
        }
        if let Some(shortage) = &mut resources.shortage {
            shortage.running = turn.beside();
            shortage.running.extend(ended.seen.programs);
            let memory = shortage.of == Resource::Memory;
            let why = shortage.why.clone();
            let title = shortage.title();
            if memory && !last && turn.again(share.workers, said == Some(Said::JsHeap)) {
                // The first log is worth keeping: the second try may pass.
                let _ = std::fs::rename(&log, &first_log);
                again = Some(format!("{title}: {why}"));
                continue;
            }
        } else {
            let passed = exec.status == CheckStatus::Passed;
            turn.learn(passed, peak, exec.duration_ms, share.workers);
        }
        turn.leave();
        let twice = resources.retried;
        exec.resources = Some(Box::new(resources));
        return (exec, twice);
    }
}

/// V8 ends the process by itself at the limit of its heap, with `abort`. Words alone don't count.
fn heap_ended_it(first: &(CheckExecution, String)) -> bool {
    matches!(first.0.exit_code, Some(134) | None)
        && first.1.contains("Node.js reached the memory limit")
}

/// How a check ended, beyond its status.
#[derive(Default)]
struct Ended {
    seen: Seen,
    signal: Option<i32>,
    stopped: Option<Stopped>,
    /// What the log could not take, because the disk was full.
    lost: Option<Vec<u8>>,
}

async fn run_check(
    name: &str,
    def: &CheckDef,
    plan: &ExecPlan,
    opts: &RunOptions,
    share: &Share,
    turn: Option<&Turn>,
    on_event: &(impl Fn(RunEvent) + Send + Sync),
) -> (CheckExecution, Ended) {
    let name = name.to_string();
    on_event(RunEvent::Started(name.clone()));
    let started = Instant::now();
    let log_path = log_path(plan, &name);
    let finish = |status: CheckStatus, exit_code: Option<i32>| {
        let exec = CheckExecution {
            name: name.clone(),
            status,
            exit_code,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            log_path: log_path.clone(),
            not_started: None,
            resources: None,
            alone_for: None,
        };
        (exec, Ended::default())
    };
    // Report a problem of ours as the check's output, so it shows up in the log and the digest.
    let fail_with = |message: String, mut log: Option<File>| {
        use std::io::Write;
        if let Some(f) = log.as_mut() {
            let _ = writeln!(f, "{message}");
        }
        on_event(RunEvent::Line(name.clone(), message));
        finish(CheckStatus::Failed, None)
    };

    let log = match capture::create(&log_path) {
        Ok(f) => f,
        Err(e) => {
            let mut failed = fail_with(
                format!(
                    "preci: could not create the log file {}: {e}. Check that the run directory is writable.",
                    log_path.display()
                ),
                None,
            );
            failed.1.lost = capture::no_space(&e).then(Vec::new);
            return failed;
        }
    };
    let log_for_errors = log.try_clone().ok();
    let spawned = match process::spawn(def, &plan.repo_root, opts.env.as_ref(), share) {
        Ok(s) => s,
        Err(e) => {
            let why = process::why_not_started(def, &plan.repo_root, &e);
            let mut failed = fail_with(
                format!(
                    "preci: could not start `{}`: {}. {}.",
                    process::describe(def),
                    why.reason,
                    why.fix
                ),
                log_for_errors,
            );
            failed.0.not_started = Some(why);
            return failed;
        }
    };
    let process::Spawned { mut tree, output } = spawned;
    let lost = capture::Lost::default();
    let mut chunks = capture::start(output, capture::on_its_disk(log), lost.clone());
    let (watcher, mut stop) = match turn {
        Some(turn) => {
            let slot = turn.slot();
            let uses = move |bytes| {
                if let Some(slot) = &slot {
                    slot.uses(bytes);
                }
            };
            let (watcher, stop) =
                Watcher::start(tree.meter(), def.memory, plan.repo_root.clone(), uses);
            (watcher, Some(stop))
        }
        None => (None, None),
    };
    let mut stopped = None;

    let mut splitter = capture::LineSplitter::default();
    let mut emit = |line: String| on_event(RunEvent::Line(name.clone(), line));
    let limit = def.timeout.unwrap_or(opts.default_timeout);
    let mut open = true;
    let outcome = {
        let mut waiting = pin!(tree.wait(limit));
        loop {
            let watched = stop.is_some();
            // Without a watcher this never resolves, nor does it once the watcher has ended.
            let told = async {
                match stop.as_mut() {
                    Some(stop) => stop.await.ok(),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                outcome = &mut waiting => break outcome,
                why = told, if watched && stopped.is_none() => match why {
                    Some(why) => {
                        stopped = Some(why);
                        break Outcome::Stopped;
                    }
                    None => stop = None,
                },
                chunk = chunks.recv(), if open => match chunk {
                    Some(c) => splitter.push(&c, &mut emit),
                    None => open = false,
                },
            }
        }
    };
    if stopped.is_some() {
        tree.kill();
    }
    // The process is gone. Take what is still in the pipe, but not forever.
    if open {
        let drain = async {
            while let Some(c) = chunks.recv().await {
                splitter.push(&c, &mut emit);
            }
        };
        // If this times out, a grandchild still holds the pipe; the kill below ends it.
        let _ = tokio::time::timeout(DRAIN_GRACE, drain).await;
    }
    let seen = watcher.map(Watcher::finish).unwrap_or_default();
    // The leader has exited (or was killed): whatever it left in its group goes now.
    tree.clear();
    let unterminated = splitter.pending();
    splitter.finish(&mut emit);
    let mut ended = Ended {
        seen,
        signal: None,
        stopped,
        lost: lost.take(),
    };
    // Our own notes go to the log as well as to the events.
    let note = |message: String| {
        use std::io::Write;
        if let Some(f) = log_for_errors.as_ref() {
            let mut f = f;
            let _ = if unterminated {
                write!(f, "\n{message}\n")
            } else {
                writeln!(f, "{message}")
            };
        }
        on_event(RunEvent::Line(name.clone(), message));
    };
    for line in tree.ended() {
        note(line);
    }

    let exec = match outcome {
        Outcome::Exited {
            code,
            success,
            signal,
        } => {
            ended.signal = signal;
            finish(
                if success {
                    CheckStatus::Passed
                } else {
                    CheckStatus::Failed
                },
                code,
            )
        }
        Outcome::Stopped => {
            note(match stopped {
                Some(Stopped::OwnLimit) => {
                    "preci: stopped, because it needed more than its own `memory` in .preci.yml."
                        .to_string()
                }
                _ => "preci: stopped, because this computer was running out of memory.".to_string(),
            });
            finish(CheckStatus::Failed, None)
        }
        Outcome::TimedOut => {
            note(format!(
                "preci: killed after the {}s timeout. Raise `timeout` for this check in .preci.yml if it needs longer.",
                limit.as_secs()
            ));
            finish(CheckStatus::TimedOut, None)
        }
        Outcome::WaitFailed(e) => {
            note(format!("preci: lost track of the process: {e}"));
            finish(CheckStatus::Failed, None)
        }
    };
    (exec.0, ended)
}
