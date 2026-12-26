//! One line about how far a run is, in `<run dir>/progress.txt`. Whoever waits for the run shows
//! it as a sign of life: `preci wait`, and the command that a coding agent waits for.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use preci_core::report::{CheckStatus, SkipReason};
use preci_runner::{CheckExecution, RunEvent};

const FILE: &str = "progress.txt";
/// One line for each check that is done: `failed` or `done`, a tab, and its name. A later line with
/// `old` says that the base fails in the same way.
const FINISHED: &str = "finished.txt";
/// How long nothing may be heard of a run.
pub(crate) const QUIET: Duration = Duration::from_secs(30);

pub(super) struct Progress {
    file: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    total: usize,
    done: usize,
    running: BTreeMap<String, String>,
    waiting: BTreeMap<String, String>,
    /// The checks on build hosts, until they have answered.
    hosts: Vec<String>,
}

impl Progress {
    /// `total`: the checks that will run here. `hosts`: those that build hosts run.
    pub(super) fn new(run_dir: &Path, total: usize, hosts: Vec<String>) -> Progress {
        Progress {
            file: run_dir.join(FILE),
            state: Mutex::new(State {
                total,
                hosts,
                ..State::default()
            }),
        }
    }

    pub(super) fn hear(&self, event: &RunEvent) {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match event {
            RunEvent::Started(name) => {
                s.waiting.remove(name);
                s.running.insert(name.clone(), clock());
            }
            RunEvent::Waiting(name, why) => {
                s.running.remove(name);
                s.waiting.insert(name.clone(), why.clone());
            }
            RunEvent::Finished(done) => {
                self.keep(done);
                s.waiting.remove(&done.name);
                s.running.remove(&done.name);
                // One that a failed check held back was to run, so it is done too.
                if !matches!(done.status, CheckStatus::Skipped(why) if why != SkipReason::DependencyFailed)
                {
                    s.done += 1;
                }
            }
            RunEvent::Line(..) => return,
        }
        let _ = std::fs::write(&self.file, s.line());
    }

    pub(super) fn hosts_done(&self) {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !s.hosts.is_empty() {
            s.hosts.clear();
            let _ = std::fs::write(&self.file, s.line());
        }
    }

    /// The failure of `check` is not from this change.
    pub(super) fn old(&self, check: &str) {
        self.note("old", check);
    }

    /// For whoever can't wait until the report is there.
    fn keep(&self, done: &CheckExecution) {
        if done.unfinished() {
            return;
        }
        let shortage = done
            .resources
            .as_ref()
            .is_some_and(|r| r.shortage.is_some());
        let failed = matches!(done.status, CheckStatus::Failed | CheckStatus::TimedOut);
        let word = if failed && !shortage {
            "failed"
        } else {
            "done"
        };
        self.note(word, &done.name);
    }

    fn note(&self, word: &str, check: &str) {
        use std::io::Write;
        let file = self.file.with_file_name(FINISHED);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file);
        if let Ok(mut file) = file {
            let _ = file.write_all(format!("{word}\t{check}\n").as_bytes());
        }
    }
}

/// The checks of a run that are done, and those of them that failed and are not known to be old. A
/// failure may still turn out to be flaky or old: only the report says that.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Finished {
    pub all: Vec<String>,
    pub failed: Vec<String>,
}

/// Without the file none is done yet.
pub(crate) fn finished(run_dir: &Path) -> std::io::Result<Finished> {
    let mut finished = Finished::default();
    let file = run_dir.join(FINISHED);
    let text = preci_core::retry::again(|| match std::fs::read_to_string(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        read => read,
    })?;
    for (word, name) in text.lines().filter_map(|l| l.split_once('\t')) {
        if word == "old" {
            finished.failed.retain(|failed| failed != name);
            continue;
        }
        finished.all.push(name.to_string());
        if word == "failed" {
            finished.failed.push(name.to_string());
        }
    }
    Ok(finished)
}

/// While it is held, the line of a run that waits for run `other` says so. Such a run has no
/// checks of its own to count.
pub(super) struct WaitsFor {
    run_dir: PathBuf,
}

