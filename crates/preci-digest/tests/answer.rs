//! What an agent gets for a failure of each tool: everything a repair needs, in no more characters
//! than the tool took to say it. The outputs are real; see `tests/data/README.md`.

use std::path::{Path, PathBuf};

use preci_core::config::{CheckKind, ReportFormat};
use preci_core::report::{CheckResult, CheckStatus, Novelty, OnBase, RunId, RunReport};
use preci_digest::parse::{ParseInput, parse_in};
use preci_digest::{fallback_failures, output, render_agent, render_agent_with_logs};

fn data(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(rel)
}

/// Reads `log` as the pipeline does, with the tool's report when it wrote one.
fn check(
    kind: CheckKind,
    log: &Path,
    report: Option<(ReportFormat, &str)>,
    root: &str,
) -> CheckResult {
    let body = report
        .as_ref()
        .map(|(_, rel)| std::fs::read(data(rel)).unwrap());
    let input = ParseInput {
        check: "check",
        kind,
        report: report
            .as_ref()
            .zip(body.as_deref())
            .map(|((f, _), b)| (f, b)),
        parser: None,
        log,
    };
    let mut failures = parse_in(&input, Some(Path::new(root))).failures;
    if failures.is_empty() {
        failures = fallback_failures("check", kind, log);
    }
    for f in &mut failures {
        f.novelty = Novelty::New;
    }
    output::keep(log, &mut failures).unwrap();
    CheckResult {
        name: "check".into(),
        status: CheckStatus::Failed,
        duration_ms: 1000,
        exit_code: Some(1),
        log_path: log.to_path_buf(),
        failures,
        tests_run: None,
        not_started: None,
        eval: None,
        quarantined: Vec::new(),
        quarantine_ends: Default::default(),
        fixable: false,
        ran_on: None,
        resources: None,
        on_base: None,
        central: false,
    }
}

fn run(checks: Vec<CheckResult>) -> RunReport {
    let json = serde_json::json!({
        "id": "r_12345678", "commit": "c", "base": null,
        "started_at": "2026-12-24T10:00:00Z", "duration_ms": 1000,
        "checks": checks, "guard": [], "compliance": "compliant", "config_hash": "h",
    });
    let mut report: RunReport = serde_json::from_value(json).unwrap();
    report.id = RunId("r_12345678".into());
    report
}

/// The answer for one check whose log is a copy of `rel`.
fn answer(kind: CheckKind, rel: &str, report: Option<(ReportFormat, &str)>, root: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::copy(data(rel), &log).unwrap();
    render_agent_with_logs(&run(vec![check(kind, &log, report, root)]))
}

#[track_caller]
fn says(answer: &str, facts: &[&str]) {
    let slashed = answer.replace('\\', "/");
    for fact in facts {
        assert!(slashed.contains(fact), "no {fact:?} in:\n{answer}");
    }
    assert!(answer.chars().count() <= 1600, "too long:\n{answer}");
}

/// The three planted failures of the shop: a wrong price, a wrong key and a wrong currency.
const SHOP: [&str; 7] = [
    "multiplies the price",
    "253",
    "750",
    "reads the user name",
    "builds the cart",
    "USD",
    "EUR",
];

#[test]
fn every_test_tool_gives_all_that_a_repair_needs() {
    for (rel, root) in [
        ("mocha/mocha.txt", "/work/mocha"),
        ("node-test/tap.txt", "/work/nodetest"),
        ("node-test/spec.txt", "/work/nodetest"),
        ("jest/vitest.txt", "/work/vitest"),
        ("jest/jest.txt", "/work/jestcjs"),
    ] {
        let said = answer(CheckKind::Test, rel, None, root);
        says(&said, &SHOP);
        // vitest itself names only the line of the test.
        let place = match rel {
            "jest/vitest.txt" => "test/shop.test.js:48",
            _ => "src/shop.js:2",
        };
        says(&said, &[place]);
        let plain = std::fs::read_to_string(data(rel)).unwrap();
        assert!(
            said.chars().count() < plain.chars().count(),
            "{rel}:\n{said}"
        );
    }
    let said = answer(
        CheckKind::Test,
        "unittest/unittest.txt",
        None,
        "/work/unittest",
    );
    says(
        &said,
        &[
            "test_price",
            "253 != 750",
            "test_user",
            "shop.py:5",
            "profil",
            "test_cart",
            "USD",
            "EUR",
        ],
    );
    let said = answer(CheckKind::Test, "cargo/cargo.txt", None, "/work/app");
    says(
        &said,
        &[
            "multiplies",
            "253",
            "750",
            "src/lib.rs:9",
            "first_of_one",
            "src/lib.rs:2",
            "the len is 1",
        ],
    );
}

#[test]
fn every_linter_and_type_checker_gives_each_finding() {
    use CheckKind::{Lint, Typecheck};
    for (kind, rel, facts) in [
        (
            Lint,
            "biome/biome.txt",
            &[
                "src/a.js",
                "noDoubleEquals",
                "noDebugger",
                "noDuplicateObjectKeys",
                "3",
            ][..],
        ),
        (Lint, "prettier/prettier.txt", &["src/a.js", "src/b.js"]),
        (
            Lint,
            "oxlint/oxlint.txt",
            &["src/a.js:2", "no-debugger", "no-dupe-keys"],
        ),
        (
            Lint,
            "eslint/stylish.txt",
            &["src/a.js", "'missing' is not defined", "no-empty"],
        ),
        (
            Lint,
            "ruff/ruff.txt",
            &["a.py", "F401", "F821", "Undefined name `y`"],
        ),
        (
            Typecheck,
            "mypy/two.txt",
            &["a.py:2", "a.py:4", "arg-type", "return-value"],
        ),
    ] {
        says(&answer(kind, rel, None, "/work/x"), facts);
    }
}

