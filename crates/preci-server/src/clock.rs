//! Time, in Unix seconds, so that tests can move it.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub trait Clock: Any + Send + Sync {
    fn now(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs() as i64)
    }
}

/// The clock of the program. A debug build can be moved by a test: `PRECI_TEST_CLOCK_FILE` names a
/// file that holds the number of seconds to add. Release builds don't read the variable.
pub fn program_clock() -> Arc<dyn Clock> {
    #[cfg(debug_assertions)]
    if let Some(file) = std::env::var_os("PRECI_TEST_CLOCK_FILE").filter(|file| !file.is_empty()) {
        return Arc::new(MovedClock(file.into()));
    }
    Arc::new(SystemClock)
}

/// The system's time plus the seconds in a file, read each time. A missing file adds nothing.
#[cfg(debug_assertions)]
struct MovedClock(std::path::PathBuf);

#[cfg(debug_assertions)]
impl Clock for MovedClock {
    fn now(&self) -> i64 {
        let ahead = std::fs::read_to_string(&self.0)
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok());
        SystemClock.now() + ahead.unwrap_or(0)
    }
}

/// Stands still until a test moves it.
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn new(now: i64) -> Self {
        Self(AtomicI64::new(now))
    }

    pub fn advance(&self, seconds: i64) {
        self.0.fetch_add(seconds, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}
