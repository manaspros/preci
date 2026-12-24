//! Whether a check fails in the same way on two sides. Findings are compared one by one, and only
//! where a line stands may differ.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use preci_core::report::Failure;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::fallback::{ANSI, is_error_line};

/// A longer log is not read, and then nothing can be compared.
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

static PLACE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?P<ext>\.[A-Za-z]{1,5}):\d+(?::\d+)?|\(\d+,\d+\)|(?i:\b(?P<word>line|column|col) \d+)",
    )
    .expect("place pattern")
});
static ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b0x[0-9a-fA-F]+\b").expect("address pattern"));
/// The lines of a test's details that say what it got. Stack traces and source code move around.
static VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:(?i:expected|received|actual|left|right|got|wanted|want)\b|[-+E]\s)")
        .expect("value pattern")
});
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").expect("number pattern"));
/// These only count what stands above them.
static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*Found \d+ errors?\b|^error: (?:could not compile|aborting due to) ")
        .expect("summary pattern")
});

/// All that a failed check found, and how often.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Findings {
    pub found: BTreeMap<String, u32>,
    /// Other lines of the output that look like errors. Empty when the check wrote a report file,
    /// because that has everything.
    pub other: BTreeMap<String, u32>,
}

/// How the failures of a check were read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFrom {
    /// The report file of the tool.
    Report,
    /// The output, by a parser that knows the tool.
    Output,
    /// These are only lines that look like errors.
    Guess,
}

/// `failure` without what may differ between two sides whose folders are `roots`.
pub fn key(failure: &Failure, roots: &[&Path]) -> String {
    let detail = failure.detail.as_deref().unwrap_or("").lines();
    let mut parts = vec![
        failure.file.clone().unwrap_or_default().replace('\\', "/"),
        failure.test_id.clone().unwrap_or_default(),
        settled(&failure.message, roots),
    ];
    if failure.test_id.is_some() {
        let values = detail.filter(|line| VALUE.is_match(line));
        parts.extend(values.map(|line| settled(line, roots)));
    }
    parts.join("\n")
}

/// `None` when the output can't be compared. `errors` are what [`crate::compiler_errors`] reads in the
/// log, for a check whose failures are only a guess.
pub fn findings(
    failures: &[Failure],
    from: ReadFrom,
    log: &Path,
    roots: &[&Path],
) -> Option<Findings> {
    let count = |all: &[Failure]| {
        let mut found = BTreeMap::new();
        for failure in all {
            *found.entry(key(failure, roots)).or_insert(0) += 1;
        }
        found
    };
    if from == ReadFrom::Report {
        return (!failures.is_empty()).then(|| Findings {
            found: count(failures),
            other: BTreeMap::new(),
        });
    }
    if std::fs::metadata(log).ok()?.len() > MAX_LOG_BYTES {
        return None;
    }
    let text = std::fs::read(log).ok()?;
    let text = String::from_utf8_lossy(&text);
    let text = ANSI.replace_all(&text, "");
    let read;
    let all = match from {
        ReadFrom::Guess => {
            let first = failures.first()?;
            read = crate::compiler_errors(&first.check, first.kind, &text);
            &read[..]
        }
        _ => failures,
    };
    if all.is_empty() {
        return None;
    }
    let mut other = BTreeMap::new();
    for (at, line) in text.lines().enumerate() {
        let number = at as u64 + 1;
        let known = |f: &Failure| f.log_lines.is_some_and(|(a, b)| (a..=b).contains(&number));
        if is_error_line(line) && !SUMMARY.is_match(line) && !all.iter().any(known) {
            let line = settled(line, roots);
            *other
                .entry(NUMBER.replace_all(&line, "0").into_owned())
                .or_insert(0) += 1;
        }
    }
    Some(Findings {
        found: count(all),
        other,
    })
}

impl Findings {
    /// The first line that looks like an error and that `base` doesn't have as often.
    pub fn new_error<'a>(&'a self, base: &'a Findings) -> Option<&'a str> {
        more_than(&self.other, &base.other).next()
    }

    /// What `base` doesn't have as often.
    pub fn new_findings<'a>(&'a self, base: &'a Findings) -> impl Iterator<Item = &'a str> {
        more_than(&self.found, &base.found)
    }
}

fn more_than<'a>(
    here: &'a BTreeMap<String, u32>,
    base: &'a BTreeMap<String, u32>,
) -> impl Iterator<Item = &'a str> {
    let more = here
        .iter()
        .filter(|(what, n)| **n > base.get(*what).copied().unwrap_or(0));
    more.map(|(what, _)| what.as_str())
}

fn settled(text: &str, roots: &[&Path]) -> String {
    let mut text = text.trim().to_string();
    for root in roots {
        let root = root.to_string_lossy();
        for spelling in [root.replace('\\', "/"), root.replace('/', "\\")] {
            if !spelling.is_empty() {
                text = text.replace(&spelling, "");
            }
        }
    }
    let text = PLACE.replace_all(&text, "$ext$word");
    ADDRESS.replace_all(&text, "0x").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_core::config::CheckKind;
    use preci_core::report::Novelty;

    fn failure(test: Option<&str>, message: &str, detail: &str) -> Failure {
        Failure {
            check: "c".into(),
            kind: CheckKind::Test,
            test_id: test.map(str::to_string),
            file: Some("a.ts".into()),
            line: Some(3),
            message: message.into(),
            detail: Some(detail.into()),
            log_lines: None,
            novelty: Novelty::Unknown,
            fingerprint: String::new(),
        }
    }

    fn of(message: &str, detail: &str) -> String {
        let roots = [Path::new("C:/here"), Path::new("/tmp/base-1")];
        key(&failure(Some("t"), message, detail), &roots)
    }

    #[test]
    fn only_the_place_may_differ() {
        assert_eq!(
            of("boom at C:\\here\\src\\a.ts:3:5", ""),
            of("boom at C:\\here\\src\\a.ts:40", "")
        );
        assert_eq!(of("no /tmp/base-1/x.js", ""), of("no C:/here/x.js", ""));
        assert_eq!(of("bad token on line 3", ""), of("bad token on line 4", ""));
        assert_eq!(of("obj 0x7ffe12", ""), of("obj 0x1", ""));
        for (a, b) in [
            ("expected 401, got 200", "expected 401, got 500"),
            ("'x1' is unused", "'x2' is unused"),
        ] {
            assert_ne!(of(a, ""), of(b, ""));
        }
    }

    /// jest's first line is the same for every wrong value.
    #[test]
    fn what_a_test_got_counts_and_its_stack_does_not() {
        let jest = |got: u32, line: u32| {
            of(
                "expect(received).toBe(expected)",
                &format!("Expected: 1\nReceived: {got}\n    at a.test.ts:{line}:3"),
            )
        };
        assert_eq!(jest(2, 10), jest(2, 90));
        assert_ne!(jest(2, 10), jest(3, 10));
    }
}