#[test]
fn a_runner_says_which_package() {
    for name in ["turbo", "nx", "nx-stream", "lerna", "pnpm"] {
        let rel = format!("runners/{name}.txt");
        let said = answer(CheckKind::Test, &rel, None, "/work/x");
        says(
            &said,
            &["v is one in api", "i.test.js:3", "expected 42 to be 1"],
        );
    }
}

/// The one line above the tool's own words is all that may be added to them.
#[test]
fn a_short_output_is_quoted_and_nothing_is_added_below() {
    for (kind, rel) in [
        (CheckKind::Typecheck, "mypy/two.txt"),
        (CheckKind::Lint, "prettier/prettier.txt"),
        (CheckKind::Lint, "oxlint/oxlint.txt"),
    ] {
        let said = answer(kind, rel, None, "/work/x");
        let (_, below) = said.split_once('\n').unwrap();
        let plain = std::fs::read_to_string(data(rel)).unwrap();
        assert!(
            below.chars().count() <= plain.trim().chars().count(),
            "{rel}:\n{said}"
        );
    }
}

/// The reader starts at the root of the repo, the tool in its own folder.
#[test]
fn a_quote_names_files_from_the_root_of_the_repo() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    let text = "src/b.ts(2,28): error TS2322: wrong type\nsrc\\b.ts(3,1): error TS2322: again\nsrc/bb.tsx is fine\n";
    std::fs::write(&log, text).unwrap();
    let mut c = check(CheckKind::Typecheck, &log, None, "/work/x");
    assert_eq!(c.failures.len(), 2);
    for f in &mut c.failures {
        f.file = Some("packages/a/src/b.ts".into());
    }
    let said = render_agent_with_logs(&run(vec![c]));
    says(
        &said,
        &[
            "\npackages/a/src/b.ts(2,28): error",
            "\npackages/a/src/b.ts(3,1): error",
            "\nsrc/bb.tsx is fine",
        ],
    );
}

#[test]
fn an_output_of_one_line_stands_beside_its_check() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::write(&log, "error: boom\n").unwrap();
    let said = render_agent_with_logs(&run(vec![check(CheckKind::Other, &log, None, "/work/x")]));
    let (_, below) = said.split_once('\n').unwrap();
    assert_eq!(below, "check ✗ NEW  error: boom");
}

#[test]
fn an_unknown_tool_is_shown_by_the_end_of_its_output() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    let mut text = String::new();
    for i in 0..500 {
        text.push_str(&format!(
            "\u{1b}[32mstep {i}\u{1b}[0m\rstep {i} of 500 done\n"
        ));
    }
    text.push_str("\u{1b}[31mBROKEN\u{1b}[0m config/site.yaml line 14: port must be a number, got \"eighty\"\n2 problems\n");
    std::fs::write(&log, &text).unwrap();
    let said = render_agent_with_logs(&run(vec![check(CheckKind::Test, &log, None, "/work/x")]));
    says(
        &said,
        &[
            "BROKEN config/site.yaml line 14: port must be a number, got \"eighty\"",
            "2 problems",
            "step 499 of 500 done",
            "preci log r_12345678 check",
        ],
    );
    assert!(!said.contains('\u{1b}'));

    // All of a short one.
    std::fs::write(&log, "it broke\nat config/site.yaml line 14\n").unwrap();
    let said = render_agent_with_logs(&run(vec![check(CheckKind::Test, &log, None, "/work/x")]));
    let (_, below) = said.split_once('\n').unwrap();
    assert_eq!(below, "it broke\nat config/site.yaml line 14");
}

#[test]
fn failures_that_were_not_read_are_counted() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    let text = std::fs::read_to_string(data("cargo/cargo.txt")).unwrap();
    let text = text.replace("0 passed; 2 failed", "0 passed; 5 failed");
    // So long that it isn't quoted.
    std::fs::write(&log, format!("{}{text}", "building\n".repeat(400))).unwrap();
    let said = render_agent_with_logs(&run(vec![check(CheckKind::Test, &log, None, "/work/app")]));
    says(
        &said,
        &[
            "the tool counts 5 failures, preci could read 2",
            "preci log r_12345678 check",
        ],
    );
}

/// vitest and eslint write to a file with the reporter that preci asks for.
#[test]
fn the_log_has_what_the_tool_wrote_to_its_report() {
    let dir = tempfile::tempdir().unwrap();
    for (format, rel) in [
        (ReportFormat::Junit, "junit/vitest.xml"),
        (ReportFormat::EslintJson, "eslint/eslint.json"),
    ] {
        let log = dir.path().join("check.log");
        for printed in ["", "no end", "> vitest run\n\n"] {
            std::fs::write(&log, printed).unwrap();
            let c = check(
                CheckKind::Test,
                &log,
                Some((format, rel)),
                "/work/node-vitest",
            );
            assert!(!c.failures.is_empty());
            let text = std::fs::read_to_string(&log).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            for f in &c.failures {
                let (from, to) = f.log_lines.unwrap();
                let block = lines[from as usize - 1..to as usize].join("\n");
                assert!(block.starts_with('✗'), "{printed:?}: {block}");
                assert!(block.contains(&f.message), "{block}");
                assert!(block.contains(f.detail.as_deref().unwrap_or("")), "{block}");
            }
            // The answer doesn't take that for the tool's output.
            let said = render_agent_with_logs(&run(vec![c]));
            assert!(
                !said.contains("from the report that the tool wrote"),
                "{said}"
            );
        }
    }
}

