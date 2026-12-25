//! Whether the process of a run still lives. It holds a lock on `<run dir>/alive` until the run is
//! done. The system frees the lock however the process ends, so a killed run is not waited for.

use preci_core::lock::LockFile;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

const FILE: &str = "alive";
/// Between making the file and locking it, a run looks as if it were gone.
const LOOK_AGAIN: Duration = Duration::from_millis(150);

/// What this process holds.
static HELD: Mutex<Option<HashMap<PathBuf, LockFile>>> = Mutex::new(None);

/// Say that this process does the run in `run_dir`, which has to exist.
pub(crate) fn hold(run_dir: &Path) {
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    let held = held.get_or_insert_default();
    if held.contains_key(run_dir) {
        return;
    }
    let open = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(run_dir.join(FILE));
    if let Ok(file) = open.map(LockFile::new)
        && file.lock().is_ok()
    {
        held.insert(run_dir.to_path_buf(), file);
    }
}

pub(crate) fn release(run_dir: &Path) {
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(held) = held.as_mut() {
        held.remove(run_dir);
    }
}

/// True when the run ended without a result: it was killed, or the computer went down.
pub(crate) fn is_gone(run_dir: &Path) -> bool {
    let free = || {
        // It writes `done` before it lets go, so look for that last.
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(run_dir.join(FILE))
            .is_ok_and(|file| LockFile::new(file).try_lock_shared().is_ok())
            && !run_dir.join("done").exists()
    };
    free() && {
        std::thread::sleep(LOOK_AGAIN);
        free()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_is_gone_when_its_lock_is_free_and_it_left_no_result() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        assert!(!is_gone(dir), "it may be about to start");
        hold(dir);
        assert!(!is_gone(dir));
        release(dir);
        assert!(is_gone(dir));
        std::fs::write(dir.join("done"), "0").unwrap();
        assert!(!is_gone(dir));
    }

    /// On macOS and Linux every program that preci starts has it for a moment, until it runs.
    #[test]
    fn a_copy_of_the_open_file_elsewhere_keeps_no_run_alive() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        hold(dir);
        let copy = {
            let held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
            held.as_ref().unwrap()[dir].try_clone().unwrap()
        };
        release(dir);
        assert!(is_gone(dir));
        drop(copy);
    }
}
