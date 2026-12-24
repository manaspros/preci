//! What vitest and jest print themselves: ` FAIL  a.test.js > suite > test` and `● suite › test`,
//! each with the message, the diff and the code under it.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::text::{block, wrap_up};
use super::{Cx, Report, TestRun};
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

/// vitest with `--reporter=verbose`: ` ✓ test/a.test.js > shop > adds 4ms`.
static VITEST_PASSED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ *[✓√] (?:\|[^|]+\| )?(\S+\.\w+) > (.+?)(?: \d+ms)?$").expect("valid regex")
});
/// jest with `--verbose`, below the file: the suites by their depth, then `✓ adds (5 ms)`.
static JEST_PASSED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( +)[✓√] (.+?)(?: \(\d+ ms\))?$").expect("valid regex"));
static JEST_OTHER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ +[✕×○✎] ").expect("valid regex"));
static JEST_SUITE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^((?: {2})+)(\S.*)$").expect("valid regex"));

/// The tests that passed, by name and file.
fn passed(cx: &Cx, lines: &[&str]) -> Vec<TestRun> {
    let mut tests = Vec::new();
    let mut file: Option<String> = None;
    let mut suites: Vec<(usize, &str)> = Vec::new();
    for line in lines {
        if let Some(c) = VITEST_PASSED.captures(line) {
            tests.push(TestRun {
                name: c[2].replace(" > ", " › "),
                file: Some(cx.path(&c[1])),
                ..TestRun::default()
            });
        } else if let Some(c) = JEST_FILE.captures(line) {
            file = Some(cx.path(&c[1]));
            suites.clear();
        } else if let Some(in_file) = &file {
            if let Some(c) = JEST_PASSED.captures(line) {
                let depth = c[1].len();
                let above = suites.iter().filter(|(d, _)| *d < depth);
                let name: Vec<&str> = above.map(|(_, name)| *name).chain([&c[2]]).collect();
                tests.push(TestRun {
                    name: name.join(" › "),
                    file: Some(in_file.clone()),
                    ..TestRun::default()
                });
            } else if let Some(c) = JEST_SUITE
                .captures(line)
                .filter(|_| !JEST_OTHER.is_match(line))
            {
                let depth = c[1].len();
                suites.retain(|(d, _)| *d < depth);
                suites.push((depth, c.get(2).map_or("", |m| m.as_str())));
            } else if line.is_empty() || JEST.is_match(line) {
                // The tree has ended.
                file = None;
            }
        }
    }
    tests
}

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
    // For each line, the next one that ends a block, and the next one that isn't one of vitest's names.
    let mut next_end = vec![lines.len(); lines.len() + 1];
    let mut next_other = next_end.clone();
    for i in (0..lines.len()).rev() {
        let named = VITEST.is_match(lines[i]);
        next_end[i] = if named || ends(lines[i]) {
            i
        } else {
            next_end[i + 1]
        };
        next_other[i] = if named { next_other[i + 1] } else { i };
    }
    let mut known = HashSet::new();
    let mut tests = Vec::new();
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
        let from = next_other[at + 1];
        let (text, last) = block(&lines, from, next_end[from]);
        if text.trim().is_empty() {
            continue;
        }
        // jest repeats long lists under a summary.
        if !known.insert((test.clone(), in_file)) {
            continue;
        }
        if let Some(name) = &test {
            tests.push(TestRun {
                name: name.clone(),
                file: in_file.map(|p| cx.path(p)),
                failed: test.clone(),
                ..TestRun::default()
            });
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
        tests: tests.into_iter().chain(passed(cx, &lines)).collect(),
        ..Report::default()
    }
}