/// A report from elsewhere names files that this computer must not open.
#[test]
fn without_the_logs_nothing_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::copy(data("mypy/two.txt"), &log).unwrap();
    let report = run(vec![check(CheckKind::Typecheck, &log, None, "/work/x")]);
    let before = render_agent(&report);
    std::fs::remove_file(&log).unwrap();
    assert_eq!(render_agent(&report), before);
    says(&before, &["a.py:2", "a.py:4"]);
}

/// A copy that leaves this computer has the place of a compiler error, but no line of code.
#[test]
fn what_is_sent_has_no_line_of_code() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    let text = "error[E0308]: mismatched types\n --> src/pay.rs:2:5\n  |\n2 |     let card = \"4711\";\n  |     ^^^^\n";
    std::fs::write(&log, text).unwrap();
    let report = run(vec![check(CheckKind::Build, &log, None, "/work/x")]);
    let sent = preci_digest::render_for_sending(&report);
    says(&sent, &["mismatched types", "src/pay.rs:2"]);
    assert!(!sent.contains("4711"), "{sent}");
}

/// `go test -json` writes the result of a test behind its words. By itself Go prints it above.
#[test]
fn a_go_log_in_json_is_quoted_as_go_prints_it() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    let mut text = String::new();
    for (test, said) in [
        ("TestA", "=== RUN   TestA\\n"),
        ("TestA", "    a_test.go:7: want 1\\n"),
        ("TestA", "--- FAIL: TestA (0.00s)\\n"),
        ("TestB", "    a_test.go:9: want 2\\n"),
        ("TestB", "--- FAIL: TestB (0.00s)\\n"),
    ] {
        text.push_str(&format!(
            "{{\"Time\":\"2026-12-24T10:00:00Z\",\"Action\":\"output\",\"Package\":\"app\",\"Test\":\"{test}\",\"Output\":\"{said}\"}}\n"
        ));
    }
    std::fs::write(&log, text).unwrap();
    let printed = output::read(&log).unwrap();
    let lines: Vec<&str> = printed.lines.iter().map(|(_, l)| l.as_str()).collect();
    assert_eq!(
        lines,
        [
            "--- FAIL: TestA (0.00s)",
            "    a_test.go:7: want 1",
            "--- FAIL: TestB (0.00s)",
            "    a_test.go:9: want 2",
        ]
    );
}

/// `eslint . && node scripts/licenses.js`: the first has only warnings and passes, the second fails.
#[test]
fn warnings_do_not_hide_what_failed_after_them() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    let mut eslint = String::from("\n/work/x/src/a.js\n");
    for i in 1..200 {
        eslint.push_str(&format!(
            "  {i}:7  warning  'v{i}' is defined but never used  no-unused-vars\n"
        ));
    }
    eslint.push_str("\n✖ 199 problems (0 errors, 199 warnings)\n\n");
    let biome = "src/a.js:2:5 lint/suspicious/noDebugger ━━━━━━━━━━\n\n  ! This is a debugger statement.\n\nChecked 1 file in 5ms. No fixes applied.\n";
    for warnings in [eslint.as_str(), biome] {
        std::fs::write(&log, format!("{warnings}GPL license found in foo\n")).unwrap();
        let report = run(vec![check(CheckKind::Lint, &log, None, "/work/x")]);
        says(
            &render_agent_with_logs(&report),
            &["GPL license found in foo"],
        );
        says(&render_agent(&report), &["GPL license found in foo"]);
    }
}

/// A linter quotes names from the code, and a rule of one's own can say anything.
#[test]
fn what_is_sent_has_no_words_of_a_linter() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::copy(data("eslint/stylish.txt"), &log).unwrap();
    let report = run(vec![check(CheckKind::Lint, &log, None, "/work/eslint")]);
    says(&render_agent(&report), &["'missing' is not defined"]);
    let sent = preci_digest::render_for_sending(&report);
    says(&sent, &["no-undef", "src/b.js:1"]);
    assert!(!sent.contains("is not defined"), "{sent}");
}

#[test]
fn control_codes_of_a_report_are_removed() {
    let said = "\u{1b}[?25l\u{1b}]8;;https://x.test\u{7}docs\u{1b}]8;;\u{7} \u{1b}[31mexpected 1\u{1b}[39m\u{1b}[?25h";
    let json = serde_json::json!({"testResults": [{"name": "a.test.js", "status": "failed",
        "assertionResults": [{"title": "adds", "status": "failed", "failureMessages": [said]}]}]});
    let json = json.to_string();
    let input = ParseInput {
        check: "check",
        kind: CheckKind::Test,
        report: Some((&ReportFormat::JestJson, json.as_bytes())),
        parser: None,
        log: Path::new("none"),
    };
    let found = parse_in(&input, None).failures;
    assert_eq!(found[0].message, "docs expected 1");
    assert_eq!(found[0].detail.as_deref(), Some("docs expected 1"));
}

