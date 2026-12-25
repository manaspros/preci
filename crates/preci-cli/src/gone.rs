//! A check that failed on a missing file which another check had there only for a moment: eslint
//! lists a file that vitest writes beside its config, and then can't open it.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use preci_core::git::Repo;
use preci_core::report::Failure;

/// How much of the end of a log is read.
const TAIL: u64 = 1024 * 1024;

const WORDS: [&str; 4] = [
    "enoent",
    "no such file",
    "cannot find the file",
    "could not find file",
];

/// The file that the output in `log` misses, when it was there for a moment: every path it calls
/// missing is in the repo, is not there now and is not known to git. `cwd` is where the check ran.
pub(crate) fn file(repo: &Repo, cwd: &Path, log: &Path) -> Option<String> {
    let mut log = std::fs::File::open(log).ok()?;
    let length = log.metadata().ok()?.len();
    log.seek(SeekFrom::Start(length.saturating_sub(TAIL)))
        .ok()?;
    let mut text = Vec::new();
    log.read_to_end(&mut text).ok()?;
    let mut first = None;
    for path in String::from_utf8_lossy(&text).lines().filter_map(named) {
        if !unknown_and_gone(repo, &cwd.join(&path)) {
            return None;
        }
        first.get_or_insert(path);
    }
    first
}

fn unknown_and_gone(repo: &Repo, path: &Path) -> bool {
    let gone = path
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    // Its folder has to be there: a folder that is missing is an output that was never made.
    let inside = || {
        let folder = path.parent()?.canonicalize().ok()?;
        let root = repo.root.canonicalize().ok()?;
        Some(folder.strip_prefix(root).ok()?.join(path.file_name()?))
    };
    let Some(inside) = gone.then(inside).flatten() else {
        return false;
    };
    let path = inside.to_string_lossy().replace('\\', "/");
    repo.knows(&path).is_ok_and(|known| !known)
}

/// Whether `failure` is a finding of its own, and not the words about a missing file.
///
/// Without a parser for the tool, the lines around one error are one failure, so another finding
/// and the words about the file can be in it together. Then the message has to name the place
/// itself: a place found further down is one of a stack trace.
pub(crate) fn is_finding(failure: &Failure) -> bool {
    let missing = |text: &str| {
        let text = text.to_ascii_lowercase();
        WORDS.iter().any(|w| text.contains(w))
    };
    let placed = failure.file.as_ref().is_some_and(|file| {
        !missing(&failure.message)
            && (failure.message.contains(file.as_str())
                || !failure.detail.as_deref().is_some_and(missing))
    });
    failure.test_id.is_some() || placed
}

/// The path that `line` says is not there.
fn named(line: &str) -> Option<String> {
    let low = line.to_ascii_lowercase();
    if !WORDS.iter().any(|w| low.contains(w)) {
        return None;
    }
    if let Some(path) = quoted(line).find(|q| is_path(q)) {
        return Some(path.replace(r"\\", r"\"));
    }
    // `cat: gen/a.txt: No such file or directory`
    let before = line.get(..low.find(": no such file")?)?;
    let last = before.rsplit(": ").next()?.trim();
    (is_path(last) && !last.contains(' ')).then(|| last.to_string())
}

/// What stands between quotes. A quote after a letter is one of `can't`.
fn quoted(line: &str) -> impl Iterator<Item = &str> {
    let mut at = 0;
    std::iter::from_fn(move || {
        loop {
            let rest = &line[at..];
            let (start, quote) = rest
                .char_indices()
                .find(|&(_, c)| matches!(c, '\'' | '"' | '`'))?;
            let from = at + start + 1;
            let apostrophe = line[..from - 1].ends_with(char::is_alphanumeric);
            at = from;
            if !apostrophe && let Some(length) = line[from..].find(quote) {
                at = from + length + 1;
                return Some(&line[from..from + length]);
            }
        }
    })
}

fn is_path(text: &str) -> bool {
    let extension = text.rsplit_once('.').is_some_and(|(name, end)| {
        !name.is_empty()
            && (1..=8).contains(&end.len())
            && end.chars().all(|c| c.is_ascii_alphanumeric())
    });
    (text.contains(['/', '\\']) || extension) && !text.contains("://") && !text.starts_with("node:")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_missing_path_is_read_as_tools_say_it() {
        for (line, path) in [
            (
                "Error: ENOENT: no such file or directory, open '/tmp/x y/a.config.mjs'",
                "/tmp/x y/a.config.mjs",
            ),
            (
                r"Error: ENOENT: no such file or directory, stat 'C:\\r\\a.mjs'",
                r"C:\r\a.mjs",
            ),
            (
                "FileNotFoundError: [Errno 2] No such file or directory: 'data/a.json'",
                "data/a.json",
            ),
            (
                "python: can't open file 'run.py': [Errno 2] No such file or directory",
                "run.py",
            ),
            ("cat: gen/a.txt: No such file or directory", "gen/a.txt"),
            (
                "error: couldn't read `src\\x.rs`: The system cannot find the file specified. (os error 2)",
                "src\\x.rs",
            ),
        ] {
            assert_eq!(named(line).as_deref(), Some(path), "{line}");
        }
    }

    #[test]
    fn a_line_without_a_path_names_none() {
        for line in [
            "  code: 'ENOENT',",
            "The system cannot find the file specified. (os error 2)",
            "expected 'a.txt' to equal 'b.txt'",
            "    at async open (node:internal/fs/promises:639:25)",
        ] {
            assert_eq!(named(line), None, "{line}");
        }
    }
}
