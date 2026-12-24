//! `cargo test` as it prints by itself, and the errors of rustc and clippy.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::text::block;
use super::{Cx, Report, TestRun, to_u32};

static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^---- (.+) stdout ----$").expect("valid regex"));
static PANIC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"panicked at (.+?):(\d+):\d+:?\s*$").expect("valid regex"));
static RESULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^test result: \w+\. (\d+) passed; (\d+) failed;").expect("valid regex")
});

/// `test shop::adds ... FAILED`, also with ` - should panic` behind the name.
fn result<'a>(line: &'a str, said: &str) -> Option<&'a str> {
    let test = line.strip_prefix("test ")?.strip_suffix(said)?;
    let name = test.strip_suffix(" - should panic").unwrap_or(test);
    (!name.is_empty()).then_some(name)
}

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    let lines: Vec<&str> = log.lines().collect();
    let mut tests_run = None;
    let mut failures = Vec::new();
    let mut named: Vec<(String, u64)> = Vec::new();
    let mut tests = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        // Most lines are none of these.
        if !line.starts_with("test ") && !line.starts_with("---- ") {
            continue;
        }
        if let Some(c) = RESULT.captures(line) {
            let of = |i: usize| c[i].parse::<u32>().unwrap_or(0);
            tests_run = Some(tests_run.unwrap_or(0) + of(1) + of(2));
        } else if let Some(name) = result(line, " ... FAILED") {
            named.push((name.to_string(), at as u64 + 1));
        } else if let Some(name) = result(line, " ... ok") {
            tests.push(TestRun {
                name: name.to_string(),
                ..TestRun::default()
            });
        } else if let Some(c) = NAME.captures(line) {
            let end = (at + 1..lines.len())
                .find(|&i| {
                    lines[i].starts_with("---- ") && NAME.is_match(lines[i])
                        || lines[i] == "failures:"
                })
                .unwrap_or(lines.len());
            let (text, last) = block(&lines, at + 1, end);
            failures.push(failure(cx, &c[1], &text, (at as u64 + 1, last)));
        }
    }
    // A test that dies without a word has no block, but it failed all the same.
    let said: HashSet<String> = failures.iter().filter_map(|f| f.test_id.clone()).collect();
    for (name, at) in named {
        // cargo doesn't say here which binary a test is in.
        tests.push(TestRun {
            name: name.clone(),
            failed: Some(name.clone()),
            ..TestRun::default()
        });
        if !said.contains(&name) {
            let said = "failed without any output";
            failures.push(cx.failure(Some(name), None, None, said, None, Some((at, at))));
        }
    }
    for f in crate::compiler_errors(cx.check, cx.kind, log) {
        failures.push(preci_core::report::Failure {
            file: f.file.as_deref().map(|p| cx.path(p)),
            ..f
        });
    }
    Report {
        failures,
        tests_run,
        tests,
        ..Report::default()
    }
}

fn failure(cx: &Cx, name: &str, text: &str, at: (u64, u64)) -> preci_core::report::Failure {
    let lines: Vec<&str> = text.lines().collect();
    let panic = lines
        .iter()
        .enumerate()
        .find_map(|(i, l)| Some((i, PANIC.captures(l)?)));
    let (file, line, message) = match &panic {
        Some((i, c)) => (
            Some(cx.path(&c[1])),
            c[2].parse::<u64>().ok().and_then(to_u32),
            lines[i + 1..].join("\n"),
        ),
        None => (None, None, text.to_string()),
    };
    let message = if message.trim().is_empty() {
        "test failed".to_string()
    } else {
        message
    };
    // What the test printed before it panicked.
    let before = panic.map(|(i, _)| lines[..i].join("\n"));
    let before = before.filter(|b| !b.trim().is_empty());
    let printed = before.map(|b| format!("printed before that:\n{b}"));
    cx.failure(
        Some(name.to_string()),
        file,
        line,
        &message,
        printed.as_deref(),
        Some(at),
    )
}