#[test]
fn the_tools_own_count_is_found_behind_a_prefix_and_with_errors() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    for (line, count) in [
        ("      Tests  2 failed | 3 passed (5)", 2),
        ("@m/api:test:       Tests  2 failed | 3 passed (5)", 2),
        ("packages/api test:       Tests  2 failed | 3 passed (5)", 2),
        ("@m/api: Tests:       2 failed, 3 passed, 5 total", 2),
        ("===== 1 failed, 3 passed, 2 errors in 0.12s =====", 3),
        ("===== 2 errors in 0.12s =====", 2),
    ] {
        std::fs::write(&log, format!("{line}\n")).unwrap();
        assert_eq!(output::read(&log).unwrap().counted, Some(count), "{line}");
    }
}

/// What the parsers read from `text` when it is the log of a check that failed.
fn read_text(kind: CheckKind, text: &str, root: &Path) -> Vec<preci_core::report::Failure> {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::write(&log, text).unwrap();
    let input = ParseInput {
        check: "check",
        kind,
        report: None,
        parser: None,
        log: &log,
    };
    parse_in(&input, Some(root)).failures
}

fn files(found: &[preci_core::report::Failure]) -> Vec<(&str, Option<&str>)> {
    found
        .iter()
        .map(|f| (f.test_id.as_deref().unwrap_or(""), f.file.as_deref()))
        .collect()
}

/// jest writes ` FAIL ` and the path, with colours also ` project ` before it.
#[test]
fn a_header_of_jest_with_spaces_or_a_project_is_read() {
    let block = |head: &str, test: &str| format!("{head}\n  ● {test}\n\n    boom in {test}\n\n");
    let log = block(" FAIL  web/a.test.js", "shop › adds")
        + &block(" FAIL  my api/b.test.js (5.1 s)", "user › reads")
        + &block(" FAIL   api  api/c.test.js", "list › sorts")
        + "Tests:       3 failed, 3 total\n";
    let found = read_text(CheckKind::Test, &log, Path::new("/none"));
    assert_eq!(
        files(&found),
        [
            ("shop › adds", Some("web/a.test.js")),
            ("user › reads", Some("my api/b.test.js")),
            ("list › sorts", Some("api/c.test.js")),
        ]
    );
    let detail = found[0].detail.clone().unwrap_or_default();
    assert!(!detail.contains("b.test.js"), "{detail}");
}

/// Without colours, `FAIL api api/b.test.js` can be a project and a path, or a path with a space.
#[test]
fn a_header_that_cannot_be_read_for_certain_gives_no_file() {
    let block = |head: &str, test: &str| format!("{head}\n  ● {test}\n\n    boom in {test}\n\n");
    let log = block("FAIL web/a.test.js", "adds")
        + &block("FAIL api api/b.test.js", "reads")
        + &block("FAIL my web/c.test.js", "writes")
        + "Tests:       3 failed, 3 total\n";
    let found = read_text(CheckKind::Test, &log, Path::new("/none"));
    assert_eq!(
        files(&found),
        [
            ("adds", Some("web/a.test.js")),
            ("reads", None),
            ("writes", None)
        ]
    );
    // Only one of the ways to read it is a file that is there.
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("api")).unwrap();
    std::fs::write(dir.path().join("api/b.test.js"), "").unwrap();
    let found = read_text(CheckKind::Test, &log, dir.path());
    assert_eq!(files(&found)[1], ("reads", Some("api/b.test.js")));
}

#[test]
fn a_header_of_vitest_with_spaces_or_a_project_is_read() {
    let log = " FAIL  web/a.test.js > adds\nAssertionError: boom a\n\n FAIL  my web/b.test.js > reads\nAssertionError: boom b\n\n FAIL   api  api/c.test.js > sorts\nAssertionError: boom c\n\n      Tests  3 failed (3)\n";
    let found = read_text(CheckKind::Test, log, Path::new("/none"));
    assert_eq!(
        files(&found),
        [
            ("adds", Some("web/a.test.js")),
            ("reads", Some("my web/b.test.js")),
            ("sorts", Some("api/c.test.js")),
        ]
    );
    let detail = found[0].detail.clone().unwrap_or_default();
    assert!(!detail.contains("boom b"), "{detail}");
}

/// Two tests of one name, both raising in a helper: which section is whose isn't said.
#[test]
fn pytest_does_not_give_a_test_the_place_of_another() {
    let section = |helper: &str| {
        format!("___________ test_x ___________\n\n>   {helper}()\n\n{helper}.py:3: ValueError\n")
    };
    let log = format!(
        "=========== FAILURES ===========\n{}{}=========== short test summary info ===========\nFAILED a/test_a.py::test_x - ValueError\nFAILED b/test_b.py::test_x - ValueError\n===== 2 failed in 0.1s =====\n",
        section("first"),
        section("second"),
    );
    let found = read_text(CheckKind::Test, &log, Path::new("/none"));
    assert_eq!(
        files(&found),
        [
            ("a/test_a.py::test_x", Some("a/test_a.py")),
            ("b/test_b.py::test_x", Some("b/test_b.py")),
        ]
    );
}

/// A test without a place doesn't take the one of the test after it.
#[test]
fn go_and_jest_names_do_not_take_the_place_of_the_next_block() {
    let log = "=== RUN   TestA\n--- FAIL: TestA (0.00s)\n=== RUN   TestB\n    b_test.go:9: want 2\n--- FAIL: TestB (0.00s)\n    b_test.go:9: want 2\nFAIL\n";
    let found = preci_digest::log_tests("check", log);
    let a = found.iter().find(|f| f.test_id.as_deref() == Some("TestA"));
    assert_eq!(a.map(|f| f.file.clone()), Some(None), "{found:?}");
    let log = "  ● shop › adds\n\n    boom\n\n FAIL  b.test.js\n      at x (src/b.js:4:1)\n";
    let found = preci_digest::log_tests("check", log);
    assert!(found.iter().all(|f| f.file.is_none()), "{found:?}");
}

