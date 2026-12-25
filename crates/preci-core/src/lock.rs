//! A lock on a file that ends when its holder lets go of it.
//!
//! Closing the file does not do that on macOS and Linux. The lock belongs to the open file, and a
//! program that another thread is just starting has a copy of it until it runs. So a lock that is
//! only closed can stay held for a moment, and the next one to ask is told to wait, or takes its
//! holder for alive. An explicit unlock ends it for every copy.

use std::fs::File;
use std::ops::Deref;

/// A file to lock. Lock it with the methods of [`File`]; dropping it unlocks it.
pub struct LockFile(File);

impl LockFile {
    pub fn new(file: File) -> LockFile {
        LockFile(file)
    }
}

impl Deref for LockFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        // Fails when nothing was locked, and on closing the file the system lets go anyway.
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn open(path: &Path) -> LockFile {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .unwrap();
        LockFile::new(file)
    }

    #[test]
    fn a_copy_of_the_open_file_does_not_keep_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let held = open(&path);
        held.try_lock().unwrap();
        let copy = held.try_clone().unwrap();
        assert!(open(&path).try_lock().is_err(), "it is held");
        drop(held);
        open(&path).try_lock().expect("its holder let go");
        drop(copy);
    }

    /// Every program that starts has a copy of the open file for a moment.
    #[cfg(unix)]
    #[test]
    fn a_lock_is_free_at_once_while_programs_start() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        std::process::Command::new("true").status().unwrap();
                    }
                });
            }
            let refused = (0..200)
                .filter(|_| {
                    let first = open(&path);
                    let took = first.try_lock().is_ok();
                    drop(first);
                    !took || open(&path).try_lock().is_err()
                })
                .count();
            // Stop the threads before the assert: the scope waits for them.
            done.store(true, Ordering::Relaxed);
            assert_eq!(refused, 0, "rounds in which a lock was still held");
        });
    }
}
