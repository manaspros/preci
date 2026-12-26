//! Parser tests. Every sample under `tests/data` is real captured tool output; see
//! `tests/data/README.md` for the command that produced each one.

use std::path::{Path, PathBuf};

use preci_core::config::{CheckKind, ParserKind, ReportFormat};
use preci_core::report::{Failure, Novelty};
use preci_digest::parse::{ParseInput, Parsed, inject_reporter, parse, parse_in};

fn data(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(rel)
}

fn bytes(rel: &str) -> Vec<u8> {
    std::fs::read(data(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// Parse a captured report file. `root` is what the capture's absolute paths were relative to.
fn structured(format: ReportFormat, kind: CheckKind, rel: &str, root: Option<&str>) -> Parsed {
    let body = bytes(rel);
    let log = PathBuf::from("unused.log");
    let input = ParseInput {
        check: "check",
        kind,
        report: Some((&format, &body)),
        parser: None,
        log: &log,
    };
    parse_in(&input, root.map(Path::new))
}

fn text(parser: ParserKind, kind: CheckKind, rel: &str) -> Parsed {
    let log = data(rel);
    let input = ParseInput {
        check: "check",
        kind,
        report: None,
        parser: Some(&parser),
        log: &log,
    };
    parse(&input)
}

/// `(test_id, file, line, first line of message)` for every failure.
type Row<'a> = (Option<&'a str>, Option<&'a str>, Option<u32>, &'a str);

fn summary(p: &Parsed) -> Vec<Row<'_>> {
    p.failures
        .iter()
        .map(|f| {
            (
                f.test_id.as_deref(),
                f.file.as_deref(),
                f.line,
                f.message.as_str(),
            )
        })
        .collect()
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

fn assert_raw(f: &Failure, check: &str, kind: CheckKind) {
    assert_eq!(f.check, check);
    assert_eq!(f.kind, kind);
    assert_eq!(f.novelty, Novelty::Unknown);
    assert_eq!(f.fingerprint, "");
}

// ---- JUnit ---------------------------------------------------------------------------------

#[test]
fn junit_vitest() {
    let p = structured(
        ReportFormat::Junit,
        CheckKind::Test,
        "junit/vitest.xml",
        None,
    );
    assert!(p.structured);
    assert_eq!(p.tests_run, Some(14));
    assert_eq!(
        summary(&p),
        vec![
            (
                Some("auth › rejects expired token"),
                Some("src/auth/login.test.ts"),
                Some(58),
                "expected 401, received 200",
            ),
            (
                Some("billing › rounds cents"),
                Some("src/billing/cents.test.ts"),
                Some(6),
                "expected 1 to be 1.01 // Object.is equality",
            ),
        ]
    );
    assert_raw(&p.failures[0], "check", CheckKind::Test);
    assert!(
        p.failures[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("login.test.ts:58:98")
    );
}

#[test]
fn junit_pytest() {
    let p = structured(
        ReportFormat::Junit,
        CheckKind::Test,
        "junit/pytest.xml",
        None,
    );
    assert!(p.structured);
    assert_eq!(p.tests_run, Some(2));
    assert_eq!(
        summary(&p),
        vec![(
            Some("tests/test_text.py::test_slugify"),
            Some("tests/test_text.py"),
            Some(5),
            "AssertionError: assert 'hello_big_world' == 'hello-big-world'",
        )]
    );
}

#[test]
fn junit_error_and_skipped_elements() {
    let xml = br#"<?xml version="1.0"?>
<testsuites><testsuite name="s" tests="3">
  <testcase classname="com.acme.Foo" name="boom" file="src/Foo.java" line="12">
    <error message="NullPointerException: x was null" type="java.lang.NullPointerException">trace</error>
  </testcase>
  <testcase classname="com.acme.Foo" name="later"><skipped/></testcase>
  <testcase classname="com.acme.Foo" name="fine"/>
</testsuite></testsuites>"#;
    let format = ReportFormat::Junit;
    let log = PathBuf::from("x.log");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Test,
        report: Some((&format, xml)),
        parser: None,
        log: &log,
    };
    let p = parse(&input);
    assert_eq!(p.tests_run, Some(2));
    assert_eq!(
        summary(&p),
        vec![(
            Some("com.acme.Foo.boom"),
            Some("src/Foo.java"),
            Some(12),
            "NullPointerException: x was null",
        )]
    );
}

// ---- go test -json -------------------------------------------------------------------------

#[test]
fn gotest_json() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("go.mod"),
        "module example.com/gomod\n\ngo 1.21\n",
    )
    .unwrap();
    let p = structured(
        ReportFormat::GoTestJson,
        CheckKind::Test,
        "gotest/gotest.json",
        Some(dir.path().to_str().unwrap()),
    );
    assert!(p.structured);
    assert_eq!(p.tests_run, Some(2));
    assert_eq!(
        summary(&p),
        vec![(
            Some("example.com/gomod/calc.TestAdd"),
            Some("calc/calc_test.go"),
            Some(7),
            "Add(2, 3) = -1, want 5",
        )]
    );
}

