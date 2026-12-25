//! Reading once more what could not be read.

use std::time::Duration;

/// How long [`again`] waits.
pub const PAUSE: Duration = Duration::from_millis(250);

/// `read`, and once more after a short pause if it failed: a virus scanner, a backup or another git
/// holds a file for a moment only.
pub fn again<T, E>(mut read: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    read().or_else(|_| {
        std::thread::sleep(PAUSE);
        read()
    })
}
