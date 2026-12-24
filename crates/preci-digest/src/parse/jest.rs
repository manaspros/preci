//! Jest's `--json` output, which vitest's `--reporter=json` also writes.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::{Cx, Report, strip_error_prefix, to_u32};

/// `file.ts:LINE:COL` in a stack frame.
static FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([^\s:()]+\.(?:tsx?|jsx?|mjs|cjs|mts|cts)):(\d+):\d+").expect("valid regex")
});

pub(super) fn parse(cx: &Cx, body: &[u8]) -> Option<Report> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let results = v.get("testResults")?.as_array()?;

    let mut failures = Vec::new();
    let mut tests_run: u32 = 0;

    for suite in results {
        let name = suite.get("name").and_then(Value::as_str).unwrap_or("");
        let file = (!name.is_empty()).then(|| cx.path(name));
        let assertions = suite
            .get("assertionResults")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();

        for a in assertions {
            let status = a.get("status").and_then(Value::as_str).unwrap_or("");
            match status {
                "passed" => tests_run += 1,
                "failed" => {
                    tests_run += 1;
                    failures.push(assertion_failure(cx, file.as_deref(), a));
                }
                _ => {}
            }
        }

        // A suite that failed without any failing assertion never ran its tests: syntax error,
        // import failure, bad config.
        let suite_failed = suite.get("status").and_then(Value::as_str) == Some("failed");
        let any_failed = assertions
            .iter()
            .any(|a| a.get("status").and_then(Value::as_str) == Some("failed"));
        if suite_failed && !any_failed {
            let message = suite.get("message").and_then(Value::as_str).unwrap_or("");
            let message = if message.trim().is_empty() {
                "test suite failed to run"
            } else {
                message
            };
            failures.push(cx.failure(None, file.clone(), None, message, None, None));
        }
    }

    Some(Report {
        failures,
        tests_run: Some(tests_run),
    })
}

fn assertion_failure(cx: &Cx, suite_file: Option<&str>, a: &Value) -> preci_core::report::Failure {
    let title = a.get("title").and_then(Value::as_str).unwrap_or("");
    let mut parts: Vec<&str> = a
        .get("ancestorTitles")
        .and_then(Value::as_array)
        .map(|xs| xs.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    parts.push(title);
    let test_id = parts.join(" › ");

    let messages: Vec<&str> = a
        .get("failureMessages")
        .and_then(Value::as_array)
        .map(|xs| xs.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let first = messages.first().copied().unwrap_or("");
    let message = strip_error_prefix(first.trim_start());

    // The stack frame inside the test file is the precise line; the declared location is the
    // `it(...)` line, which differs when the assertion is further down.
    let frame_line = suite_file.and_then(|f| {
        FRAME
            .captures_iter(first)
            .find(|m| cx.path(&m[1]) == f)
            .and_then(|m| m[2].parse::<u64>().ok())
            .and_then(to_u32)
    });
    let declared = a
        .get("location")
        .and_then(|l| l.get("line"))
        .and_then(Value::as_u64)
        .and_then(to_u32);

    // All of the messages are in the detail, so only the first line is needed here.
    let message = message.lines().next().unwrap_or("");
    let detail = messages.join("\n\n");
    cx.failure(
        Some(test_id),
        suite_file.map(str::to_string),
        frame_line.or(declared),
        message,
        Some(&detail),
        None,
    )
}