#[test]
fn gotest_without_go_mod_keeps_the_bare_file_name() {
    let p = structured(
        ReportFormat::GoTestJson,
        CheckKind::Test,
        "gotest/gotest.json",
        None,
    );
    assert_eq!(p.failures[0].file.as_deref(), Some("calc_test.go"));
}

#[test]
fn gotest_build_failure_is_a_package_failure() {
    let lines = concat!(
        r#"{"Action":"start","Package":"x/y"}"#,
        "\n",
        r##"{"Action":"output","Package":"x/y","Output":"# x/y [x/y.test]\n"}"##,
        "\n",
        r#"{"Action":"output","Package":"x/y","Output":"y.go:3:1: undefined: foo\n"}"#,
        "\n",
        r#"{"Action":"output","Package":"x/y","Output":"FAIL\tx/y [build failed]\n"}"#,
        "\n",
        r#"{"Action":"fail","Package":"x/y","Elapsed":0}"#,
        "\n",
    );
    let format = ReportFormat::GoTestJson;
    let log = PathBuf::from("x.log");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Test,
        report: Some((&format, lines.as_bytes())),
        parser: None,
        log: &log,
    };
    let p = parse(&input);
    assert_eq!(p.failures.len(), 1);
    assert_eq!(p.failures[0].test_id, None);
    assert_eq!(p.failures[0].message, "# x/y [x/y.test]");
}

// ---- jest / vitest json --------------------------------------------------------------------

#[test]
fn jest_json_vitest() {
    let p = structured(
        ReportFormat::VitestJson,
        CheckKind::Test,
        "jest/vitest.json",
        Some("/work/node-vitest"),
    );
    assert!(p.structured);
    assert_eq!(p.tests_run, Some(14));
    assert_eq!(
        summary(&p),
        vec![
            (
                Some("auth › rejects expired token"),
                Some("src/auth/login.test.ts"),
                Some(58),
                "expected 401, received 200",
            ),
            (
                Some("billing › rounds cents"),
                Some("src/billing/cents.test.ts"),
                Some(6),
                "expected 1 to be 1.01 // Object.is equality",
            ),
        ]
    );
}

#[test]
fn jest_json_suite_level_failure() {
    let json = br#"{"numPassedTests":0,"numFailedTests":0,"testResults":[
        {"name":"/repo/src/a.test.ts","status":"failed","message":"SyntaxError: Unexpected token\n  at x","assertionResults":[]}]}"#;
    let format = ReportFormat::JestJson;
    let log = PathBuf::from("x.log");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Test,
        report: Some((&format, json)),
        parser: None,
        log: &log,
    };
    let p = parse_in(&input, Some(Path::new("/repo")));
    assert_eq!(
        summary(&p),
        vec![(
            None,
            Some("src/a.test.ts"),
            None,
            "SyntaxError: Unexpected token"
        )]
    );
}

// ---- cargo libtest json --------------------------------------------------------------------