/// The GPL line has no word of an error, and it stands above the warnings.
#[test]
fn what_stands_above_the_warnings_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    let text = "GPL license found in foo\n\n/work/x/src/a.js\n  1:7  warning  'a' is defined but never used  no-unused-vars\n\n✖ 1 problem (0 errors, 1 warning)\n\n";
    for after in ["", "exit: licence step\n"] {
        std::fs::write(&log, format!("{text}{after}")).unwrap();
        let report = run(vec![check(CheckKind::Lint, &log, None, "/work/x")]);
        let shown = render_agent_with_logs(&report);
        says(&shown, &["GPL license found in foo", "only warnings"]);
        says(&render_agent(&report), &["GPL license found in foo"]);
        if !after.is_empty() {
            says(&shown, &["exit: licence step"]);
        }
    }
}

/// A report with a message and a body of several lines, both with colour codes.
#[test]
fn control_codes_are_removed_from_the_message_and_the_body() {
    let xml = "<testsuites><testsuite name=\"s\"><testcase classname=\"a.test.js\" name=\"adds\"><failure message=\"expected #x1B[32m1#x1B[39m,&#10;received #x1B[31m2#x1B[39m\">at #x1B[90ma.test.js:3#x1B[39m</failure></testcase></testsuite></testsuites>";
    let input = ParseInput {
        check: "check",
        kind: CheckKind::Test,
        report: Some((&ReportFormat::Junit, xml.as_bytes())),
        parser: None,
        log: Path::new("none"),
    };
    let found = parse_in(&input, None).failures;
    let all = format!("{}\n{:?}", found[0].message, found[0].detail);
    assert!(
        all.contains("expected 1") && all.contains("received 2"),
        "{all}"
    );
    assert!(!all.contains("x1B") && !all.contains("\\u{1b}"), "{all}");
}

/// preci can't read this linter, so what it has of it is a piece of its output.
#[test]
fn what_is_sent_has_no_words_of_a_linter_that_preci_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::write(&log, "bad thing: error in secretName\n").unwrap();
    let report = run(vec![check(CheckKind::Lint, &log, None, "/work/x")]);
    says(&render_agent(&report), &["secretName"]);
    let sent = preci_digest::render_for_sending(&report);
    assert!(!sent.contains("secretName"), "{sent}");
}

/// Two tests of this repo that failed, among many that passed.
#[test]
fn failed_tests_of_a_long_cargo_run_are_named_with_their_place() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::copy(data("cargo/two-failed.log"), &log).unwrap();
    let report = run(vec![check(CheckKind::Test, &log, None, "/none")]);
    let shown = render_agent_with_logs(&report);
    says(
        &shown,
        &[
            "a_killed_preci_leaves_no_check_behind",
            "crates/preci-runner/tests/review_g.rs:137",
            "checks_run_with_a_low_priority",
            "crates/preci-runner/tests/review_g.rs:576",
            "left \"Normal\", right \"BelowNormal\"",
        ],
    );
    assert!(!shown.contains("test result: ok"), "{shown}");
}

/// A run that the time limit ended: which test program was running says where to look.
#[test]
fn a_timeout_names_the_test_program_that_was_running() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::copy(data("cargo/timed-out.log"), &log).unwrap();
    let mut ran = check(CheckKind::Test, &log, None, "/none");
    ran.status = CheckStatus::TimedOut;
    ran.duration_ms = 1_500_000;
    let shown = render_agent_with_logs(&run(vec![ran]));
    says(
        &shown,
        &[
            "timed out after 25m in tests/review_fix.rs, 3 test programs passed before",
            "killed after the 1500s timeout",
        ],
    );
    assert!(!shown.contains(" ... ok"), "{shown}");
    assert!(!shown.contains("test result"), "{shown}");
}

/// `log` of a test check that the time limit ended.
fn timed_out(text: &str, root: &Path) -> String {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::write(&log, text).unwrap();
    let mut ran = check(CheckKind::Test, &log, None, &root.to_string_lossy());
    ran.status = CheckStatus::TimedOut;
    ran.duration_ms = 4_000;
    render_agent_with_logs(&run(vec![ran]))
}

const KILLED: &str = "preci: killed after the 4s timeout.\n";

/// Only cargo's own line says which test program was running.
#[test]
fn a_line_that_only_looks_like_cargo_drops_nothing() {
    let vitest = " FAIL  tests/pay.test.js > pay > charges once\nAssertionError: expected 2 to be 1\n ❯ tests/pay.test.js:9:5\n\nRunning e2e suite (chromium)\nstill waiting\n";
    let shown = timed_out(&format!("{vitest}{KILLED}"), Path::new("/none"));
    says(&shown, &["charges once", "tests/pay.test.js:9"]);
    assert!(!shown.contains("in e2e suite"), "{shown}");

    let seed =
        "Error: database seed failed: connection refused\n\nRunning migration (step 1 of 3)\n";
    let shown = timed_out(&format!("{seed}{KILLED}"), Path::new("/none"));
    says(&shown, &["database seed failed"]);
    assert!(!shown.contains("in migration"), "{shown}");
}

