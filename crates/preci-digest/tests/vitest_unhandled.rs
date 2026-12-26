//! What vitest says about errors that fail no test. Its JUnit report has none of them before
//! version 5. The samples are real output, see `tests/data/README.md`.

use std::path::{Path, PathBuf};

use preci_core::config::{CheckKind, ParserKind, ReportFormat};
use preci_core::report::Failure;
use preci_digest::parse::{ParseInput, Parsed, parse_in};

const POOL: &str = "Unhandled Error: [vitest-pool]: Failed to start threads worker for test files";
const BIND: &str = "Caused by: TypeError: Cannot read properties of undefined (reading 'bind')";

fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/vitest")
        .join(name)
}

/// The sample `name`, as preci reads it: the JUnit report beside the log.
fn read(name: &str) -> Parsed {
    with_log(name, &data(&format!("{name}.log")))
}

fn with_log(name: &str, log: &Path) -> Parsed {
    let body = std::fs::read(data(&format!("{name}.xml"))).unwrap();
    parse_in(
        &ParseInput {
            check: "test",
            kind: CheckKind::Test,
            report: Some((&ReportFormat::Junit, &body)),
            parser: None,
            log,
        },
        Some(Path::new("/w/shop")),
    )
}

fn places(p: &Parsed) -> Vec<(&str, Option<&str>, Option<u32>)> {
    p.failures
        .iter()
        .map(|f| (f.message.as_str(), f.file.as_deref(), f.line))
        .collect()
}

fn detail(f: &Failure) -> &str {
    f.detail.as_deref().unwrap_or_default()
}

#[test]
fn a_rejection_is_named_before_the_test_that_failed() {
    let p = read("rejection-3");
    assert_eq!(
        places(&p),
        [
            (
                "Unhandled Rejection: TypeError: boom is not defined",
                Some("late.test.js"),
                Some(2)
            ),
            (
                "expected 2 to be 3 // Object.is equality",
                Some("math.test.js"),
                Some(2)
            ),
        ]
    );
    assert_eq!(p.failures[0].test_id, None);
}

#[test]
fn an_error_for_many_files_is_said_once_with_their_number() {
    for name in ["worker-4", "worker-5"] {
        let p = read(name);
        assert_eq!(places(&p), [(POOL, Some("env-a.test.js"), None)], "{name}");
        assert_eq!(
            detail(&p.failures[0]),
            format!("{BIND}\n2 test files: env-a.test.js, env-b.test.js"),
            "{name}"
        );
        assert_eq!(p.tests_run, Some(0), "{name}: no test ran");
    }
}

/// vitest 2 and 3 name no test file for it.
#[test]
fn the_same_error_twice_is_said_once() {
    let p = read("environment-2");
    assert_eq!(
        places(&p),
        [(
            "Unhandled Error: TypeError: Cannot read properties of undefined (reading 'bind')",
            Some("bad-env.js"),
            Some(1)
        )]
    );
    assert_eq!(detail(&p.failures[0]), "2 times");
}

/// The log has the lines, so `preci log --lines` finds the error.
#[test]
fn an_unhandled_error_has_its_lines_in_the_log() {
    let p = read("rejection-3");
    let (from, to) = p.failures[0].log_lines.unwrap();
    let log = std::fs::read_to_string(data("rejection-3.log")).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert!(lines[from as usize - 1].contains("Unhandled Rejection"));
    let said = lines[from as usize - 1..to as usize].join("\n");
    assert!(said.contains("boom is not defined"), "{said}");
    assert!(!said.contains("Test Files"), "{said}");
}

/// What stands below the last lines of a failure is taken for one more error, which nobody read.
#[test]
fn the_lines_of_a_repeated_error_are_its_last_ones() {
    let p = read("environment-2");
    let (from, to) = p.failures[0].log_lines.unwrap();
    let log = std::fs::read_to_string(data("environment-2.log")).unwrap();
    let after = log.lines().skip(to as usize).collect::<Vec<_>>().join("\n");
    assert!(
        from as usize > 1 && !after.contains("TypeError"),
        "{from}-{to}: {after}"
    );
}

#[test]
fn without_a_report_they_are_read_from_the_log() {
    let log = data("worker-4.log");
    let input = ParseInput {
        check: "test",
        kind: CheckKind::Test,
        report: None,
        parser: Some(&ParserKind::Generic),
        log: &log,
    };
    let p = parse_in(&input, Some(Path::new("/w/shop")));
    assert_eq!(places(&p), [(POOL, Some("env-a.test.js"), None)]);
}

/// A test can print the same words. vitest's own count of its errors is what tells them apart.
#[test]
fn words_that_a_test_printed_are_not_an_error_of_vitest() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    std::fs::write(
        &log,
        "⎯⎯⎯ Unhandled Rejection ⎯⎯⎯\nTypeError: from a test's console\n",
    )
    .unwrap();
    assert!(with_log("environment-2", &log).failures.is_empty());
}
