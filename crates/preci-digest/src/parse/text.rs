//! Reads the plain output of a check by its shape, for the many ways to call a tool that leave no
//! report: a script, `make`, or a runner of a monorepo. Each parser takes only lines that its tool
//! alone writes, so all of them read the same text.

use super::{Cx, Report, biome, cargo, golangci, js_tests, lint_lines, mocha, mypy, node_test};
use super::{prettier, pytest, runners, tsc, unittest};

/// A tool's own output. `lines[i]` is line `i + 1`.
pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    let mut all = Report {
        failures: Vec::new(),
        tests_run: None,
    };
    for part in runners::split(cx, log) {
        let text = part.text();
        let found = tools(cx, &text);
        // Several tools write `3 failed`, so more than one parser may count the same tests.
        if let Some(n) = found.iter().filter_map(|r| r.tests_run).max() {
            all.tests_run = Some(all.tests_run.unwrap_or(0) + n);
        }
        for mut found in found {
            for f in &mut found.failures {
                part.place(f);
            }
            for f in found.failures {
                let known = all.failures.iter().any(|g| {
                    (&g.test_id, &g.file, g.line, &g.message)
                        == (&f.test_id, &f.file, f.line, &f.message)
                });
                if !known {
                    all.failures.push(f);
                }
            }
        }
    }
    all.failures.sort_by_key(|f| f.log_lines);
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

/// Failed Go tests, which `go test` prints without `-json`.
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
    Report {
        failures,
        tests_run: None,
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
