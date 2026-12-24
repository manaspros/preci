//! What vitest and jest print themselves: ` FAIL  a.test.js > suite > test` and `● suite › test`,
//! each with the message, the diff and the code under it.

use std::sync::LazyLock;

use regex::Regex;

use super::text::{block, wrap_up};
use super::{Cx, Report};
use crate::facts::own_frame;

/// vitest. With projects, their name stands between bars. A file that doesn't load has its name
/// twice, the second time in brackets.
static VITEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*FAIL\s+(?:\|[^|]+\|\s+)?(\S+)(?: > (.+)| \[ .+ \])$").expect("valid regex")
});
static JEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^  ● (.+)$").expect("valid regex"));
static JEST_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:FAIL|PASS)\s+(\S+\.\w+)(?: \(.*\))?$").expect("valid regex")
});
/// `Tests:  3 failed, 40 passed, 43 total` and `Tests  3 failed | 40 passed (43)`.
static TESTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*Tests:?\s+\d").expect("valid regex"));
static COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d+) (?:failed|passed)").expect("valid regex"));

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    let lines: Vec<&str> = log.lines().collect();
    let mut failures: Vec<preci_core::report::Failure> = Vec::new();
    let mut tests_run = None;
    let mut file: Option<&str> = None;
    let ends = |l: &str| {
        VITEST.is_match(l)
            || JEST.is_match(l)
            || JEST_FILE.is_match(l)
            || l.trim_start().starts_with("⎯⎯")
            || l.starts_with("Test Suites:")
            || l.starts_with("Summary of all failing tests")
            || wrap_up(l)
    };
    for (at, line) in lines.iter().enumerate() {
        if TESTS.is_match(line) {
            let n: u32 = COUNT
                .captures_iter(line)
                .filter_map(|c| c[1].parse::<u32>().ok())
                .sum();
            tests_run = Some(tests_run.unwrap_or(0) + n);
            continue;
        }
        if let Some(c) = JEST_FILE.captures(line) {
            file = c.get(1).map(|m| m.as_str());
            continue;
        }
        let (test, in_file) = if let Some(c) = VITEST.captures(line) {
            let test = c.get(2).map(|m| m.as_str().replace(" > ", " › "));
            (test, c.get(1).map(|m| m.as_str()))
        } else if let Some(c) = JEST.captures(line).filter(|_| file.is_some()) {
            if &c[1] == "Console" {
                continue;
            }
            let test = (&c[1] != "Test suite failed to run").then(|| c[1].to_string());
            (test, file)
        } else {
            continue;
        };
        // vitest names every test that failed in the same way above one message.
        let mut from = at + 1;
        while lines.get(from).is_some_and(|l| VITEST.is_match(l)) {
            from += 1;
        }
        let end = (from..lines.len())
            .find(|&i| ends(lines[i]))
            .unwrap_or(lines.len());
        let (text, last) = block(&lines, from, end);
        // jest repeats long lists under a summary.
        let again = |f: &preci_core::report::Failure| {
            f.test_id == test && f.file == in_file.map(|p| cx.path(p))
        };
        if text.trim().is_empty() || failures.iter().any(again) {
            continue;
        }
        let place = own_frame(&text);
        let in_test = place
            .as_ref()
            .filter(|(file, _)| in_file.map(|p| cx.path(p)) == Some(cx.path(file)))
            .map(|(_, line)| *line);
        failures.push(cx.failure(
            test,
            in_file.map(|p| cx.path(p)),
            in_test,
            &text,
            None,
            Some((at as u64 + 1, last)),
        ));
    }
    Report {
        failures,
        tests_run,
    }
}
