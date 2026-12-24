//! Reads the plain output of a check by its shape, for the many ways to call a tool that leave no
//! report: a script, `make`, or a runner of a monorepo. Each parser takes only lines that its tool
//! alone writes, so all of them read the same text.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::node_test;
use super::{Cx, Report, TestRun, biome, cargo, golangci, js_tests, lint_lines, mocha, mypy};
use super::{prettier, pytest, runners, tsc, unittest};

/// A tool's own output. `lines[i]` is line `i + 1`.
pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    let mut all = Report::default();
    let mut known = HashSet::new();
    let mut warnings = true;
    for part in runners::split(cx, log) {
        let text = part.text();
        let found = tools(cx, &text);
        // Several tools write `3 failed`, so more than one parser may count the same tests.
        if let Some(n) = found.iter().filter_map(|r| r.tests_run).max() {
            all.tests_run = Some(all.tests_run.unwrap_or(0) + n);
        }
        for mut found in found {
            warnings &= found.only_warnings || found.failures.is_empty();
            // Two packages can have the same test.
            all.tests.extend(found.tests.into_iter().map(|t| TestRun {
                suite: part.name.to_string(),
                ..t
            }));
            for f in &mut found.failures {
                part.place(f);
            }
            for f in found.failures {
                let about = (f.test_id.clone(), f.file.clone(), f.line, f.message.clone());
                if known.insert(about) {
                    all.failures.push(f);
                }
            }
        }
    }
    all.failures.sort_by_key(|f| f.log_lines);
    all.only_warnings = warnings && !all.failures.is_empty();
    all
}

fn tools(cx: &Cx, text: &str) -> Vec<Report> {
    vec![
        js_tests::parse(cx, text),
        mocha::parse(cx, text),
        node_test::parse(cx, text),
        cargo::parse(cx, text),
        go(cx, text),
        pytest::parse(cx, text),
        unittest::parse(cx, text),
        mypy::parse(cx, text),
        tsc::parse(cx, text),
        golangci::parse(cx, text),
        biome::parse(cx, text),
        prettier::parse(cx, text),
        lint_lines::parse(cx, text),
    ]
}

static GO_PASSED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*--- PASS: (\S+) \(").expect("valid regex"));

/// Go tests, which `go test` prints without `-json`. Those that passed only with `-v`.
fn go(cx: &Cx, text: &str) -> Report {
    let lines: Vec<&str> = text.lines().collect();
    let mut failures = Vec::new();
    if text.contains("--- FAIL: ") {
        for f in crate::log_tests(cx.check, text) {
            let Some((from, to)) = f.log_lines else {
                continue;
            };
            let at = usize::try_from(from).unwrap_or(1) - 1;
            if !lines[at].trim_start().starts_with("--- FAIL: ") {
                continue;
            }
            let to = usize::try_from(to).unwrap_or(at + 1).min(lines.len());
            let body: Vec<&str> = lines[at + 1..to]
                .iter()
                .take_while(|l| l.starts_with([' ', '\t']))
                .copied()
                .collect();
            let end = from + body.len() as u64;
            let file = f.file.as_deref().map(|p| cx.path(p));
            let body = body.join("\n");
            failures.push(cx.failure(
                f.test_id,
                file,
                f.line,
                &f.message,
                Some(&body),
                Some((from, end)),
            ));
        }
    }
    let passed = lines.iter().filter_map(|l| GO_PASSED.captures(l));
    let mut tests: Vec<TestRun> = passed
        .map(|c| TestRun {
            name: c[1].to_string(),
            ..TestRun::default()
        })
        .collect();
    tests.extend(failures.iter().map(|f| TestRun {
        name: f.test_id.clone().unwrap_or_default(),
        failed: f.test_id.clone(),
        ..TestRun::default()
    }));
    Report {
        failures,
        tests,
        ..Report::default()
    }
}

/// Lines of a block, from the `at`th to the last one before `end` that isn't blank. Gives the text
/// and the number of the last line, counted from 1.
pub(super) fn block(lines: &[&str], at: usize, end: usize) -> (String, u64) {
    let mut end = end.min(lines.len());
    while end > at && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    (lines[at.min(end)..end].join("\n"), end.max(1) as u64)
}

/// What a package manager says after the script it ran has failed.
pub(super) fn wrap_up(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("npm error") || line.starts_with("npm ERR!") || line.contains("ELIFECYCLE")
}
