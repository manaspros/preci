//! Python's `unittest`, and Django's test runner, which prints the same: a block between lines of
//! `=` for each failed test.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::text::{block, wrap_up};
use super::{Cx, Report, TestRun};
use crate::facts::own_frame;

/// `ERROR: test_user (test_shop.T.test_user)`. Python before 3.11 leaves the name out of the
/// brackets, and `subTest` puts its values behind them.
static HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:ERROR|FAIL): (\S+) \(([\w.<>]+)\)(.*)$").expect("valid regex")
});
static RAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Ran (\d+) tests? in ").expect("valid regex"));

/// With `-v`: `test_a (test_shop.T.test_a) ... ok`. The first line of a docstring stands between.
static VERBOSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\S+) \(([\w.<>]+)\)(?: \.\.\. (.*))?$").expect("valid regex"));

/// `test_shop.T.test_a`, for the two ways to write it.
fn id_of(name: &str, class: &str) -> String {
    if class.rsplit('.').next() == Some(name) {
        class.to_string()
    } else {
        format!("{class}.{name}")
    }
}

fn passed(lines: &[&str]) -> Vec<TestRun> {
    let mut tests = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let Some(c) = VERBOSE.captures(line) else {
            continue;
        };
        let ok = match c.get(3) {
            Some(said) => said.as_str() == "ok",
            None => lines.get(at + 1).is_some_and(|l| l.ends_with(" ... ok")),
        };
        if ok {
            tests.push(TestRun {
                name: id_of(&c[1], &c[2]),
                ..TestRun::default()
            });
        }
    }
    tests
}

fn rule(line: &str, of: char) -> bool {
    line.len() >= 60 && line.chars().all(|c| c == of)
}

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    if !log.contains("Ran ") && !log.contains(&"=".repeat(60)) {
        return Report::default();
    }
    let lines: Vec<&str> = log.lines().collect();
    let ran = lines.iter().filter_map(|l| RAN.captures(l));
    let ran: Vec<u32> = ran.filter_map(|c| c[1].parse().ok()).collect();
    if ran.is_empty() && !lines.iter().any(|l| rule(l, '=')) {
        return Report::default();
    }
    let mut tests = passed(&lines);
    let mut failures = Vec::new();
    let mut failed: HashSet<String> = HashSet::new();
    let dashes: Vec<usize> = (0..lines.len()).filter(|&i| rule(lines[i], '-')).collect();
    for (at, line) in lines.iter().enumerate() {
        let before = at.checked_sub(1).map(|b| lines[b]);
        let Some(c) = HEAD
            .captures(line)
            .filter(|_| before.is_some_and(|b| rule(b, '=')))
        else {
            continue;
        };
        let Some(&body) = dashes.get(dashes.partition_point(|&i| i <= at)) else {
            continue;
        };
        let end = (body + 1..lines.len())
            .find(|&i| rule(lines[i], '=') || rule(lines[i], '-') || wrap_up(lines[i]))
            .unwrap_or(lines.len());
        let (text, last) = block(&lines, body + 1, end);
        let name = id_of(&c[1], &c[2]);
        let id = format!("{name}{}", &c[3]);
        tests.push(TestRun {
            // Each value of a `subTest` fails by itself, and it is one test.
            same: !failed.insert(name.clone()),
            name,
            failed: Some(id.clone()),
            ..TestRun::default()
        });
        // The error itself is the first line after the last frame that isn't indented.
        let said: Vec<&str> = text.lines().collect();
        let frames = said.iter().rposition(|l| l.starts_with("  File "));
        let error = said
            .iter()
            .enumerate()
            .skip(frames.map_or(0, |f| f + 1))
            .find(|(_, l)| !l.is_empty() && !l.starts_with(' '))
            .map(|(i, _)| i);
        let message = error.map_or_else(|| "test failed".to_string(), |i| said[i..].join("\n"));
        let trace = said[..error.unwrap_or(said.len())].join("\n");
        let place = own_frame(&text);
        failures.push(cx.failure(
            Some(id),
            place.as_ref().map(|(file, _)| cx.path(file)),
            place.map(|(_, line)| line),
            &message,
            Some(&trace),
            Some((at as u64 + 1, last)),
        ));
    }
    Report {
        failures,
        tests_run: (!ran.is_empty()).then(|| ran.iter().sum()),
        tests,
        ..Report::default()
    }
}