#[test]
fn libtest_json() {
    let p = structured(
        ReportFormat::CargoLibtestJson,
        CheckKind::Test,
        "libtest/libtest.json",
        None,
    );
    assert!(p.structured);
    assert_eq!(p.tests_run, Some(2));
    assert_eq!(
        summary(&p),
        vec![(
            Some("tests::adds"),
            Some("src/lib.rs"),
            Some(15),
            "assertion `left == right` failed",
        )]
    );
    assert!(
        p.failures[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("left: -1")
    );
}

// ---- eslint / ruff / sarif -----------------------------------------------------------------

#[test]
fn eslint_json() {
    let p = structured(
        ReportFormat::EslintJson,
        CheckKind::Lint,
        "eslint/eslint.json",
        Some("/work/node-vitest"),
    );
    assert!(p.structured);
    assert_eq!(p.tests_run, None);
    assert_eq!(
        summary(&p),
        vec![
            (
                Some("no-unused-vars"),
                Some("src/api/user.ts"),
                Some(12),
                "'trimmed' is assigned a value but never used.",
            ),
            (
                Some("no-unused-vars"),
                Some("src/api/user.ts"),
                Some(19),
                "'first' is assigned a value but never used.",
            ),
            (
                Some("no-unused-vars"),
                Some("src/api/user.ts"),
                Some(33),
                "'count' is assigned a value but never used.",
            ),
        ]
    );
    assert_raw(&p.failures[0], "check", CheckKind::Lint);
}

#[test]
fn eslint_warnings_are_not_failures() {
    let json = br#"[{"filePath":"/r/a.js","messages":[{"ruleId":"x","severity":1,"message":"meh","line":1,"column":1}]}]"#;
    let format = ReportFormat::EslintJson;
    let log = PathBuf::from("x.log");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Lint,
        report: Some((&format, json)),
        parser: None,
        log: &log,
    };
    let p = parse(&input);
    assert!(p.structured);
    assert!(p.failures.is_empty());
}

#[test]
fn ruff_json() {
    let p = structured(
        ReportFormat::RuffJson,
        CheckKind::Lint,
        "ruff/ruff.json",
        Some("/work/python-pytest"),
    );
    assert!(p.structured);
    assert_eq!(
        summary(&p),
        vec![(
            Some("F401"),
            Some("app/lintme.py"),
            Some(1),
            "`os` imported but unused",
        )]
    );
}

#[test]
fn sarif_eslint() {
    let p = structured(
        ReportFormat::Sarif,
        CheckKind::Lint,
        "sarif/eslint.sarif",
        Some("/work/node-vitest"),
    );
    assert!(p.structured);
    assert_eq!(
        summary(&p),
        vec![
            (
                Some("no-unused-vars"),
                Some("src/api/user.ts"),
                Some(12),
                "'trimmed' is assigned a value but never used.",
            ),
            (
                Some("no-unused-vars"),
                Some("src/api/user.ts"),
                Some(19),
                "'first' is assigned a value but never used.",
            ),
            (
                Some("no-unused-vars"),
                Some("src/api/user.ts"),
                Some(33),
                "'count' is assigned a value but never used.",
            ),
        ]
    );
}

#[test]
fn sarif_ruff() {
    let p = structured(
        ReportFormat::Sarif,
        CheckKind::Lint,
        "sarif/ruff.sarif",
        Some("/work/python-pytest"),
    );
    assert_eq!(
        summary(&p),
        vec![(
            Some("F401"),
            Some("app/lintme.py"),
            Some(1),
            "`os` imported but unused",
        )]
    );
}

// ---- text parsers --------------------------------------------------------------------------

#[test]
fn tsc_text() {
    let p = text(ParserKind::Tsc, CheckKind::Typecheck, "tsc/tsc.txt");
    assert!(!p.structured);
    assert_eq!(
        summary(&p),
        vec![
            (
                Some("TS2322"),
                Some("src/api/typeerr.ts"),
                Some(1),
                "Type 'string' is not assignable to type 'number'.",
            ),
            (
                Some("TS2552"),
                Some("src/api/typeerr.ts"),
                Some(3),
                "Cannot find name 'undefinedName'. Did you mean 'undefined'?",
            ),
        ]
    );
    assert_eq!(p.failures[0].log_lines, Some((1, 1)));
    assert_eq!(p.failures[1].log_lines, Some((2, 2)));
    assert_raw(&p.failures[0], "check", CheckKind::Typecheck);
}