impl WaitsFor {
    pub(super) fn run(run_dir: PathBuf, other: &str) -> WaitsFor {
        let _ = std::fs::create_dir_all(&run_dir);
        let line = format!("waits for run {other}, which checks the same commit");
        let _ = std::fs::write(run_dir.join(FILE), line);
        WaitsFor { run_dir }
    }
}

impl Drop for WaitsFor {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.run_dir.join(FILE));
        // Only if there is nothing else in it: it is not a run then.
        let _ = std::fs::remove_dir(&self.run_dir);
    }
}

/// The time of day in UTC, which needs no knowledge of time zones to read.
fn clock() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!("{:02}:{:02} UTC", now.hour(), now.minute())
}

impl State {
    fn line(&self) -> String {
        let mut line = format!(
            "{} of {} checks done",
            self.done.min(self.total),
            self.total
        );
        let running: Vec<String> = self
            .running
            .iter()
            .map(|(name, since)| format!("{name} (since {since})"))
            .collect();
        if !running.is_empty() {
            line.push_str(&format!(", running: {}", running.join(", ")));
        }
        // They differ only in their place in line, and there can be dozens. `preci status` has them.
        let mut for_memory = Vec::new();
        let mut cores = 0;
        for (name, why) in &self.waiting {
            let core = why.starts_with("waiting for a free core");
            cores += usize::from(core);
            match core || why.starts_with("waiting for memory") {
                true => for_memory.push(name.as_str()),
                false => line.push_str(&format!("; {name}: {why}")),
            }
        }
        // They are of one kind, unless memory and cores are both short.
        let what = match cores == for_memory.len() {
            true => "a free core",
            false => "memory",
        };
        match for_memory.len() {
            0 => {}
            // One line has room for what holds the memory.
            1 => {
                let name = for_memory[0];
                line.push_str(&format!("; {name}: {}", self.waiting[name]));
            }
            n @ 2..=3 => line.push_str(&format!(
                "; {n} waiting for {what}: {}",
                for_memory.join(", ")
            )),
            n => line.push_str(&format!("; {n} waiting for {what}")),
        }
        let idle = self.running.is_empty() && self.waiting.is_empty();
        if idle && self.done >= self.total {
            if !self.hosts.is_empty() {
                line.push_str(&format!(", on build hosts: {}", self.hosts.join(", ")));
            } else if self.total > 0 {
                line.push_str(", now: evals, second tries, base run, guard and saving");
            }
        }
        line
    }
}

pub(crate) fn line_of(run_dir: &Path) -> Option<String> {
    std::fs::read_to_string(run_dir.join(FILE)).ok()
}