/// Also behind a line that is cargo's: what failed or says error stays, and the rest is counted.
#[test]
fn a_timeout_never_drops_a_failure_or_an_error() {
    let cargo = "     Running tests\\slow.rs (target\\debug\\deps\\slow-0123456789abcdef.exe)\ntest quick ... ok\nstill waiting\n";
    let failed = " FAIL  tests/pay.test.js > pay > charges once\nAssertionError: expected 2 to be 1\n ❯ tests/pay.test.js:9:5\n\n";
    let shown = timed_out(&format!("{failed}{cargo}{KILLED}"), Path::new("/none"));
    says(&shown, &["charges once", "tests/pay.test.js:9"]);

    let before = "some step\nanother step\nError: database seed failed\n";
    let shown = timed_out(&format!("{before}{cargo}{KILLED}"), Path::new("/none"));
    says(
        &shown,
        &["in tests/slow.rs", "database seed failed", "lines left out"],
    );
}

/// npm's reason is the only one there is.
#[test]
fn what_npm_says_is_shown_when_nothing_else_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    let text = "/work/x/src/a.js\n  1:7  warning  'a' is defined but never used  no-unused-vars\n\n✖ 1 problem (0 errors, 1 warning)\n\nnpm error Missing script: \"lic\"\n";
    std::fs::write(&log, text).unwrap();
    let report = run(vec![check(CheckKind::Lint, &log, None, "/work/x")]);
    says(
        &render_agent_with_logs(&report),
        &["Missing script", "only warnings"],
    );
}

#[test]
fn a_line_above_the_warnings_is_not_lost_behind_many_others() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    let after: String = (1..=20).map(|n| format!("step {n} done\n")).collect();
    let text = format!(
        "GPL license found in foo\n\n/work/x/src/a.js\n  1:7  warning  'a' is defined but never used  no-unused-vars\n\n✖ 1 problem (0 errors, 1 warning)\n\n{after}"
    );
    std::fs::write(&log, text).unwrap();
    let report = run(vec![check(CheckKind::Lint, &log, None, "/work/x")]);
    let shown = render_agent_with_logs(&report);
    says(&shown, &["GPL license found in foo", "--lines 1-"]);
}

#[test]
fn control_codes_are_removed_from_a_name_and_a_file_from_a_stack() {
    let xml = "<testsuites><testsuite name=\"s\"><testcase classname=\"c\" name=\"#x1B[1madds#x1B[22m\"><failure message=\"boom\">at #x1B[2ma.test.js:3:1#x1B[22m</failure></testcase></testsuite></testsuites>";
    let input = ParseInput {
        check: "check",
        kind: CheckKind::Test,
        report: Some((&ReportFormat::Junit, xml.as_bytes())),
        parser: None,
        log: Path::new("none"),
    };
    let found = parse_in(&input, None).failures;
    let all = format!("{:?} {:?}", found[0].test_id, found[0].file);
    assert!(!all.contains("x1B") && all.contains("a.test.js"), "{all}");
}

#[test]
fn a_passed_json_file_in_the_output_is_no_header() {
    let log = " FAIL  web/a.test.js\n  ● shop › adds\n\n    boom\n\nPASS config.json\n\n  ● shop › reads\n\n    boom\n\nTests:       2 failed, 2 total\n";
    let found = read_text(CheckKind::Test, log, Path::new("/none"));
    assert!(
        found
            .iter()
            .all(|f| f.file.as_deref() != Some("config.json")),
        "{found:?}"
    );
}

/// Two commands in one check, and a panic whose message stands below the place.
#[test]
fn a_message_below_the_place_of_a_panic_is_shown() {
    let shown = answer(CheckKind::Test, "cargo/docs-failed.log", None, "/none");
    says(
        &shown,
        &[
            "docs_commands_exist",
            "xtask/src/commands.rs:675",
            "CONTRIBUTING.md:34",
        ],
    );
}

const SLOW: &str =
    "     Running tests/slow.rs (target/debug/deps/slow-0123456789abcdef)\nstill waiting\n";

/// A tool wrote its report, then `cargo test` of the same check hung.
#[test]
fn a_timeout_keeps_every_failure_of_a_report() {
    let names = ["charges once", "refunds once", "adds tax", "rounds cents"];
    let cases: String = names.iter().map(|n| format!("<testcase classname=\"pay\" name=\"{n}\"><failure message=\"expected 2 to be 1\">at pay.test.js:9:5</failure></testcase>")).collect();
    let xml = format!("<testsuites><testsuite name=\"s\">{cases}</testsuite></testsuites>");
    let printed: String = names
        .iter()
        .map(|n| format!("{n}\n  expected 2 to be 1\n  pay.test.js:9\n"))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::write(&log, format!("{printed}{SLOW}{KILLED}")).unwrap();
    let input = ParseInput {
        check: "check",
        kind: CheckKind::Test,
        report: Some((&ReportFormat::Junit, xml.as_bytes())),
        parser: None,
        log: &log,
    };
    let mut ran = check(CheckKind::Test, &log, None, "/none");
    ran.failures = parse_in(&input, None).failures;
    ran.status = CheckStatus::TimedOut;
    ran.duration_ms = 4_000;
    let shown = render_agent_with_logs(&run(vec![ran]));
    says(&shown, &names);
    says(&shown, &["timed out after 4s in tests/slow.rs"]);
}

#[test]
fn a_timeout_with_failures_from_the_text_is_their_list_and_one_line() {
    let failed = " FAIL  tests/pay.test.js > pay > charges once\nAssertionError: expected 2 to be 1\n \u{276f} tests/pay.test.js:9:5\n\n";
    let shown = timed_out(&format!("{failed}{SLOW}{KILLED}"), Path::new("/none"));
    says(
        &shown,
        &[
            "charges once",
            "tests/pay.test.js:9",
            "timed out after 4s in tests/slow.rs",
        ],
    );
    assert!(!shown.contains("left out"), "{shown}");
}

