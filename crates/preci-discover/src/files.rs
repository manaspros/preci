//! Reads the files of the repo, and remembers what could not be read.
//!
//! Most readers of this crate ask "is it surely this?" and go on with less when there is no answer: a
//! check whose script nobody can read is only offered. A file that is locked for a moment must not do
//! that to a check, so [`unread`] turns it into an error at the end of the discovery.

use std::cell::RefCell;
use std::io::{Error, ErrorKind, Read as _};
use std::path::Path;

use preci_core::git::Repo;

use crate::DiscoverError;

thread_local! {
    static UNREAD: RefCell<Vec<(String, Error)>> = RefCell::default();
}

pub(crate) fn forget() {
    UNREAD.take();
}

/// Whether everything could be read since [`forget`].
pub(crate) fn all_read() -> bool {
    UNREAD.with_borrow(Vec::is_empty)
}

/// Does `work` for each of `parts` on a thread of its own. What could not be read there counts here.
pub(crate) fn on_threads<P: Send, T: Send>(
    parts: impl Iterator<Item = P>,
    work: impl Fn(P) -> T + Sync,
) -> Vec<T> {
    let work = &work;
    std::thread::scope(|scope| {
        let start = |part| scope.spawn(move || (work(part), UNREAD.take()));
        let started: Vec<_> = parts.map(start).collect();
        let ended = started.into_iter().map(|part| {
            let (done, unread) = part.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
            UNREAD.with_borrow_mut(|all| all.extend(unread));
            done
        });
        ended.collect()
    })
}

/// `rel` could not be read, or not be asked about.
pub(crate) fn note(rel: &str, why: Error) {
    UNREAD.with_borrow_mut(|all| all.push((rel.to_string(), why)));
}

/// The same error once more.
pub(crate) fn same(e: &Error) -> Error {
    let of_system = e.raw_os_error().map(Error::from_raw_os_error);
    of_system.unwrap_or_else(|| Error::new(e.kind(), e.to_string()))
}

/// Nothing of that name is there, or nothing can have such a name.
fn is_missing(e: &Error) -> bool {
    use ErrorKind::{InvalidFilename, InvalidInput, NotADirectory, NotFound};
    matches!(
        e.kind(),
        NotFound | NotADirectory | InvalidInput | InvalidFilename
    )
}

/// The bytes of a file with at most `most` of them. `None` when it is missing, bigger or a folder.
pub(crate) fn bytes(root: &Path, rel: &str, most: Option<u64>) -> Result<Option<Vec<u8>>, Error> {
    let path = root.join(rel);
    let read = || {
        let there = std::fs::metadata(&path)?;
        if !there.is_file() || most.is_some_and(|most| there.len() > most) {
            return Ok(None);
        }
        std::fs::read(&path).map(Some)
    };
    read().or_else(|e| match is_missing(&e) {
        true => Ok(None),
        false => Err(e),
    })
}

/// The text of a file, see [`bytes`]. `None` also when it is no UTF-8 or can't be read.
pub(crate) fn text(root: &Path, rel: &str, most: Option<u64>) -> Option<String> {
    let bytes = bytes(root, rel, most).unwrap_or_else(|e| {
        note(rel, e);
        None
    });
    let text = String::from_utf8(bytes?).ok()?;
    Some(text.trim_start_matches('\u{feff}').to_string())
}

/// The first bytes of a file. `None` when it can't be read.
pub(crate) fn start(root: &Path, rel: &str, most: u64) -> Option<Vec<u8>> {
    let mut head = vec![];
    let file = std::fs::File::open(root.join(rel));
    match file.and_then(|f| f.take(most).read_to_end(&mut head)) {
        Ok(_) => Some(head),
        Err(e) => {
            note(rel, e);
            None
        }
    }
}

/// What is in a folder, and whether that is all of it.
pub(crate) fn entries(root: &Path, folder: &str) -> (Vec<std::fs::DirEntry>, bool) {
    let mut all = true;
    let mut found = vec![];
    let mut failed = |e: Error| {
        all = false;
        if !is_missing(&e) {
            note(folder, e);
        }
    };
    match std::fs::read_dir(root.join(folder)) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) => found.push(entry),
                    Err(e) => failed(e),
                }
            }
        }
        Err(e) => failed(e),
    }
    (found, all)
}

/// An error when something could not be read that belongs to the repo: git has it, or would add it.
/// The data folder of a database is often closed to everybody else, and it says nothing about checks.
pub(crate) fn unread(repo: &Repo) -> Result<(), DiscoverError> {
    // More than a command line takes would not fit.
    const AT_ONCE: usize = 100;
    let mut all = UNREAD.take();
    all.sort_by(|(a, _), (b, _)| a.cmp(b));
    all.dedup_by(|(a, _), (b, _)| a == b);
    while !all.is_empty() {
        let rest = all.split_off(all.len().min(AT_ONCE));
        let paths = all.iter().map(|(rel, _)| match rel.as_str() {
            "" => ".".to_string(),
            rel => format!(":(top,literal){rel}"),
        });
        let mut args = vec!["ls-files", "-z", "-c", "-o", "--exclude-standard", "--"];
        let paths: Vec<String> = paths.collect();
        args.extend(paths.iter().map(String::as_str));
        // When git can't tell, it counts.
        let of_repo = repo
            .look(&args)
            .map(|out| String::from_utf8_lossy(&out).into_owned());
        let has = |rel: &str| {
            let below = format!("{}/", rel.trim_end_matches('/'));
            of_repo.as_ref().is_ok_and(|names| {
                let mut names = names.split('\0').filter(|n| !n.is_empty());
                names.any(|n| rel.is_empty() || n == rel || n.starts_with(&below))
            })
        };
        let counts = match &of_repo {
            Ok(names) if names.is_empty() => None,
            Ok(_) => Some(all.iter().position(|(rel, _)| has(rel)).unwrap_or(0)),
            Err(_) => Some(0),
        };
        if let Some(at) = counts {
            let (path, source) = all.swap_remove(at);
            let path = if path.is_empty() { ".".into() } else { path };
            return Err(DiscoverError::Io { path, source });
        }
        all = rest;
    }
    Ok(())
}