/// Prints a line to stderr every half minute until it is dropped.
pub(crate) struct SignOfLife {
    end: Option<Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SignOfLife {
    pub(crate) fn of(run_dir: &Path, id: &str) -> SignOfLife {
        let (end, ended) = channel();
        let (dir, id) = (run_dir.to_path_buf(), id.to_string());
        let every = quiet();
        let began = Instant::now();
        let mut shown = Duration::ZERO;
        let thread = std::thread::spawn(move || {
            while matches!(ended.recv_timeout(every), Err(RecvTimeoutError::Timeout)) {
                let how_far = line_of(&dir).map_or_else(String::new, |l| format!(": {l}"));
                eprintln!(
                    "preci: run {id} is still going after {}s{how_far}",
                    seconds(&mut shown, &dir, began).as_secs()
                );
            }
        });
        SignOfLife {
            end: Some(end),
            thread: Some(thread),
        }
    }
}

impl Drop for SignOfLife {
    fn drop(&mut self) {
        drop(self.end.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn quiet() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("PRECI_TEST_QUIET_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    QUIET
}

/// How long the run in `run_dir` has been going, and never less than the wait for it that began at
/// `began`, nor than what was `shown` before: a run may not have started yet, or start anew.
fn seconds(shown: &mut Duration, run_dir: &Path, began: Instant) -> Duration {
    let run = std::fs::metadata(run_dir.join("started"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| at.elapsed().ok());
    *shown = (*shown).max(began.elapsed()).max(run.unwrap_or_default());
    *shown
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_core::report::SkipReason;
    use std::time::Instant;

    fn waiting(n: u32) -> String {
        let why = |i| format!("waiting for memory, number {i} in line, after `docs of preci`");
        let state = State {
            total: 34,
            done: 8,
            waiting: (1..=n).map(|i| (format!("t{i}"), why(i))).collect(),
            ..State::default()
        };
        state.line()
    }

    /// An agent pays for each of these lines. `preci status` has the whole list.
    #[test]
    fn many_checks_that_wait_for_memory_are_a_number() {
        assert_eq!(
            waiting(1),
            "8 of 34 checks done; t1: waiting for memory, number 1 in line, after `docs of preci`"
        );
        assert_eq!(
            waiting(3),
            "8 of 34 checks done; 3 waiting for memory: t1, t2, t3"
        );
        assert_eq!(waiting(18), "8 of 34 checks done; 18 waiting for memory");
    }

    #[test]
    fn after_the_last_check_the_line_says_what_is_left() {
        let line = |total, done| {
            let state = State {
                total,
                done,
                ..State::default()
            };
            state.line()
        };
        assert_eq!(
            line(2, 2),
            "2 of 2 checks done, now: evals, second tries, base run, guard and saving"
        );
        assert_eq!(line(2, 1), "1 of 2 checks done");
        // Nothing runs here: a build host or evals do all of it.
        assert_eq!(line(0, 0), "0 of 0 checks done");
    }

    /// `preci wait` starts later than the run does.
    #[test]
    fn the_seconds_are_those_of_the_run() {
        let dir = tempfile::tempdir().unwrap();
        started(dir.path(), 100);
        let mut shown = Duration::ZERO;
        let got = seconds(&mut shown, dir.path(), Instant::now());
        assert!(got >= Duration::from_secs(100), "{got:?}");
    }

    /// No `started` file yet, as while a run waits for another one, or a run that begins later than
    /// the wait for it.
    #[test]
    fn the_seconds_are_never_less_than_the_wait_and_never_go_back() {
        let dir = tempfile::tempdir().unwrap();
        let began = Instant::now().checked_sub(Duration::from_secs(50)).unwrap();
        let waited = Duration::from_secs(50);
        assert!(seconds(&mut Duration::default(), dir.path(), began) >= waited);
        started(dir.path(), 0);
        assert!(seconds(&mut Duration::default(), dir.path(), began) >= waited);
        let mut shown = Duration::from_secs(200);
        assert!(seconds(&mut shown, dir.path(), began) >= Duration::from_secs(200));
    }

    fn started(dir: &Path, seconds_ago: u64) {
        let file = std::fs::File::create(dir.join("started")).unwrap();
        let at = std::time::SystemTime::now() - Duration::from_secs(seconds_ago);
        file.set_modified(at).unwrap();
    }

    fn finished(name: &str, status: CheckStatus) -> RunEvent {
        RunEvent::Finished(preci_runner::CheckExecution {
            name: name.into(),
            status,
            exit_code: None,
            duration_ms: 0,
            log_path: PathBuf::new(),
            not_started: None,
            resources: None,
            alone_for: None,
        })
    }

    #[test]
    fn a_check_whose_dependency_failed_is_done_too() {
        let dir = tempfile::tempdir().unwrap();
        let progress = Progress::new(dir.path(), 2, Vec::new());
        progress.hear(&finished("a", CheckStatus::Failed));
        progress.hear(&finished(
            "b",
            CheckStatus::Skipped(SkipReason::DependencyFailed),
        ));
        let line = line_of(dir.path()).unwrap();
        assert!(line.starts_with("2 of 2 checks done, now: "), "{line}");
    }

    #[test]
    fn checks_that_still_run_on_build_hosts_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let progress = Progress::new(dir.path(), 1, vec!["e2e".into(), "gpu".into()]);
        progress.hear(&finished("a", CheckStatus::Passed));
        assert_eq!(
            line_of(dir.path()).unwrap(),
            "1 of 1 checks done, on build hosts: e2e, gpu"
        );
        progress.hosts_done();
        assert_eq!(
            line_of(dir.path()).unwrap(),
            "1 of 1 checks done, now: evals, second tries, base run, guard and saving"
        );
    }
}
