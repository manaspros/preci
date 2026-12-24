//! Writing a file so that a reader sees the old content or the new one, never half of it.

use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

/// Renames tried before giving up: waits of 10, 20, ... 640 ms between them.
const RENAME_ATTEMPTS: u32 = 8;

/// Put `contents` in `dest`, replacing what is there and creating its folder when needed. The
/// data goes to a temporary file in the same folder first, which is then renamed.
///
/// On Windows a file can be held open for a moment by a virus scanner or a search indexer that did
/// not allow deleting it. Renaming it, or renaming over it, then fails with an error that goes
/// away by itself, so the rename is tried again for about a second.
pub fn write(dest: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let dir = dest
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the path has no folder"))?;
    fs::create_dir_all(dir)?;
    let tmp = temporary(dir);
    let result = fs::write(&tmp, contents).and_then(|()| retry(dest, || fs::rename(&tmp, dest)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Unique among the writers of this machine: a thread writes one file at a time.
fn temporary(dir: &Path) -> PathBuf {
    dir.join(format!(
        ".tmp-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ))
}

/// Like [`write`], for a file that belongs to the user: it stays the same file. A link still leads
/// to it, and it keeps its permissions and its owner. A file that is read-only is not replaced.
///
/// Where that can't be done with a new file, because the old one has a second name or another owner
/// or because the folder allows no new files, the bytes are written into the old one.
pub fn write_users(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let contents = contents.as_ref();
    let dest = end_of_links(path)?;
    let old = match fs::metadata(&dest) {
        Ok(old) => old,
        Err(e) if e.kind() == ErrorKind::NotFound => return write(&dest, contents),
        Err(e) => return Err(e),
    };
    if old.permissions().readonly() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "the file is read-only",
        ));
    }
    let tmp = temporary(dest.parent().unwrap_or(Path::new("")));
    let replaced = copy_with(&dest, &tmp, contents).and_then(|()| {
        if !same_file_but_for_its_text(&old, &tmp)? {
            return Err(ErrorKind::PermissionDenied.into());
        }
        retry(&dest, || fs::rename(&tmp, &dest))
    });
    let Err(e) = replaced else {
        return Ok(());
    };
    let _ = fs::remove_file(&tmp);
    match e.kind() {
        // Another program holds it, or it is mounted by itself.
        ErrorKind::PermissionDenied | ErrorKind::ResourceBusy | ErrorKind::CrossesDevices => {
            fs::write(&dest, contents)
        }
        // On a full disk that would destroy the old text.
        _ => Err(e),
    }
}

/// A copy has the permissions of `from` from the start, so nobody else can read it meanwhile.
fn copy_with(from: &Path, to: &Path, contents: &[u8]) -> io::Result<()> {
    fs::copy(from, to)?;
    let mut file = fs::File::options().write(true).truncate(true).open(to)?;
    file.write_all(contents)?;
    file.sync_all()
}

#[cfg(unix)]
fn same_file_but_for_its_text(old: &fs::Metadata, new: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let new = fs::metadata(new)?;
    Ok(old.nlink() == 1 && (old.uid(), old.gid()) == (new.uid(), new.gid()))
}

#[cfg(not(unix))]
fn same_file_but_for_its_text(_old: &fs::Metadata, _new: &Path) -> io::Result<bool> {
    Ok(true)
}

/// The file that `path` leads to, also when there is none yet.
fn end_of_links(path: &Path) -> io::Result<PathBuf> {
    let mut at = path.to_path_buf();
    for _ in 0..40 {
        if !at.is_symlink() {
            return Ok(at);
        }
        let to = fs::read_link(&at)?;
        at = at.parent().unwrap_or(Path::new("")).join(to);
    }
    Err(io::Error::new(
        ErrorKind::InvalidInput,
        "the link leads back to itself",
    ))
}

fn retry(to: &Path, mut rename: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut wait = Duration::from_millis(10);
    let mut attempt = 1;
    loop {
        match rename() {
            // A folder in the way does not go away, and elsewhere no error does.
            Err(e) if !cfg!(windows) || attempt >= RENAME_ATTEMPTS || to.is_dir() => return Err(e),
            Err(_) => {
                std::thread::sleep(wait);
                wait *= 2;
                attempt += 1;
            }
            Ok(()) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn creates_the_folder_and_replaces_the_file() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("a").join("f");
        write(&dest, "one").unwrap();
        write(&dest, "two").unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "two");
        assert_eq!(names(dest.parent().unwrap()), ["f"]);
    }

    /// The other program lets go only once a rename has failed, so this does not depend on time.
    #[cfg(windows)]
    #[test]
    fn a_briefly_held_file_is_renamed_after_all() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let (tmp, dest) = (root.path().join("tmp"), root.path().join("f"));
        // FILE_SHARE_READ | FILE_SHARE_WRITE, deliberately without FILE_SHARE_DELETE.
        let mut holder = Some(
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(0x1 | 0x2)
                .open(&tmp)
                .unwrap(),
        );
        let mut failed = 0;
        retry(&dest, || {
            fs::rename(&tmp, &dest).inspect_err(|_| {
                failed += 1;
                holder = None;
            })
        })
        .unwrap();
        assert!(failed > 0, "the file was not held");
        assert_eq!(names(root.path()), ["f"]);
    }

    #[test]
    fn a_file_of_the_user_is_replaced_unless_it_is_read_only() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("f");
        write_users(&file, "one").unwrap();
        write_users(&file, "two").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
        let old = fs::metadata(&file).unwrap().permissions();
        let mut fixed = old.clone();
        fixed.set_readonly(true);
        fs::set_permissions(&file, fixed).unwrap();
        assert!(write_users(&file, "three").is_err());
        fs::set_permissions(&file, old).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
        assert_eq!(names(root.path()), ["f"]);
    }

    /// Then the text goes into the old file.
    #[cfg(windows)]
    #[test]
    fn a_file_that_stays_held_is_written_after_all() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("f");
        fs::write(&file, "one").unwrap();
        let _held = fs::File::options()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(&file)
            .unwrap();
        write_users(&file, "two").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
        assert_eq!(names(root.path()), ["f"]);
    }

    #[test]
    fn a_failed_write_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("f");
        fs::create_dir_all(dest.join("x")).unwrap();
        assert!(write(&dest, "one").is_err());
        assert_eq!(names(root.path()), ["f"]);
    }
}
