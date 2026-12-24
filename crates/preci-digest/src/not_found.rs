//! Telling "the program this check needs is not installed" from "the check failed".
//!
//! A shell, `npm` or `make` starts fine and only then finds that the program it was told to run
//! is missing. That says nothing about the user's code, so it must not be shown as a failure of
//! it. The evidence has to be strong: the shell's own exit code for it (127, or make's report of
//! one), or on Windows `cmd`'s message as the last thing said before the package manager's own.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::LazyLock;

use preci_core::report::Failure;
use regex::Regex;

const TAIL_BYTES: u64 = 64 * 1024;
const TAIL_LINES: usize = 30;

fn pattern(p: &str) -> Regex {
    Regex::new(p).expect("pattern is valid")
}

/// `bin/ci: line 2: vitest: command not found`, `sh: 1: vitest: not found`,
/// `make: vitest: No such file or directory`, `env: 'node': No such file or directory`.
static SHELL: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^(?:.*: )?['‘]?([^\s:'‘’]+)['’]?: (?:command not found|not found|No such file or directory)$",
    )
});
/// `zsh: command not found: vitest`.
static ZSH: LazyLock<Regex> = LazyLock::new(|| pattern(r"command not found: (\S+)$"));
static CMD: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^'([^']+)' is not recognized as an internal or external command"));
/// What may follow `cmd`'s message: its second line and the package manager's wrap-up.
static AFTER_CMD: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^(?:operable program or batch file\.|npm (?:ERR!|error)|\s*ELIFECYCLE|error Command failed|info Visit )",
    )
});
static MAKE_127: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^g?make(?:\[\d+\])?: \*\*\* .*\b127$"));

/// What is said about a missing program by those that only pass it on (`npm`, `make`, `just`), and
/// commands echoed before they run.
static WRAP_UP: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?i)^(?:g?make(?:\[\d+\])?: |[>+] )|(?:exit|code|status|error)\D{0,12}\b127\b")
});

/// Keep the failures that are about something else than the missing `program`. A script without
/// `set -e` can run the tests, see them fail, and only then trip over a missing tool.
pub fn real_failures(failures: Vec<Failure>, program: &str) -> Vec<Failure> {
    failures
        .into_iter()
        .filter(|f| {
            let line = f.message.lines().next().unwrap_or("").trim();
            let about_program = [&*SHELL, &*ZSH, &*CMD, &*AFTER_CMD, &*WRAP_UP]
                .iter()
                .any(|p| p.is_match(line))
                || line.split_whitespace().next() == Some(program);
            !about_program
                && (f.test_id.is_some()
                    || f.file.is_some()
                    || crate::fallback::ERROR_LINE.is_match(line.as_bytes()))
        })
        .collect()
}

/// The program a failed check could not find, when its exit code and log show that this is why
/// it failed.
pub fn missing_program(log: &Path, exit_code: Option<i32>) -> Option<String> {
    let lines = tail(log)?;
    let find = |patterns: &[&Regex]| {
        lines.iter().rev().find_map(|l| {
            patterns
                .iter()
                .find_map(|p| Some(p.captures(l)?[1].to_string()))
        })
    };
    if exit_code == Some(127) || lines.iter().any(|l| MAKE_127.is_match(l)) {
        return find(&[&*SHELL, &*ZSH]);
    }
    let last = lines.iter().rev().find(|l| !AFTER_CMD.is_match(l))?;
    Some(CMD.captures(last)?[1].to_string())
}

/// The last few lines of `log` that are not blank.
fn tail(log: &Path) -> Option<Vec<String>> {
    let mut file = File::open(log).ok()?;
    let size = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(TAIL_BYTES)))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = crate::fallback::ANSI
        .replace_all(&String::from_utf8_lossy(&bytes), "")
        .into_owned();
    let lines: Vec<String> = text
        .lines()
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    Some(lines[lines.len().saturating_sub(TAIL_LINES)..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing(text: &str, code: i32) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("x.log");
        std::fs::write(&log, text).unwrap();
        missing_program(&log, Some(code))
    }

    #[test]
    fn shells_npm_and_make_name_the_program() {
        for (text, code) in [
            ("bin/ci: line 2: vitest: command not found\n", 127),
            ("bin/ci: 2: vitest: not found\n", 127),
            ("zsh: command not found: vitest\n", 127),
            ("env: ‘vitest’: No such file or directory\n", 127),
            (
                "> x@1.0.0 test\n> vitest run\n\nsh: 1: vitest: not found\n",
                127,
            ),
            (
                "vitest run\nmake: vitest: No such file or directory\nmake: *** [Makefile:2: ci] Error 127\n",
                2,
            ),
            (
                "'vitest' is not recognized as an internal or external command,\r\noperable program or batch file.\r\n",
                1,
            ),
            (
                "> vitest run\n\n'vitest' is not recognized as an internal or external command,\noperable program or batch file.\nnpm error Lifecycle script `test` failed with error:\nnpm error code 1\n",
                1,
            ),
        ] {
            assert_eq!(missing(text, code).as_deref(), Some("vitest"), "{text}");
        }
    }

    /// The messages that are left when `vitest` was missing in a run that printed `text`.
    fn left(text: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("x.log");
        std::fs::write(&log, text).unwrap();
        let found = crate::fallback_failures("ci", preci_core::config::CheckKind::Other, &log);
        real_failures(found, "vitest")
            .into_iter()
            .map(|f| f.message)
            .collect()
    }

    #[test]
    fn only_failures_about_something_else_are_kept() {
        for text in [
            "bin/ci: line 2: vitest: command not found\n",
            "bin/ci: line 2: vitest: command not found\nDone.\n",
            "> x@1.0.0 test\n> vitest run --fail-fast\n\nsh: 1: vitest: not found\nnpm error Lifecycle script `test` failed with error:\nnpm error code 127\n",
            "vitest run --no-fail-fast\nmake: vitest: No such file or directory\nmake: *** [Makefile:2: ci] Error 127\n",
            "sh: 1: vitest: not found\nerror: Recipe `test` failed on line 2 with exit code 127\n",
            "'vitest' is not recognized as an internal or external command,\noperable program or batch file.\n",
        ] {
            assert_eq!(left(text), Vec::<String>::new(), "{text}");
        }
        assert_eq!(
            left("FAIL src/a.test.ts: expected 401\nbin/ci: line 3: vitest: command not found\n"),
            ["FAIL src/a.test.ts: expected 401"]
        );
    }

    #[test]
    fn a_failure_that_only_mentions_one_is_left_alone() {
        for text in [
            "sh: 1: vitest: not found\nAssertionError\n",
            "'x' is not recognized as an internal or external command,\noperable program or batch file.\n1 test failed\n",
            "page: not found\n",
            "",
        ] {
            assert_eq!(missing(text, 1), None, "{text}");
        }
        assert_eq!(missing("exited\n", 127), None);
    }
}
