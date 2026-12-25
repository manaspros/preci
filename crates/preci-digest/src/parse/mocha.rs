//! mocha's default reporter: after `3 failing`, one numbered block for each failed test.

use std::sync::LazyLock;

use regex::Regex;

use super::text::{block, wrap_up};
use super::{Cx, Report, TestRun};
use crate::facts::own_frame;

static COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+(\d+) (passing|failing)\b").expect("valid regex"));
/// `  1) shop`, and in the block for one test in one suite `  1) shop adds:`.
static ENTRY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^  (\d+)\) (.*)$").expect("valid regex"));

/// `    ✔ adds (12ms)`, on Windows also with `√`.
static PASSED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( {2,})[✔✓√] (.+?)(?: \(\d+ms\))?$").expect("valid regex"));
static SUITE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^((?: {2})+)([^\s-].*)$").expect("valid regex"));

/// The tests that passed, which mocha lists under their suites.
fn passed(lines: &[&str]) -> Vec<TestRun> {
    let mut tests = Vec::new();
    let mut open: Vec<(usize, &str)> = Vec::new();
    for line in lines {
        // What follows is about those that failed.
        if COUNT.captures(line).is_some_and(|c| &c[2] == "failing") {
            break;
        }
        if let Some(c) = PASSED.captures(line) {
            let depth = c[1].len();
            let suites = open
                .iter()
                .filter(|(d, _)| *d < depth)
                .map(|(_, name)| *name);
            let name: Vec<&str> = suites.chain(c.get(2).map(|m| m.as_str())).collect();
            tests.push(TestRun {
                name: name.join(" › "),
                ..TestRun::default()
            });
        } else if let Some(c) = SUITE.captures(line).filter(|_| !ANY_ENTRY.is_match(line)) {
            let depth = c[1].len();
            open.retain(|(d, _)| *d < depth);
            open.push((depth, c.get(2).map_or("", |m| m.as_str())));
        }
    }
    tests
}

static ANY_ENTRY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ +\d+\) ").expect("valid regex"));

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    if !log.contains(" passing") && !log.contains(" failing") {
        return Report::default();
    }
    let lines: Vec<&str> = log.lines().collect();
    let mut failures = Vec::new();
    let mut tests_run = None;
    let mut start = None;
    for (i, line) in lines.iter().enumerate() {
        let Some(c) = COUNT.captures(line) else {
            continue;
        };
        let n: u32 = c[1].parse().unwrap_or(0);
        tests_run = Some(tests_run.unwrap_or(0) + n);
        if &c[2] == "failing" {
            start = Some(i + 1);
        }
    }
    if tests_run.is_none() {
        return Report::default();
    }
    let mut tests = passed(&lines);
    let Some(start) = start else {
        return Report {
            tests_run,
            tests,
            ..Report::default()
        };
    };
    let end = (start..lines.len())
        .find(|&i| wrap_up(lines[i]))
        .unwrap_or(lines.len());
    // Numbered from 1, so that a list in somebody's message isn't taken for a test.
    let mut entries: Vec<usize> = Vec::new();
    for (i, line) in lines.iter().enumerate().take(end).skip(start) {
        let next = (entries.len() + 1).to_string();
        if ENTRY.captures(line).is_some_and(|c| c[1] == next) {
            entries.push(i);
        }
    }
    for (n, &at) in entries.iter().enumerate() {
        let stop = entries.get(n + 1).copied().unwrap_or(end);
        // The suites and the test's name, one line each. The last one ends with a colon.
        let mut title = vec![ENTRY.captures(lines[at]).expect("matched above")[2].to_string()];
        let mut body = at + 1;
        while !title.last().is_some_and(|t| t.ends_with(':')) && body < stop {
            if lines[body].trim().is_empty() {
                break;
            }
            title.push(lines[body].trim().to_string());
            body += 1;
        }
        let name = title.join(" › ");
        let name = name.trim_end_matches(':').to_string();
        tests.push(TestRun {
            name: name.clone(),
            failed: Some(name.clone()),
            ..TestRun::default()
        });
        let (text, last) = block(&lines, body, stop);
        let place = own_frame(&text);
        failures.push(cx.failure(
            Some(name),
            place.as_ref().map(|(file, _)| cx.path(file)),
            place.map(|(_, line)| line),
            &text,
            None,
            Some((at as u64 + 1, last)),
        ));
    }
    Report {
        failures,
        tests_run,
        tests,
        ..Report::default()
    }
}
