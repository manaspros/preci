//! How long the answer takes for the biggest log that preci reads, 8 MiB, full of failures of one
//! tool. Slow in a debug build, so it runs only when asked:
//! `cargo test --release -p preci-digest --test speed -- --ignored --nocapture`.

use std::path::Path;
use std::time::{Duration, Instant};

use preci_core::config::{CheckKind, ReportFormat};
use preci_core::report::{CheckResult, RunReport};
use preci_digest::parse::{ParseInput, parse_in};
use preci_digest::{RanTests, Seen, output, render_agent_with_logs};

const SIZE: usize = 8 * 1024 * 1024;
const LIMIT: Duration = Duration::from_secs(2);

/// `start`, then `part` with a new number each time until the log is full, then `end`.
fn log(start: &str, part: &str, end: &str) -> String {
    let mut text = start.to_string();
    let mut n = 0;
    while text.len() + part.len() + end.len() < SIZE {
        n += 1;
        text.push_str(&part.replace("{n}", &n.to_string()));
    }
    text.push_str(end);
    text
}

fn answer(dir: &Path, text: &str, format: Option<ReportFormat>) -> (usize, Duration) {
    let path = dir.join("check.log");
    std::fs::write(&path, if format.is_some() { "" } else { text }).unwrap();
    let began = Instant::now();
    let input = ParseInput {
        check: "check",
        kind: CheckKind::Test,
        report: format.as_ref().map(|f| (f, text.as_bytes())),
        parser: None,
        log: &path,
    };
    let parsed = parse_in(&input, Some(dir));
    let read = began.elapsed();
    let ids = parsed.failures.iter().filter_map(|f| f.test_id.as_deref());
    let again: &RanTests = &parsed.tests;
    let seen = ids
        .filter(|id| matches!(again.seen(id, None, &parsed.tests), Seen::Failed))
        .count();
    let mut failures = parsed.failures;
    let found = failures.len().max(seen);
    output::keep(&path, &mut failures).unwrap();
    let kept = began.elapsed();
    // Only the test makes the report from JSON.
    let check: CheckResult = serde_json::from_value(serde_json::json!({
        "name": "check", "status": "failed", "duration_ms": 1, "exit_code": 1,
        "log_path": path, "failures": failures, "tests_run": null,
    }))
    .unwrap();
    let report: RunReport = serde_json::from_value(serde_json::json!({
        "id": "r_12345678", "commit": "c", "base": null,
        "started_at": "2026-12-24T10:00:00Z", "duration_ms": 1,
        "checks": [check], "guard": [], "compliance": "compliant", "config_hash": "h",
    }))
    .unwrap();
    let began = Instant::now();
    let said = render_agent_with_logs(&report);
    let shown = began.elapsed();
    print!("read {read:.1?}, kept {kept:.1?}, shown {shown:.1?}, ");
    assert!(said.chars().count() <= 1600, "{said}");
    (found, kept + shown)
}