#[test]
fn pytest_text() {
    let p = text(ParserKind::Pytest, CheckKind::Test, "pytest/pytest.txt");
    assert!(!p.structured);
    assert_eq!(p.tests_run, Some(2));
    assert_eq!(
        summary(&p),
        vec![(
            Some("tests/test_text.py::test_slugify"),
            Some("tests/test_text.py"),
            Some(5),
            "AssertionError: assert 'hello_big_world' == 'hello-big-world'",
        )]
    );
    let (start, end) = p.failures[0].log_lines.unwrap();
    assert!(start < end);
}

#[test]
fn mypy_text() {
    let p = text(ParserKind::Mypy, CheckKind::Typecheck, "mypy/mypy.txt");
    assert!(!p.structured);
    assert_eq!(
        summary(&p),
        vec![
            (
                Some("return-value"),
                Some("app/typed.py"),
                Some(2),
                "Incompatible return value type (got \"str\", expected \"int\")",
            ),
            (
                Some("arg-type"),
                Some("app/typed.py"),
                Some(9),
                "Argument 1 to \"greet\" has incompatible type \"int\"; expected \"str\"",
            ),
        ]
    );
}

#[test]
fn golangci_text() {
    let p = text(
        ParserKind::GolangciLint,
        CheckKind::Lint,
        "golangci/golangci.txt",
    );
    assert!(!p.structured);
    assert_eq!(
        summary(&p),
        vec![(
            Some("ineffassign"),
            Some("calc/cleanup.go"),
            Some(7),
            "ineffectual assignment to x",
        )]
    );
    assert!(p.failures[0].detail.as_deref().unwrap().contains("x := 1"));
}

// ---- parse() dispatch ----------------------------------------------------------------------

#[test]
fn parse_prefers_structured_over_text() {
    let format = ReportFormat::Junit;
    let body = bytes("junit/vitest.xml");
    let parser = ParserKind::Pytest;
    let log = data("pytest/pytest.txt");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Test,
        report: Some((&format, &body)),
        parser: Some(&parser),
        log: &log,
    };
    let p = parse(&input);
    assert!(p.structured);
    assert_eq!(p.failures.len(), 2);
}

#[test]
fn parse_falls_back_to_text_when_report_is_unreadable() {
    let format = ReportFormat::Junit;
    let parser = ParserKind::Pytest;
    let log = data("pytest/pytest.txt");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Test,
        report: Some((&format, b"this is not xml at all")),
        parser: Some(&parser),
        log: &log,
    };
    let p = parse(&input);
    assert!(!p.structured);
    assert_eq!(p.failures.len(), 1);
}

#[test]
fn parse_with_nothing_to_go_on_is_empty_and_unstructured() {
    // Output of a tool that preci knows is read without a parser too, see `parse_text.rs`.
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::write(&log, "checking the site\nit broke at line 14\n").unwrap();
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Other,
        report: None,
        parser: None,
        log: &log,
    };
    let p = parse(&input);
    assert!(!p.structured);
    assert!(p.failures.is_empty());
    assert_eq!(p.tests_run, None);

    let generic = ParserKind::Generic;
    let input = ParseInput {
        parser: Some(&generic),
        ..input
    };
    let p = parse(&input);
    assert!(!p.structured);
    assert!(p.failures.is_empty());
}

#[test]
fn text_parser_with_missing_log_is_empty() {
    let parser = ParserKind::Tsc;
    let log = data("tsc/does-not-exist.txt");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Typecheck,
        report: None,
        parser: Some(&parser),
        log: &log,
    };
    let p = parse(&input);
    assert!(!p.structured);
    assert!(p.failures.is_empty());
}

#[test]
fn clean_reports_are_structured_with_no_failures() {
    let format = ReportFormat::EslintJson;
    let log = PathBuf::from("x.log");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Lint,
        report: Some((&format, b"[]")),
        parser: None,
        log: &log,
    };
    let p = parse(&input);
    assert!(p.structured);
    assert!(p.failures.is_empty());
}

// ---- inject_reporter -----------------------------------------------------------------------

