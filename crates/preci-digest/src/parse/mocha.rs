//! mocha's default reporter: after `3 failing`, one numbered block for each failed test.

use std::sync::LazyLock;

use regex::Regex;

use super::text::{block, wrap_up};
use super::{Cx, Report};
use crate::facts::own_frame;

static COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+(\d+) (passing|failing)\b").expect("valid regex"));
/// `  1) shop`, and in the block for one test in one suite `  1) shop adds:`.
static ENTRY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^  (\d+)\) (.*)$").expect("valid regex"));

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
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
    let Some(start) = start else {
        return Report {
            failures,
            tests_run,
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
        let (text, last) = block(&lines, body, stop);
        let place = own_frame(&text);
        failures.push(cx.failure(
            Some(name.trim_end_matches(':').to_string()),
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
    }
}
