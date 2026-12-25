//! Names of failed tests from the plain output of test tools. Hosted CI logs have no report file,
//! so this is what says which test failed there: cargo, Jest and Vitest style, and Go.

use std::sync::LazyLock;

use preci_core::config::CheckKind;
use preci_core::report::{Failure, Novelty};
use regex::Regex;

/// How far after a test's name its message and location are looked for.
const BLOCK: usize = 30;
const MAX_CHARS: usize = 300;

/// The line that names a failed test.
static NAMES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^---- (?P<cargo>.+) stdout ----$",
        r"|^\s*● (?P<jest>.+)$",
        r"|^\s*FAIL\s+\S.*?\.\w+\s+> (?P<vitest>.+)$",
        r"|^\s*--- FAIL: (?P<go>\S+)"
    ))
    .expect("name pattern")
});
/// `panicked at a.rs:7:5:`, `at x (a.ts:58:21)`, `❯ a.ts:4:10`, `a_test.go:12: message`.
static PLACE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:panicked at |\(|❯ |^\s+)(?P<file>[\w./\\@-]+\.\w{1,5}):(?P<line>\d+)(?::\d+)?\)?:?\s*(?P<rest>.*)$",
    )
    .expect("place pattern")
});

/// A header of jest or vitest over another file.
static HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ ?(?:FAIL|PASS) +\S").expect("header pattern"));

/// Whether what stands under a name of `kind` ends before `line`, which names no test.
fn ends(kind: &str, line: &str) -> bool {
    match kind {
        // go says where a test failed under its line, and then starts on the next one.
        "go" => {
            let line = line.trim_start();
            ["=== ", "--- ", "ok ", "FAIL", "PASS"]
                .iter()
                .any(|w| line.starts_with(w))
        }
        "cargo" => false,
        _ => HEADER.is_match(line),
    }
}

/// Most lines name nothing, and a look at the first word is quicker than the pattern.
fn can_name(line: &str) -> bool {
    let line = line.trim_start();
    ["---", "●", "FAIL"].iter().any(|w| line.starts_with(w))
}

/// The failed tests named in `log`, in order. Empty when none of the known shapes is there.
pub fn log_tests(check: &str, log: &str) -> Vec<Failure> {
    let lines: Vec<&str> = log.lines().collect();
    let mut found = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let Some(named) = can_name(line).then(|| NAMES.captures(line)).flatten() else {
            continue;
        };
        let (kind, name) = ["cargo", "jest", "vitest", "go"]
            .into_iter()
            .find_map(|k| Some((k, named.name(k)?.as_str().trim())))
            .expect("one of the names matched");
        let block: Vec<&str> = lines[at + 1..]
            .iter()
            .take(BLOCK)
            .take_while(|l| !(can_name(l) && NAMES.is_match(l) || ends(kind, l)))
            .copied()
            .collect();
        let at_place = block
            .iter()
            .enumerate()
            .find_map(|(i, l)| Some((i, PLACE.captures(l)?)));
        // A test of go has its own line, with or without a place under it. One with subtests that
        // failed says nothing of its own.
        // The subtests follow at once. The first other result ends the search, so that a log with
        // many failures is read once.
        let parent = || {
            let child = format!("--- FAIL: {name}/");
            lines[at + 1..]
                .iter()
                .map(|l| l.trim_start())
                .find(|l| {
                    l.starts_with("--- ")
                        && !l.starts_with("--- PASS")
                        && !l.starts_with("--- SKIP")
                })
                .is_some_and(|l| l.starts_with(&child))
        };
        if at_place.is_none() && (kind != "go" || parent()) {
            continue;
        }
        let next_text = |from: usize| {
            block
                .iter()
                .skip(from)
                .map(|l| l.trim())
                .find(|l| !l.is_empty())
        };
        let message = match (&at_place, kind) {
            // cargo writes the message under the place, go beside it.
            (Some((offset, _)), "cargo") => next_text(offset + 1),
            (Some((_, place)), "go") => Some(&place["rest"]).filter(|r| !r.is_empty()),
            _ => next_text(0),
        };
        found.push(Failure {
            check: check.to_string(),
            kind: CheckKind::Test,
            test_id: Some(name.chars().take(MAX_CHARS).collect()),
            file: at_place.as_ref().map(|(_, p)| p["file"].to_string()),
            line: at_place.as_ref().and_then(|(_, p)| p["line"].parse().ok()),
            message: message.unwrap_or(name).chars().take(MAX_CHARS).collect(),
            detail: None,
            log_lines: Some((at as u64 + 1, (at + 2 + block.len()) as u64)),
            novelty: Novelty::Unknown,
            fingerprint: String::new(),
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(log: &str) -> Vec<(String, Option<String>, Option<u32>, String)> {
        log_tests("t", log)
            .into_iter()
            .map(|f| (f.test_id.unwrap(), f.file, f.line, f.message))
            .collect()
    }

    fn one(
        test: &str,
        file: &str,
        line: u32,
        message: &str,
    ) -> (String, Option<String>, Option<u32>, String) {
        (test.into(), Some(file.into()), Some(line), message.into())
    }

    #[test]
    fn cargo() {
        let log = "test a::b ... FAILED\n\n---- a::b stdout ----\n\nthread 'a::b' (12) panicked at src/lib.rs:7:5:\nassertion `left == right` failed\n  left: 1\n";
        assert_eq!(
            found(log),
            [one(
                "a::b",
                "src/lib.rs",
                7,
                "assertion `left == right` failed"
            )]
        );
    }

    #[test]
    fn jest_and_vitest() {
        let log = "  ● auth › rejects expired token\n\n    expected 401, received 200\n\n      at Object.<anonymous> (src/auth.test.ts:58:21)\n";
        assert_eq!(
            found(log),
            [one(
                "auth › rejects expired token",
                "src/auth.test.ts",
                58,
                "expected 401, received 200"
            )]
        );
        let log = " FAIL  src/a.test.ts > math > adds\nAssertionError: expected 1 to be 2\n ❯ src/a.test.ts:4:10\n";
        assert_eq!(
            found(log),
            [one(
                "math > adds",
                "src/a.test.ts",
                4,
                "AssertionError: expected 1 to be 2"
            )]
        );
    }

    #[test]
    fn go() {
        let log = "--- FAIL: TestAdd (0.00s)\n    add_test.go:12: got 3, want 4\nFAIL\n";
        assert_eq!(
            found(log),
            [one("TestAdd", "add_test.go", 12, "got 3, want 4")]
        );
    }

    #[test]
    fn other_text_names_nothing() {
        assert!(log_tests("t", "error: build failed\n● a bullet with no location\n").is_empty());
    }
}
