//! Lifts a check to normal priority when Windows gives it next to no processor time.
//!
//! A low priority is no smaller share on Windows. While programs with normal priority want every
//! processor, the check waits, but for a short boost every few seconds. On battery that happens
//! early, because Windows then uses only some of the processors. On other systems `nice` is a share.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use process_wrap::tokio::JobObjectHandle;

use crate::win32;

/// Long enough for a slow start or a wait for the disk, and short beside any time limit.
const WINDOW: Duration = Duration::from_secs(10);

/// The one rule: a check starves when it got less than a quarter of a processor for each of its
/// processes that ran at all. No more of them count than the computer has processors.
fn starves(used: Duration, over: Duration, ran: usize, processors: usize) -> bool {
    let wanted = ran.clamp(1, processors.max(1));
    used.as_secs_f64() < over.as_secs_f64() * wanted as f64 / 4.0
}

/// How much processor time a job has got up to one moment.
struct Mark {
    at: Instant,
    used: Duration,
    /// By process. Those that only wait for another one don't move.
    cycles: HashMap<u32, u64>,
}

impl Mark {
    fn now(job: &JobObjectHandle) -> Option<Mark> {
        Some(Mark {
            at: Instant::now(),
            used: win32::job_time(job)?,
            cycles: win32::job_cycles(job),
        })
    }

    fn starved_since(&self, before: &Mark) -> bool {
        let moved = |(id, cycles): &(&u32, &u64)| before.cycles.get(id) != Some(cycles);
        let ran = self.cycles.iter().filter(moved).count();
        starves(
            self.used.saturating_sub(before.used),
            self.at.duration_since(before.at),
            ran,
            crate::machine::cores(),
        )
    }
}

pub(crate) struct Pace {
    job: JobObjectHandle,
    last: Option<Mark>,
    lifted: bool,
}

impl Pace {
    pub fn new(job: JobObjectHandle) -> Pace {
        let last = Mark::now(&job);
        Pace {
            job,
            last,
            lifted: false,
        }
    }

    /// Cheap until the window is over. A lifted check stays so.
    pub fn look(&mut self) {
        let waits = |last: &Mark| last.at.elapsed() < WINDOW;
        if self.lifted || self.last.as_ref().is_some_and(waits) {
            return;
        }
        let now = Mark::now(&self.job);
        if let (Some(now), Some(last)) = (&now, &self.last)
            && now.starved_since(last)
        {
            self.lifted = win32::lift_job(&self.job);
        }
        self.last = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quarter_of_a_processor_for_each_process_is_enough() {
        let starves = |ms, ran, processors| {
            super::starves(Duration::from_millis(ms), WINDOW, ran, processors)
        };
        // `npm ci` beside other builds: 0.05 s in 10 s.
        assert!(starves(50, 1, 22));
        assert!(starves(0, 0, 22));
        assert!(!starves(2_500, 1, 22));
        // Eight workers with one processor between them, and with four.
        assert!(starves(10_000, 8, 22));
        assert!(!starves(40_000, 8, 22));
        // Nobody can get more than the computer has.
        assert!(!starves(40_000, 50, 4));
        assert!(starves(9_000, 50, 4));
    }
}
