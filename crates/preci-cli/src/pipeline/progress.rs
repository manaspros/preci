//! One line about how far a run is, in `<run dir>/progress.txt`. Whoever waits for the run shows
//! it as a sign of life: `preci wait`, and the command that a coding agent waits for.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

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