#[test]
fn inject_vitest() {
    let (args, spec) = inject_reporter(&argv(&["npx", "vitest", "run"])).unwrap();
    assert_eq!(spec.format, ReportFormat::Junit);
    let out = spec.path.to_string_lossy().replace('\\', "/");
    assert_eq!(
        args,
        argv(&[
            "npx",
            "vitest",
            "run",
            "--reporter=default",
            "--reporter=junit",
            &format!("--outputFile={out}")
        ])
    );
}

#[test]
fn inject_inserts_before_double_dash() {
    let (args, _) = inject_reporter(&argv(&["vitest", "run", "--", "src/a.test.ts"])).unwrap();
    let dd = args.iter().position(|a| a == "--").unwrap();
    assert!(args[..dd].contains(&"--reporter=junit".to_string()));
    assert_eq!(args[dd + 1], "src/a.test.ts");
}

#[test]
fn inject_jest() {
    let (args, spec) = inject_reporter(&argv(&["npx", "jest", "--ci"])).unwrap();
    assert_eq!(spec.format, ReportFormat::JestJson);
    assert!(args.contains(&"--json".to_string()));
    assert!(args.iter().any(|a| a.starts_with("--outputFile=")));
}

#[test]
fn inject_go_test() {
    let (args, spec) = inject_reporter(&argv(&["go", "test", "./..."])).unwrap();
    assert_eq!(spec.format, ReportFormat::GoTestJson);
    assert_eq!(args, argv(&["go", "test", "-json", "./..."]));
}

#[test]
fn inject_eslint() {
    let (args, spec) = inject_reporter(&argv(&["eslint", "."])).unwrap();
    assert_eq!(spec.format, ReportFormat::EslintJson);
    assert_eq!(&args[..2], &argv(&["eslint", "."])[..]);
    assert!(args.contains(&"--format=json".to_string()));
    assert!(args.iter().any(|a| a.starts_with("--output-file=")));
}

#[test]
fn inject_ruff_check() {
    let (args, spec) = inject_reporter(&argv(&["ruff", "check", "."])).unwrap();
    assert_eq!(spec.format, ReportFormat::RuffJson);
    assert!(args.contains(&"--output-format=json".to_string()));
    assert!(args.iter().any(|a| a.starts_with("--output-file=")));
    assert!(inject_reporter(&argv(&["ruff", "format", "."])).is_none());
}

#[test]
fn inject_pytest_direct_and_via_python() {
    let (args, spec) = inject_reporter(&argv(&["pytest", "-q"])).unwrap();
    assert_eq!(spec.format, ReportFormat::Junit);
    assert!(args.iter().any(|a| a.starts_with("--junitxml=")));
    let (args, _) = inject_reporter(&argv(&["python", "-m", "pytest"])).unwrap();
    assert!(args.iter().any(|a| a.starts_with("--junitxml=")));
}

#[test]
fn inject_skips_wrappers() {
    for cmd in [
        &["npm", "test"][..],
        &["npm", "run", "lint"],
        &["make", "ci"],
        &["bin/ci"],
        &["sh", "-c", "vitest run"],
        &["pnpm", "test"],
        &["yarn", "test"],
        &["just", "ci"],
    ] {
        assert!(inject_reporter(&argv(cmd)).is_none(), "{cmd:?}");
    }
    assert!(inject_reporter(&[]).is_none());
}

#[test]
fn inject_respects_existing_reporter_flags() {
    assert!(inject_reporter(&argv(&["vitest", "run", "--reporter=verbose"])).is_none());
    assert!(inject_reporter(&argv(&["eslint", ".", "-f", "stylish"])).is_none());
    assert!(inject_reporter(&argv(&["go", "test", "-json", "./..."])).is_none());
    assert!(inject_reporter(&argv(&["pytest", "--junitxml=out.xml"])).is_none());
}

#[test]
fn inject_leaves_tools_without_a_safe_reporter_alone() {
    // cargo's libtest JSON needs an env var on stable; tsc has no report format.
    assert!(inject_reporter(&argv(&["cargo", "test"])).is_none());
    assert!(inject_reporter(&argv(&["tsc", "--noEmit"])).is_none());
}

// ---- text parsers: other platforms and edge cases -----------------------------------------