/// Whatever is left out after a timeout, the command that reads it is there.
#[test]
fn what_a_timeout_leaves_out_has_the_command_that_reads_it() {
    let shown = timed_out(
        &format!("not ok 2 - charges once\n{SLOW}{KILLED}"),
        Path::new("/none"),
    );
    says(
        &shown,
        &["1 line left out", "preci log r_12345678 check --lines 1-1"],
    );
}

/// A line with "error" in it does not say why npm failed.
#[test]
fn a_word_like_error_does_not_hide_what_npm_says() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    let text = "/work/x/src/a.js\n  1:7  warning  'a' is defined but never used  no-unused-vars\n\n\u{2716} 1 problem (0 errors, 1 warning)\n\ncopying error-pages\nnpm error Missing script: \"lic\"\n";
    std::fs::write(&log, text).unwrap();
    let report = run(vec![check(CheckKind::Lint, &log, None, "/work/x")]);
    says(
        &render_agent_with_logs(&report),
        &["Missing script", "only warnings"],
    );
}

/// A quoted output is shorter than a list, and still says what preci knows about the run.
#[test]
fn a_quoted_output_keeps_the_hint_and_the_build_host() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    for text in ["MemoryError\n", "MemoryError\nsomething else\n"] {
        std::fs::write(&log, text).unwrap();
        let mut ran = check(CheckKind::Test, &log, None, "/none");
        let hint = "it may have run out of memory: little was left";
        ran.resources = Some(serde_json::from_value(serde_json::json!({"hint": hint})).unwrap());
        ran.ran_on = Some("bigbox".into());
        let report = run(vec![ran]);
        for shown in [render_agent_with_logs(&report), render_agent(&report)] {
            says(&shown, &["may have run out of memory", "bigbox"]);
        }
    }
}

/// The skill tells agents to look for these lines, so each is a line of its own in every form.
#[test]
fn whether_the_push_goes_ahead_is_a_line_of_its_own_in_every_form() {
    let dir = tempfile::tempdir().unwrap();
    let made = |name: &str, kind: CheckKind, text: &str| {
        let log = dir.path().join(format!("{name}.log"));
        std::fs::write(&log, text).unwrap();
        let mut c = check(kind, &log, None, "/repo");
        c.name = name.into();
        for f in &mut c.failures {
            f.novelty = Novelty::BaseFailing;
        }
        c
    };
    let lint = CheckKind::Typecheck;
    let tsc = "src/a.ts(3,5): error TS2322: Type 'string' is not assignable to type 'number'.\n";
    let crash = "MemoryError\n";
    let long: String = (0..400)
        .map(|i| format!("Fatal error: step {i} of the compiler crashed\n"))
        .collect();
    let forms = [
        vec![made("one", lint, crash)],
        vec![made(
            "lines",
            lint,
            "Fatal error: crashed\nno more to say\n",
        )],
        vec![made("listed", lint, tsc)],
        vec![made("lines", lint, &long)],
        vec![
            made("lines", lint, "Fatal error: a\nb\n"),
            made("listed", lint, tsc),
        ],
    ];
    for checks in forms {
        for old in [false, true] {
            let mut checks = checks.clone();
            let wanted = if old {
                checks
                    .iter_mut()
                    .for_each(|c| c.on_base = Some(OnBase::Same));
                "The push goes ahead."
            } else {
                "The push is held."
            };
            let report = run(checks);
            for shown in [render_agent_with_logs(&report), render_agent(&report)] {
                let whole = shown.lines().filter(|l| *l == wanted).count();
                assert_eq!(whole, 1, "{wanted}\n{shown}");
                assert!(!shown.contains(".."), "{shown}");
            }
        }
    }
}

/// The files of `node-test/whole` and what stopped each of them.
const BROKEN: [&str; 6] = [
    "test/b-throws.test.js:2\n        Error: this test fails\n",
    "src/config.js:2\n        Error: SHOP_KEY is not set\n",
    "test/d-syntax.test.js:3\n        SyntaxError: Unexpected token ';'\n",
    "test/e-require.test.js:2\n        Error: Cannot find module '../src/shoop'\n",
    "test/f-import.test.mjs\n        Error [ERR_MODULE_NOT_FOUND]: Cannot find module ",
    "test/g-export.test.mjs:2\n        SyntaxError: Named export 'sub' not found.",
];

#[test]
fn a_file_that_node_could_not_run_says_why() {
    for name in [
        "18.18-tap",
        "18.18-spec",
        "20-tap",
        "20-spec",
        "22-tap",
        "22-spec",
        "26-spec",
    ] {
        let rel = format!("node-test/whole/{name}.txt");
        let said = answer(CheckKind::Test, &rel, None, "/work/app");
        says(&said, &BROKEN);
        // It ended without an error, after a line that can be anybody's.
        says(&said, &["test/h-exit.test.js\n        test failed\n"]);
        assert!(!said.contains("no database"), "{name}:\n{said}");
        assert!(!said.contains("loading the shop"), "{name}:\n{said}");
    }
}

