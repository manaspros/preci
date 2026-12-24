//! Failures that the parsers left out, or put on the wrong test. The samples are real output, see
//! `tests/data/README.md`.

use std::path::Path;

use preci_core::config::{CheckKind, ParserKind, ReportFormat};
use preci_digest::parse::{ParseInput, Parsed, parse_in};

fn read(format: Option<ReportFormat>, parser: Option<ParserKind>, rel: &str) -> Parsed {
    let log = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(rel);
    let body = std::fs::read(&log).unwrap();
    let input = ParseInput {
        check: "check",
        kind: CheckKind::Test,
        report: format.as_ref().map(|f| (f, body.as_slice())),
        parser: parser.as_ref(),
        log: &log,
    };
    parse_in(&input, None)
}

/// `(test, file, line, message)`
type Row<'a> = (&'a str, &'a str, u32, &'a str);

fn rows(p: &Parsed) -> Vec<Row<'_>> {
    p.failures
        .iter()
        .map(|f| {
            (
                f.test_id.as_deref().unwrap_or(""),
                f.file.as_deref().unwrap_or(""),
                f.line.unwrap_or(0),
                f.message.as_str(),
            )
        })
        .collect()
}

#[test]
fn pytest_names_with_spaces_and_the_same_name_in_two_files() {
    let p = read(None, Some(ParserKind::Pytest), "pytest/names.txt");
    let one = "a/test_one.py";
    assert_eq!(
        rows(&p),
        [
            (
                "a/test_one.py::test_words[a b]",
                one,
                4,
                "AssertionError: assert 'a b' == 'ab'"
            ),
            (
                "a/test_one.py::test_words[x - y]",
                one,
                4,
                "AssertionError: assert 'x - y' == 'ab'"
            ),
            ("a/test_one.py::test_same", one, 7, "assert 1 == 2"),
            (
                "b/test_two.py::test_same",
                "b/test_two.py",
                5,
                "assert 3 == 4"
            ),
        ]
    );
    assert_eq!(p.tests_run, Some(4));
}

/// `TestQuick` failed as well, and must not hide that `TestHangs` never came to an end.
#[test]
fn go_says_why_a_package_did_not_build_and_which_test_never_ended() {
    let format = Some(ReportFormat::GoTestJson);
    let p = read(format, None, "gotest/build-and-timeout.json");
    assert_eq!(
        rows(&p),
        [
            (
                "",
                "bad/f.go",
                3,
                "cannot use \"x\" (untyped string constant) as int value in return statement"
            ),
            (
                "example.com/demo/slow.TestQuick",
                "s_test.go",
                5,
                "quick is wrong"
            ),
            (
                "example.com/demo/slow.TestHangs",
                "",
                0,
                "panic: test timed out after 2s"
            ),
        ]
    );
    assert_eq!(p.tests_run, Some(2));
}

/// libtest says `timeout` for a test that is still running after a minute.
#[test]
fn a_slow_rust_test_that_passes_is_no_failure() {
    let format = Some(ReportFormat::CargoLibtestJson);
    let p = read(format, None, "libtest/slow.json");
    let names: Vec<_> = rows(&p).iter().map(|r| r.0).collect();
    assert_eq!(names, ["adds"]);
    assert_eq!(p.tests_run, Some(2));
}
