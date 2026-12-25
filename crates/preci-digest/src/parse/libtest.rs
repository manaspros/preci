//! libtest's `--format json` (one JSON object per line), as printed by
//! `cargo test -- -Z unstable-options --format json`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::{Cx, Report, TestRun, to_u32};

/// `thread 'tests::adds' (68696) panicked at src\lib.rs:15:9:`; the thread id is newer rustc.
static PANIC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"panicked at (.+?):(\d+):\d+:?\s*$").expect("valid regex"));

pub(super) fn parse(cx: &Cx, body: &[u8]) -> Option<Report> {
    let text = std::str::from_utf8(body).ok()?;
    let mut failures = Vec::new();
    let mut tests_run: u32 = 0;
    let mut tests = Vec::new();
    let mut saw_event = false;

    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(kind) = v.get("type").and_then(Value::as_str) else {
            continue;
        };
        saw_event = true;
        if kind != "test" {
            continue;
        }
        let name = v.get("name").and_then(Value::as_str).unwrap_or("");
        let mut ran = |failed: bool| {
            tests.push(TestRun {
                name: name.to_string(),
                failed: failed.then(|| name.to_string()),
                ..TestRun::default()
            });
        };
        match v.get("event").and_then(Value::as_str) {
            Some("ok") => {
                tests_run += 1;
                ran(false);
            }
            // `timeout` is no result: it says after a minute that the test is still running.
            Some("failed") => {
                tests_run += 1;
                ran(true);
                let stdout = v.get("stdout").and_then(Value::as_str).unwrap_or("");
                failures.push(failure(cx, name, stdout));
            }
            _ => {}
        }
    }
    saw_event.then_some(Report {
        failures,
        tests_run: Some(tests_run),
        tests,
        ..Report::default()
    })
}

fn failure(cx: &Cx, name: &str, stdout: &str) -> preci_core::report::Failure {
    let lines: Vec<&str> = stdout.lines().collect();
    let panic_at = lines.iter().position(|l| PANIC.is_match(l));
    let (file, line, message) = match panic_at {
        Some(i) => {
            let caps = PANIC.captures(lines[i]).expect("matched above");
            let message = lines[i + 1..]
                .iter()
                .find(|l| !l.trim().is_empty())
                .copied()
                .unwrap_or("test panicked");
            (
                Some(cx.path(&caps[1])),
                caps[2].parse::<u64>().ok().and_then(to_u32),
                message,
            )
        }
        None => (
            None,
            None,
            lines
                .iter()
                .find(|l| !l.trim().is_empty())
                .copied()
                .unwrap_or("test failed"),
        ),
    };
    cx.failure(
        Some(name.to_string()),
        file,
        line,
        message,
        Some(stdout),
        None,
    )
}
