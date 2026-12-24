//! Python's `unittest`, and Django's test runner, which prints the same: a block between lines of
//! `=` for each failed test.

use std::sync::LazyLock;

use regex::Regex;

use super::text::{block, wrap_up};
use super::{Cx, Report};
use crate::facts::own_frame;

/// `ERROR: test_user (test_shop.T.test_user)`. Python before 3.11 leaves the name out of the
/// brackets, and `subTest` puts its values behind them.
static HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:ERROR|FAIL): (\S+) \(([\w.<>]+)\)(.*)$").expect("valid regex")
});
static RAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Ran (\d+) tests? in ").expect("valid regex"));

fn rule(line: &str, of: char) -> bool {
    line.len() >= 60 && line.chars().all(|c| c == of)
}

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    let lines: Vec<&str> = log.lines().collect();
    let ran = lines.iter().filter_map(|l| RAN.captures(l));
    let ran: Vec<u32> = ran.filter_map(|c| c[1].parse().ok()).collect();
    let mut failures = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let before = at.checked_sub(1).map(|b| lines[b]);
        let Some(c) = HEAD
            .captures(line)
            .filter(|_| before.is_some_and(|b| rule(b, '=')))
        else {
            continue;
        };
        let Some(body) = (at + 1..lines.len()).find(|&i| rule(lines[i], '-')) else {
            continue;
        };
        let end = (body + 1..lines.len())
            .find(|&i| rule(lines[i], '=') || rule(lines[i], '-') || wrap_up(lines[i]))
            .unwrap_or(lines.len());
        let (text, last) = block(&lines, body + 1, end);
        let (name, class) = (&c[1], &c[2]);
        let id = if class.rsplit('.').next() == Some(name) {
            class.to_string()
        } else {
            format!("{class}.{name}")
        };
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
            Some(format!("{id}{}", &c[3])),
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
    }
}