fn parse_text_inline(parser: ParserKind, kind: CheckKind, log_text: &str) -> Parsed {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("check.log");
    std::fs::write(&log, log_text).unwrap();
    let input = ParseInput {
        check: "check",
        kind,
        report: None,
        parser: Some(&parser),
        log: &log,
    };
    parse(&input)
}

#[test]
fn mypy_posix_paths_notes_and_columns() {
    let p = parse_text_inline(
        ParserKind::Mypy,
        CheckKind::Typecheck,
        "pkg/a.py:3:5: error: Argument 1 has incompatible type \"int\"; expected \"str\"  [arg-type]\n\
         pkg/a.py:3:5: note: Did you mean something else?\n\
         pkg/b.py:9: error: Name \"x\" is not defined  [name-defined]\n\
         Found 2 errors in 2 files (checked 5 source files)\n",
    );
    assert_eq!(
        summary(&p),
        vec![
            (
                Some("arg-type"),
                Some("pkg/a.py"),
                Some(3),
                "Argument 1 has incompatible type \"int\"; expected \"str\"",
            ),
            (
                Some("name-defined"),
                Some("pkg/b.py"),
                Some(9),
                "Name \"x\" is not defined",
            ),
        ]
    );
    assert_eq!(
        p.failures[0].detail.as_deref(),
        Some("Did you mean something else?")
    );
    assert_eq!(p.failures[0].log_lines, Some((1, 2)));
}

#[test]
fn tsc_chained_diagnostics_keep_their_continuation_lines() {
    let p = parse_text_inline(
        ParserKind::Tsc,
        CheckKind::Typecheck,
        "src/a.ts(4,7): error TS2345: Argument of type 'X' is not assignable to parameter of type 'Y'.\n  Type 'X' is missing the following properties from type 'Y': a, b\nsrc/b.ts(1,1): error TS1005: ';' expected.\n",
    );
    assert_eq!(p.failures.len(), 2);
    assert_eq!(p.failures[0].line, Some(4));
    assert_eq!(p.failures[0].log_lines, Some((1, 2)));
    assert!(
        p.failures[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("missing the following properties")
    );
    assert_eq!(p.failures[1].test_id.as_deref(), Some("TS1005"));
}

#[test]
fn pytest_without_summary_block_uses_section_headers() {
    let p = parse_text_inline(
        ParserKind::Pytest,
        CheckKind::Test,
        "=================================== FAILURES ===================================\n\
         ________________________________ test_slugify _________________________________\n\
         \n\
         \x20   def test_slugify():\n\
         >       assert 1 == 2\n\
         E       assert 1 == 2\n\
         \n\
         tests/test_text.py:5: AssertionError\n\
         ============================== 1 failed in 0.10s ===============================\n",
    );
    assert_eq!(
        summary(&p),
        vec![(
            Some("test_slugify"),
            Some("tests/test_text.py"),
            Some(5),
            "assert 1 == 2",
        )]
    );
    assert_eq!(p.tests_run, Some(1));
}

#[test]
fn golangci_without_columns_and_with_two_findings() {
    let p = parse_text_inline(
        ParserKind::GolangciLint,
        CheckKind::Lint,
        "pkg/a.go:10: S1000: should use a simple channel send (gosimple)\n\
         pkg/b.go:3:2: exported function F should have comment (revive)\n\
         \tfunc F() {}\n\
         \t^\n",
    );
    assert_eq!(p.failures.len(), 2);
    assert_eq!(p.failures[0].file.as_deref(), Some("pkg/a.go"));
    assert_eq!(p.failures[0].test_id.as_deref(), Some("gosimple"));
    assert_eq!(p.failures[1].line, Some(3));
    assert!(p.failures[1].detail.as_deref().unwrap().contains("func F"));
}

#[test]
fn long_details_are_capped() {
    let big = format!("{}the end", "x".repeat(40_000));
    let xml = format!(
        r#"<testsuite><testcase classname="a.b" name="t"><failure message="m">{big}</failure></testcase></testsuite>"#
    );
    let format = ReportFormat::Junit;
    let log = PathBuf::from("x.log");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Test,
        report: Some((&format, xml.as_bytes())),
        parser: None,
        log: &log,
    };
    let p = parse(&input);
    let detail = p.failures[0].detail.as_deref().unwrap();
    assert!(detail.chars().count() <= 16_000);
    assert!(detail.ends_with("the end"));
}