#[test]
#[ignore = "only means something in a release build"]
fn the_longest_log_is_answered_in_two_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let rule = "-".repeat(70);
    let double = "=".repeat(70);
    let logs = [
        (
            "vitest",
            None,
            log(
                "",
                " FAIL  t/a{n}.test.js > shop > adds {n}\nAssertionError: expected {n} to be 0\n\n- Expected\n+ Received\n\n- 0\n+ {n}\n\n ❯ t/a{n}.test.js:2:75\n\n",
                " Tests  9 failed (9)\n",
            ),
        ),
        (
            "vitest names in a row",
            None,
            log(
                "",
                " FAIL  t/a.test.js > shop > adds {n}\n",
                "AssertionError: no\n",
            ),
        ),
        (
            "vitest long message",
            None,
            log(
                &" FAIL  t/a.test.js > shop > adds\n".repeat(20_000),
                "a line of the message {n}\n",
                "",
            ),
        ),
        (
            "jest",
            None,
            log(
                "FAIL t/a.test.js\n",
                "  ● shop › adds {n}\n\n    Expected: 0\n    Received: {n}\n\n      at x (t/a.test.js:44:24)\n\n",
                "Tests:  9 failed, 9 total\n",
            ),
        ),
        (
            "mocha",
            None,
            log(
                "  9 failing\n\n",
                "  {n}) shop\n       adds {n}:\n     AssertionError: no {n}\n      at x (t/a.js:3:4)\n\n",
                "",
            ),
        ),
        (
            "mocha that passed",
            None,
            log(
                "  shop\n",
                "    ✔ adds {n}\n",
                "\n  9 passing (1s)\n  1 failing\n\n  1) shop\n       costs:\n     Error: no\n",
            ),
        ),
        (
            "tap",
            None,
            log(
                "TAP version 13\n",
                "# Subtest: adds {n}\nnot ok {n} - adds {n}\n  ---\n  duration_ms: 1\n  error: 'no {n}'\n  ...\n",
                "# tests 9\n# fail 9\n",
            ),
        ),
        (
            "tap without ends",
            None,
            log(
                "TAP version 13\n",
                "# Subtest: adds {n}\nnot ok {n} - adds {n}\n  ---\n",
                "# tests 9\n# fail 9\n",
            ),
        ),
        (
            "spec",
            None,
            log(
                "✖ failing tests:\n",
                "\ntest at t/a.js:1:2\n✖ adds {n} (1ms)\n  Error: no {n}\n      at x (t/a.js:3:4)\n",
                "",
            ),
        ),
        (
            "unittest",
            None,
            log(
                "",
                &format!(
                    "{double}\nFAIL: test_a{{n}} (shop.T.test_a{{n}})\n{rule}\nTraceback (most recent call last):\n  File \"shop.py\", line 3, in test_a\nAssertionError: {{n}}\n\n"
                ),
                &format!("{rule}\nRan 9 tests in 1s\n\nFAILED (failures=9)\n"),
            ),
        ),
        (
            "unittest without ends",
            None,
            log(
                "",
                &format!("{double}\nFAIL: test_a{{n}} (shop.T.test_a{{n}})\n"),
                "Ran 9 tests in 1s\n",
            ),
        ),
        (
            "cargo",
            None,
            log(
                "",
                "test shop::adds_{n} ... FAILED\n",
                "\nfailures:\n\n---- shop::adds_1 stdout ----\n\nthread 'shop::adds_1' panicked at src/lib.rs:7:5:\nno\n\ntest result: FAILED. 0 passed; 9 failed; 0 ignored;\n",
            ),
        ),
        (
            "cargo with words",
            None,
            log(
                "",
                "test shop::adds_{n} ... FAILED\n---- shop::adds_{n} stdout ----\n\nthread 'shop::adds_{n}' panicked at src/lib.rs:7:5:\nno\n\n",
                "test result: FAILED. 0 passed; 9 failed; 0 ignored;\n",
            ),
        ),
        (
            "go",
            None,
            log(
                "",
                "--- FAIL: TestA{n} (0.00s)\n    a_test.go:7: want {n}\n",
                "FAIL\n",
            ),
        ),
        (
            "pytest",
            None,
            log(
                "=== FAILURES ===\n",
                "____ test_a{n} ____\n\n>   assert {n} == 0\nE   assert {n} == 0\n\ntest_a.py:3: AssertionError\n",
                "=== short test summary info ===\nFAILED test_a.py::test_a1 - no\n=== 9 failed in 1.0s ===\n",
            ),
        ),
        (
            "pytest summary",
            None,
            log(
                "=== FAILURES ===\n____ test_a1 ____\nE   no\n=== short test summary info ===\n",
                "FAILED test_a.py::test_a{n} - no\n",
                "=== 9 failed in 1.0s ===\n",
            ),
        ),
        (
            "eslint",
            None,
            log(
                "/x/a.js\n",
                "  {n}:7  error  'v{n}' is not defined  no-undef\n",
                "\n✖ 9 problems (9 errors, 0 warnings)\n",
            ),
        ),
        (
            "eslint warnings",
            None,
            log(
                "/x/a.js\n",
                "  {n}:7  warning  'v{n}' is not defined  no-undef\n",
                "\n✖ 9 problems (0 errors, 9 warnings)\n",
            ),
        ),
        (
            "biome",
            None,
            log(
                "",
                "src/a{n}.js:2:5 lint/suspicious/noDebugger ━━━━━━━━━━\n\n  × This is a debugger statement {n}.\n\n",
                "Checked 1 file.\n",
            ),
        ),
        (
            "tsc",
            None,
            log(
                "",
                "src/a{n}.ts(2,5): error TS2322: Type {n} is not assignable.\n",
                "",
            ),
        ),
        (
            "mypy",
            None,
            log(
                "",
                "src/a{n}.py:2: error: Incompatible {n}  [assignment]\n",
                "Found 9 errors in 9 files\n",
            ),
        ),
        (
            "rustc",
            None,
            log(
                "",
                "error[E0425]: cannot find value `x{n}`\n --> src/lib.rs:{n}:5\n  |\n7 |     x{n}\n\n",
                "",
            ),
        ),
        (
            "many tests, long message",
            None,
            log(
                &(0..60_000)
                    .map(|n| format!(" FAIL  t/a.test.js > shop > adds {n}\n"))
                    .collect::<String>(),
                "a line of the message {n}\n",
                "",
            ),
        ),
        (
            "eslint in many files",
            None,
            log(
                "",
                "/x/a{n}.js\n  {n}:7  error  'v{n}' is not defined  no-undef\n",
                "",
            ),
        ),
        (
            "eslint behind turbo",
            None,
            log(
                "• Packages in scope: api\n",
                "api:lint: /x/a{n}.js\napi:lint:   {n}:7  error  'v{n}' is not defined  no-undef\n",
                "",
            ),
        ),
        (
            "words",
            None,
            log("", "error: something {n} at src/a{n}.c:7\n", ""),
        ),
        (
            "one line",
            None,
            log("", "error: something {n} at src/a{n}.c:7 ", ""),
        ),
        (
            "colours",
            None,
            log(
                "",
                "\u{1b}[?25l\u{1b}[31merror: \u{1b}[1msomething {n}\u{1b}[0m at src/a{n}.c:7\n",
                "",
            ),
        ),
        (
            "colours without ends",
            None,
            log("", "\u{1b}]8;;http://a/{n}", "\n"),
        ),
        (
            "junit",
            Some(ReportFormat::Junit),
            log(
                "<testsuites><testsuite name=\"s\">",
                "<testcase classname=\"t/a{n}.test.js\" name=\"adds {n}\"><failure message=\"no {n}\">trace</failure></testcase>",
                "</testsuite></testsuites>",
            ),
        ),
        (
            "junit of one name",
            Some(ReportFormat::Junit),
            log(
                "<testsuites><testsuite name=\"s\">",
                "<testcase classname=\"t/a{n}.test.js\" name=\"adds\"><failure message=\"no\">trace</failure></testcase>",
                "</testsuite></testsuites>",
            ),
        ),
    ];
    let mut slow = Vec::new();
    for (name, format, text) in logs {
        // Other programs take time too, so one quick try of a few is the answer.
        let (mut found, mut took, mut tries) = (0, Duration::MAX, 0);
        while tries < 5 && took > LIMIT {
            let (n, time) = answer(dir.path(), &text, format);
            (found, took, tries) = (n, took.min(time), tries + 1);
        }
        println!(
            "{name:<24}{found:>8} failures {:>7} ms, try {tries}",
            took.as_millis()
        );
        if took > LIMIT {
            slow.push(name);
        }
    }
    assert!(slow.is_empty(), "over 2 seconds: {slow:?}");
}
