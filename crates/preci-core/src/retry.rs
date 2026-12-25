//! Reading once more what could not be read.

use std::time::Duration;

/// How long [`again`] waits.
pub const PAUSE: Duration = Duration::from_millis(250);

/// `read`, and once more after a short pause if it failed: a virus scanner, a backup or another git
/// holds a file for a moment only.
pub fn again<T, E>(read: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    again_unless(|_| false, read)
}

/// [`again`], but not after an error that says it was tried a second time already.
pub fn again_unless<T, E>(
    tried: impl Fn(&E) -> bool,
    mut read: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    read().or_else(|e| {
        if tried(&e) {
            return Err(e);
        }
        std::thread::sleep(PAUSE);
        read()
    })
}