// ---- review fixes: scale, malformed input, Windows paths ----------------------------------

/// Fails when `large` (4 times the input of `small`) costs 8 times as much or more: linear work
/// costs about 4 times as much, quadratic work about 16. Both are timed here, turn by turn, and
/// the fastest of 3 counts, so a slow or busy machine slows both sides alike.
fn assert_grows_linearly(mut small: impl FnMut(), mut large: impl FnMut()) {
    let time = |f: &mut dyn FnMut()| {
        let start = std::time::Instant::now();
        f();
        start.elapsed().as_secs_f64()
    };
    let (mut s, mut l) = (f64::MAX, f64::MAX);
    for _ in 0..3 {
        s = s.min(time(&mut small));
        l = l.min(time(&mut large));
    }
    assert!(
        l < 8.0 * s,
        "4 times the input took {:.1} times as long ({s:.3}s, then {l:.3}s)",
        l / s
    );
}

/// `go test -json` output of `tests` tests, every tenth of which fails.
fn gotest_events(tests: usize) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    for i in 0..tests {
        let fail = i % 10 == 0;
        let t = format!("TestN{i}");
        writeln!(s, r#"{{"Action":"run","Package":"p/q","Test":"{t}"}}"#).unwrap();
        writeln!(
            s,
            r#"{{"Action":"output","Package":"p/q","Test":"{t}","Output":"    x_test.go:{}: boom\n"}}"#,
            i + 1
        )
        .unwrap();
        let action = if fail { "fail" } else { "pass" };
        writeln!(s, r#"{{"Action":"{action}","Package":"p/q","Test":"{t}"}}"#).unwrap();
    }
    s.push_str(r#"{"Action":"fail","Package":"p/q"}"#);
    s
}

#[test]
fn gotest_many_events_is_fast() {
    let format = ReportFormat::GoTestJson;
    let log = PathBuf::from("x.log");
    let parse_events = |s: &str| {
        parse(&ParseInput {
            check: "t",
            kind: CheckKind::Test,
            report: Some((&format, s.as_bytes())),
            parser: None,
            log: &log,
        })
    };
    let (small, large) = (gotest_events(2_500), gotest_events(10_000));
    let mut p = None;
    assert_grows_linearly(
        || {
            parse_events(&small);
        },
        || p = Some(parse_events(&large)),
    );
    let p = p.unwrap();
    assert_eq!(p.failures.len(), 1000);
    assert_eq!(p.tests_run, Some(10_000));
}

#[test]
fn gotest_subtests_report_only_the_leaf() {
    let s = concat!(
        r#"{"Action":"run","Package":"p","Test":"TestA"}"#,
        "\n",
        r#"{"Action":"run","Package":"p","Test":"TestA/sub"}"#,
        "\n",
        r#"{"Action":"output","Package":"p","Test":"TestA/sub","Output":"    a_test.go:4: bad\n"}"#,
        "\n",
        r#"{"Action":"fail","Package":"p","Test":"TestA/sub"}"#,
        "\n",
        r#"{"Action":"fail","Package":"p","Test":"TestA"}"#,
        "\n",
        r#"{"Action":"fail","Package":"p"}"#,
        "\n",
    );
    let format = ReportFormat::GoTestJson;
    let log = PathBuf::from("x.log");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Test,
        report: Some((&format, s.as_bytes())),
        parser: None,
        log: &log,
    };
    let p = parse(&input);
    assert_eq!(p.failures.len(), 1);
    assert_eq!(p.failures[0].test_id.as_deref(), Some("p.TestA/sub"));
}

fn run_format(format: ReportFormat, body: &[u8]) -> Parsed {
    let log = PathBuf::from("x.log");
    let input = ParseInput {
        check: "t",
        kind: CheckKind::Test,
        report: Some((&format, body)),
        parser: None,
        log: &log,
    };
    parse(&input)
}

#[test]
fn truncated_junit_keeps_failures_already_read() {
    let full = String::from_utf8(bytes("junit/vitest.xml")).unwrap();
    // Cut inside the second (billing) failure body.
    let cut = full.find("- Expected").unwrap();
    let p = run_format(ReportFormat::Junit, &full.as_bytes()[..cut]);
    assert!(p.structured);
    assert_eq!(p.failures.len(), 1);
    assert_eq!(
        p.failures[0].test_id.as_deref(),
        Some("auth › rejects expired token")
    );
}

#[test]
fn truncated_and_empty_inputs_never_panic() {
    let samples = [
        (ReportFormat::Junit, "junit/vitest.xml"),
        (ReportFormat::EslintJson, "eslint/eslint.json"),
        (ReportFormat::RuffJson, "ruff/ruff.json"),
        (ReportFormat::Sarif, "sarif/eslint.sarif"),
        (ReportFormat::JestJson, "jest/vitest.json"),
        (ReportFormat::VitestJson, "jest/vitest.json"),
        (ReportFormat::GoTestJson, "gotest/gotest.json"),
        (ReportFormat::CargoLibtestJson, "libtest/libtest.json"),
    ];
    for (format, rel) in samples {
        let full = bytes(rel);
        for n in [0, 1, full.len() / 3, full.len() / 2, full.len() - 1] {
            let _ = run_format(format, &full[..n]);
        }
        let p = run_format(format, b"");
        assert!(!p.structured, "{rel}: empty file is not a report");
        assert!(p.failures.is_empty());
    }
    // Truncated JSON is not a report either.
    let full = bytes("eslint/eslint.json");
    assert!(!run_format(ReportFormat::EslintJson, &full[..full.len() / 2]).structured);
}

#[test]
fn eslint_entry_without_messages_is_skipped() {
    let json = br#"[{"filePath":"/r/a.js"},
        {"filePath":"/r/b.js","messages":[{"ruleId":"x","severity":2,"message":"bad","line":2,"column":1}]}]"#;
    let p = run_format(ReportFormat::EslintJson, json);
    assert!(p.structured);
    assert_eq!(p.failures.len(), 1);
    assert_eq!(p.failures[0].file.as_deref(), Some("/r/b.js"));
}