#[test]
fn a_file_that_node_could_not_run_says_why_on_linux() {
    let tap = std::fs::read_to_string(data("node-test/whole/22-tap.txt")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::write(&log, tap.replace("\\\\\\\\", "/").replace("\\\\", "/")).unwrap();
    let said = render_agent_with_logs(&run(vec![check(CheckKind::Test, &log, None, "/work/app")]));
    says(&said, &BROKEN);
    // A folder can be named like this, and it is no `[eval]`.
    let text = std::fs::read_to_string(&log).unwrap();
    std::fs::write(&log, text.replace("src/config.js", "src/[id]/config.js")).unwrap();
    let said = render_agent_with_logs(&run(vec![check(CheckKind::Test, &log, None, "/work/app")]));
    says(
        &said,
        &["src/[id]/config.js:2\n        Error: SHOP_KEY is not set\n"],
    );
}

#[test]
fn what_node_prints_for_each_kind_of_error_is_read() {
    let tap = "node-test/whole/odd-22-tap.txt";
    let said = answer(CheckKind::Test, tap, None, "/work/odd");
    says(
        &said,
        &[
            "test/a-string.test.js:1\n        no shop today\n",
            "test/b-reject.test.js:1\n        TypeError: no answer from the shop\n",
            "expected b: 3, received b: 2",
            "test/d-cause.test.js:3\n        Error: config is broken\n",
            "test/e-after.test.js:4\n        Error: after the tests were named\n",
            "test/h-child.test.js:2\n        Error: inner\n",
            "Cannot find package 'left-pad-that-is-not-there'",
            "Error: first line of it\n        second line of it\n",
            "test/k-await.test.mjs:2\n        Error: ENOENT",
        ],
    );
    // The list doesn't fit completely, and neither does the output.
    let spec = "node-test/whole/odd-22-spec.txt";
    let long = answer(CheckKind::Test, spec, None, "/work/odd");
    says(&long, &["Error: config is broken", "Error: ENOENT"]);
    // The file before the silent one passed, and printed something at its end.
    for said in [said, long] {
        says(&said, &["test/g-silent.test.js"]);
        assert!(!said.contains("only a warning"), "{said}");
    }
}

#[test]
fn an_error_in_a_file_that_the_test_file_loads_is_at_that_file() {
    let rel = "node-test/whole/22-imported-tap.txt";
    let said = answer(CheckKind::Test, rel, None, "/work/node2");
    says(
        &said,
        &[
            "test/own.test.js   src/broken.js:2",
            "SyntaxError: missing ) after argument list",
            "at test/own.test.js:1",
        ],
    );
}

#[test]
fn a_file_that_jest_or_vitest_could_not_run_says_why() {
    let jest = [
        "this test fails   jest/b-throws.test.js:1",
        "SHOP_KEY is not set   jest/c-deep.test.js\n        at src/config.js:2",
        "SyntaxError: jest/d-syntax.test.js: Unexpected token (2:12)   jest/d-syntax.test.js:2",
        "Cannot find module '../src/shoop' from 'jest/e-require.test.js'   jest/e-require.test.js:1",
    ];
    let json = Some((ReportFormat::JestJson, "jest/whole/jest.json"));
    for report in [None, json] {
        let said = answer(CheckKind::Test, "jest/whole/jest.txt", report, "/work/js");
        says(&said, &jest);
        assert!(!said.contains("Out of the box"), "{said}");
    }
    let old = answer(CheckKind::Test, "jest/whole/jest29.txt", None, "/work/j29");
    says(
        &old,
        &[
            "SyntaxError: Unexpected token 'export'   jest2/esm.test.js:1",
            "in node_modules/only-esm/index.js:1",
            "SyntaxError: jest/d-syntax.test.js: Unexpected token (2:12)   jest/d-syntax.test.js:2",
            "SyntaxError: src/broken.js: Unexpected token, expected \",\" (2:39)",
        ],
    );
    let vitest = answer(CheckKind::Test, "jest/whole/vitest.txt", None, "/work/js");
    says(
        &vitest,
        &[
            "Error: this test fails   vitest/b-throws.test.js:2",
            "at src/config-esm.js:2",
            "vitest/d-syntax.test.js:3\n        Unexpected token",
            "Cannot find module '../src/shoop'",
        ],
    );
}

#[test]
fn a_file_that_mocha_could_not_load_says_why() {
    for (name, facts) in [
        (
            "syntax",
            ["mocha/d-syntax.test.js:3", "Unexpected token ';'"],
        ),
        (
            "require",
            ["mocha/e-require.test.js", "module '../src/shoop'"],
        ),
        ("import", ["mocha/g-import.test.mjs", "js/src/none.mjs"]),
    ] {
        let rel = format!("mocha/whole/{name}.txt");
        says(&answer(CheckKind::Test, &rel, None, "/work/js"), &facts);
    }
}

#[test]
fn a_file_that_pytest_could_not_load_says_why() {
    let xml = Some((ReportFormat::Junit, "pytest/whole/pytest.xml"));
    for report in [None, xml] {
        let text = "pytest/whole/pytest.txt";
        let said = answer(CheckKind::Test, text, report, "/work/py");
        says(
            &said,
            &[
                "tests/test_b_throws.py:1\n        ValueError: this test fails\n",
                "app/config.py:2\n        KeyError: 'SHOP_KEY'\n",
                "tests/test_d_syntax.py:2\n        SyntaxError: invalid syntax\n",
                "tests/test_e_import.py:1\n        ModuleNotFoundError: No module named 'app.shoop'\n",
                "tests/test_f_package.py:1\n        ModuleNotFoundError: No module named 'left_pad",
            ],
        );
        assert!(!said.contains("collection failure"), "{said}");
        assert!(!said.contains("ast.py"), "{said}");
    }
}
