//! One line about how far a run is, in `<run dir>/progress.txt`. Whoever waits for the run shows
//! it as a sign of life: `preci wait`, and the command that a coding agent waits for.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use preci_core::report::CheckStatus;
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
                self.keep(done);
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

pub(crate) fn finished(run_dir: &Path) -> Finished {
    let mut finished = Finished::default();
    let text = std::fs::read_to_string(run_dir.join(FINISHED)).unwrap_or_default();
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
    finished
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
        for (name, why) in &self.waiting {
            line.push_str(&format!("; {name}: {why}"));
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
        let started = Instant::now();
        let every = quiet();
        let thread = std::thread::spawn(move || {
            while matches!(ended.recv_timeout(every), Err(RecvTimeoutError::Timeout)) {
                let how_far = line_of(&dir).map_or_else(String::new, |l| format!(": {l}"));
                eprintln!(
                    "preci: run {id} is still going after {}s{how_far}",
                    started.elapsed().as_secs()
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
