//! Putting a program or a script on the disk that a test starts afterwards.
//!
//! Linux refuses to start a file that some process has open for writing ("Text file busy"). Tests
//! run on many threads, and a child that another thread forks has a copy of every open handle
//! until its `exec`. So on Unix the test process never holds a handle that writes such a file:
//! `cp` does, in a process of its own that has ended before the test goes on.

use std::fs;
use std::path::Path;

/// Copies the program `from` to `to`, with its permissions.
///
/// Panics when that fails: this is test support.
pub fn install_program(from: impl AsRef<Path>, to: impl AsRef<Path>) {
    let (from, to) = (from.as_ref(), to.as_ref());
    #[cfg(windows)]
    fs::copy(from, to)
        .unwrap_or_else(|e| panic!("copy {} to {}: {e}", from.display(), to.display()));
    #[cfg(unix)]
    {
        copy_in_a_child(from, to);
        let permissions = fs::metadata(from)
            .unwrap_or_else(|e| panic!("read {}: {e}", from.display()))
            .permissions();
        fs::set_permissions(to, permissions)
            .unwrap_or_else(|e| panic!("set the permissions of {}: {e}", to.display()));
    }
}

/// Writes the script `text` to `path` and makes it executable. Folders that are missing are made.
///
/// Panics when that fails: this is test support.
pub fn write_program(path: impl AsRef<Path>, text: impl AsRef<str>) {
    let (path, text) = (path.as_ref(), text.as_ref());
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).unwrap_or_else(|e| panic!("create {}: {e}", folder.display()));
    }
    #[cfg(windows)]
    fs::write(path, text).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let name = path
            .file_name()
            .unwrap_or_else(|| panic!("no file name in {}", path.display()));
        // Nothing ever starts this file, so a handle on it does no harm.
        let draft = path.with_file_name(format!(".{}.writing", name.to_string_lossy()));
        fs::write(&draft, text).unwrap_or_else(|e| panic!("write {}: {e}", draft.display()));
        copy_in_a_child(&draft, path);
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("make {} executable: {e}", path.display()));
        fs::remove_file(&draft).unwrap_or_else(|e| panic!("remove {}: {e}", draft.display()));
    }
}

#[cfg(unix)]
fn copy_in_a_child(from: &Path, to: &Path) {
    // A new file each time: a handle that wrote the old one may still be open in some child.
    match fs::remove_file(to) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("remove {}: {e}", to.display()),
    }
    let out = std::process::Command::new("cp")
        .arg("--")
        .arg(from)
        .arg(to)
        .output()
        .unwrap_or_else(|e| panic!("run cp: {e}"));
    assert!(
        out.status.success(),
        "cp {} {}: {}",
        from.display(),
        to.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_written_and_copied_over_an_older_one() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("sub").join("script");
        let copy = dir.path().join("copy");
        for text in ["first\n", "second\n"] {
            write_program(&script, text);
            install_program(&script, &copy);
            assert_eq!(fs::read_to_string(&script).unwrap(), text);
            assert_eq!(fs::read_to_string(&copy).unwrap(), text);
        }
        let names: Vec<_> = fs::read_dir(script.parent().unwrap()).unwrap().collect();
        assert_eq!(names.len(), 1, "{names:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_new_program_starts_while_other_threads_start_programs() {
        use std::process::Command;
        use std::sync::atomic::{AtomicBool, Ordering};

        /// Ends the other threads, after a panic too.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("script");
        let copy = dir.path().join("copy");
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        assert!(Command::new("true").status().unwrap().success());
                    }
                });
            }
            let _stop = Stop(&done);
            for round in 0..200 {
                write_program(&script, "#!/bin/sh\nexit 0\n");
                install_program(&script, &copy);
                for program in [&script, &copy] {
                    let status = Command::new(program)
                        .status()
                        .unwrap_or_else(|e| panic!("round {round}, {}: {e}", program.display()));
                    assert!(status.success(), "round {round}: {status}");
                }
            }
        });
    }
}
