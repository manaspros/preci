//! One line about how far a run is, in `<run dir>/progress.txt`. Whoever waits for the run shows
//! it as a sign of life: `preci wait`, and the command that a coding agent waits for.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use preci_core::report::CheckStatus;
use preci_runner::RunEvent;

const FILE: &str = "progress.txt";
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
}

impl Progress {
    /// `total`: the checks that will run.
    pub(super) fn new(run_dir: &Path, total: usize) -> Progress {
        Progress {
            file: run_dir.join(FILE),
            state: Mutex::new(State {
                total,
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
                s.waiting.remove(&done.name);
                s.running.remove(&done.name);
                if !matches!(done.status, CheckStatus::Skipped(_)) {
                    s.done += 1;
                }
            }
            RunEvent::Line(..) => return,
        }
        let _ = std::fs::write(&self.file, s.line());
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
        for (name, why) in &self.waiting {
            match why.starts_with("waiting for memory") {
                true => for_memory.push(name.as_str()),
                false => line.push_str(&format!("; {name}: {why}")),
            }
        }
        match for_memory.len() {
            0 => {}
            n @ 1..=3 => line.push_str(&format!(
                "; {n} waiting for memory: {}",
                for_memory.join(", ")
            )),
            n => line.push_str(&format!("; {n} waiting for memory")),
        }
        let idle = self.running.is_empty() && self.waiting.is_empty();
        if idle && self.total > 0 && self.done >= self.total {
            line.push_str(", now: evals, second tries, base run, guard and saving");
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
        let thread = std::thread::spawn(move || {
            while matches!(ended.recv_timeout(every), Err(RecvTimeoutError::Timeout)) {
                let how_far = line_of(&dir).map_or_else(String::new, |l| format!(": {l}"));
                eprintln!(
                    "preci: run {id} is still going after {}s{how_far}",
                    age(&dir).as_secs()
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

/// How long ago the run in `run_dir` started. Zero when that can't be told.
fn age(run_dir: &Path) -> Duration {
    std::fs::metadata(run_dir.join("started"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let started = std::fs::File::create(dir.path().join("started")).unwrap();
        let before = std::time::SystemTime::now() - Duration::from_secs(100);
        started.set_modified(before).unwrap();
        assert!(age(dir.path()) >= Duration::from_secs(100));
        assert!(age(&dir.path().join("none")) < Duration::from_secs(100));
    }
}