#[test]
fn windows_absolute_paths_become_repo_relative() {
    for path in [
        r"C:\work\repo\src\a.ts",
        "file:///C:/work/repo/src/a.ts",
        r"c:\work\repo\src\a.ts",
        "file:///c:/work/repo/src/a.ts",
        "file:///C%3A/work/repo/src/a.ts",
    ] {
        let json = format!(
            r#"[{{"filePath":{},"messages":[{{"ruleId":"r","severity":2,"message":"m","line":1}}]}}]"#,
            serde_json::to_string(path).unwrap()
        );
        let format = ReportFormat::EslintJson;
        let log = PathBuf::from("x.log");
        let input = ParseInput {
            check: "t",
            kind: CheckKind::Lint,
            report: Some((&format, json.as_bytes())),
            parser: None,
            log: &log,
        };
        for root in [r"C:\work\repo", "c:/work/repo", r"C:\work\repo\"] {
            let p = parse_in(&input, Some(Path::new(root)));
            assert_eq!(
                p.failures[0].file.as_deref(),
                Some("src/a.ts"),
                "{path} in {root}"
            );
        }
    }
}

/// The file fails and its test passed: node says why in a comment alone.
#[test]
fn node_test_names_an_error_from_after_a_test() {
    // As TAP, which node 22 writes to a pipe, and as `spec`, which later versions do.
    for log in [
        "node-test/late-rejection.log",
        "node-test/late-rejection-spec.log",
    ] {
        let p = text(ParserKind::Generic, CheckKind::Test, log);
        assert_eq!(p.failures.len(), 1, "{log}");
        let f = &p.failures[0];
        assert_eq!(f.test_id.as_deref(), Some("a.test.js"), "{log}");
        assert_eq!(
            (f.message.as_str(), f.line),
            (
                "TypeError: late rejection, after the test \"passes\" ended",
                Some(2)
            ),
            "{log}"
        );
    }
}
