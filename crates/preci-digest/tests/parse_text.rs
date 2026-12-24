//! Tools whose plain output preci knows by its shape, without a `parser` or a report. Every file is
//! real output; see `tests/data/README.md`.

use std::path::{Path, PathBuf};

use preci_core::config::CheckKind;
use preci_core::report::Failure;
use preci_digest::parse::{ParseInput, Parsed, parse_in};

fn data(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(rel)
}

fn read_in(rel: &str, kind: CheckKind, root: &Path) -> Parsed {
    let log = data(rel);
    let input = ParseInput {
        check: "check",
        kind,
        report: None,
        parser: None,
        log: &log,
    };
    parse_in(&input, Some(root))
}

fn read(rel: &str, kind: CheckKind, root: &str) -> Parsed {
    read_in(rel, kind, Path::new(root))
}

/// `name | file:line | message` for every failure.
fn rows(p: &Parsed) -> Vec<String> {
    p.failures
        .iter()
        .map(|f| {
            let place = match (&f.file, f.line) {
                (Some(file), Some(line)) => format!("{file}:{line}"),
                (Some(file), None) => file.clone(),
                _ => "-".into(),
            };
            let name = f.test_id.as_deref().unwrap_or("-");
            format!("{name} | {place} | {}", f.message)
        })
        .collect()
}

/// The lines of the log that a failure points to hold its message.
#[track_caller]
fn points_at_itself(rel: &str, p: &Parsed) {
    let log = std::fs::read_to_string(data(rel)).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    for f in &p.failures {
        let (from, to) = f.log_lines.expect("a failure from a log has lines");
        let block = lines[from as usize - 1..to as usize].join("\n");
        let said = f.message.split(": ").last().unwrap();
        assert!(block.contains(said), "{:?} not in {from}-{to}", f.message);
    }
}

fn detail(f: &Failure) -> &str {
    f.detail.as_deref().unwrap_or("")
}

#[test]
fn mocha() {
    let p = read("mocha/mocha.txt", CheckKind::Test, "/work/mocha");
    assert_eq!(
        rows(&p),
        [
            "shop › multiplies the price | test/shop.test.js:45 | AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:",
            "shop › reads the user name | src/shop.js:2 | TypeError: Cannot read properties of undefined (reading 'name')",
            "shop › builds the cart | test/shop.test.js:51 | AssertionError [ERR_ASSERTION]: Expected values to be strictly deep-equal:",
        ]
    );
    assert_eq!(p.counted, Some(43));
    assert!(!p.structured);
    assert!(detail(&p.failures[0]).contains("253 !== 750"));
    points_at_itself("mocha/mocha.txt", &p);
}

#[test]
fn node_test_in_both_forms() {
    for file in ["node-test/tap.txt", "node-test/spec.txt"] {
        let p = read(file, CheckKind::Test, "/work/nodetest");
        let got = rows(&p);
        assert_eq!(got.len(), 3, "{file}: {got:#?}");
        for (row, (name, place)) in got.iter().zip([
            ("multiplies the price", "test/shop.test.js:"),
            ("reads the user name", "src/shop.js:2"),
            ("builds the cart", "test/shop.test.js:"),
        ]) {
            assert!(row.contains(name) && row.contains(place), "{file}: {row}");
        }
        assert_eq!(p.counted, Some(43), "{file}");
        let cart = detail(&p.failures[2]);
        assert!(cart.contains("USD") && cart.contains("EUR"), "{cart}");
    }
}

/// Node counts a file in which the pattern matched nothing as a test that passed. A second try that
/// ran nothing would then look like a pass.
#[test]
fn node_test_files_without_a_match_are_no_tests() {
    for file in ["node-test/tap-no-match.txt", "node-test/spec-no-match.txt"] {
        let p = read(file, CheckKind::Test, "/work/nodetest");
        assert_eq!(p.counted, Some(0), "{file}");
        assert!(p.failures.is_empty(), "{file}");
    }
}

#[test]
fn unittest() {
    let p = read("unittest/unittest.txt", CheckKind::Test, "/work/unittest");
    assert_eq!(
        rows(&p),
        [
            "test_shop.T.test_user | shop.py:5 | KeyError: 'profil'",
            "test_shop.T.test_cart | test_shop.py:10 | AssertionError: {'items': [1, 2], 'total': 350, 'currency': 'USD'} != {'items': [1, 2], 'total': 350, 'currency': 'EUR'}",
            "test_shop.T.test_price | test_shop.py:6 | AssertionError: 253 != 750",
        ]
    );
    assert_eq!(p.counted, Some(3));
    points_at_itself("unittest/unittest.txt", &p);
}

#[test]
fn cargo_test_reads_every_failure() {
    let p = read("cargo/cargo.txt", CheckKind::Test, "/work/app");
    assert_eq!(
        rows(&p),
        [
            "tests::multiplies | src/lib.rs:9 | assertion `left == right` failed",
            "tests::first_of_one | src/lib.rs:2 | index out of bounds: the len is 1 but the index is 1",
        ]
    );
    assert_eq!(p.counted, Some(2));
    points_at_itself("cargo/cargo.txt", &p);
}

#[test]
fn mypy_reads_every_error() {
    let p = read("mypy/two.txt", CheckKind::Typecheck, "/work/mypy");
    let got = rows(&p);
    assert_eq!(got.len(), 2, "{got:#?}");
    assert!(got[1].contains("a.py:4") && got[1].contains("arg-type"));
}

#[test]
fn linters() {
    let p = read("biome/biome.txt", CheckKind::Lint, "/work/biome");
    assert_eq!(
        rows(&p),
        [
            "suspicious/noDoubleEquals | src/a.js:2 | Using == may be unsafe if you are relying on type coercion.",
            "suspicious/noDebugger | src/a.js:2 | This is an unexpected use of the debugger statement.",
            "suspicious/noDuplicateObjectKeys | src/a.js:3 | This property is later overwritten by an object member with the same name.",
        ]
    );
    let p = read("prettier/prettier.txt", CheckKind::Lint, "/work/prettier");
    assert_eq!(
        rows(&p),
        ["not formatted | src/a.js | ", "not formatted | src/b.js | "]
    );
    let p = read("eslint/stylish.txt", CheckKind::Lint, "/work/eslint");
    assert_eq!(
        rows(&p),
        [
            "no-unused-vars | src/a.js:2 | 'unused' is assigned a value but never used",
            "no-undef | src/b.js:1 | 'missing' is not defined",
            "no-empty | src/b.js:2 | Empty block statement",
        ]
    );
    let p = read("oxlint/oxlint.txt", CheckKind::Lint, "/work/oxlint");
    let got = rows(&p);
    assert_eq!(got.len(), 2, "{got:#?}");
    assert!(got[0].starts_with("eslint(no-debugger) | src/a.js:2 | `debugger` statement"));
    let p = read("ruff/ruff.txt", CheckKind::Lint, "/work/ruff");
    assert_eq!(
        rows(&p),
        [
            "F401 | a.py:1 | `os` imported but unused",
            "F821 | a.py:3 | Undefined name `y`"
        ]
    );
}

#[test]
fn vitest_and_jest_without_a_report() {
    for (file, root) in [
        ("jest/vitest.txt", "/work/vitest"),
        ("jest/jest.txt", "/work/jestcjs"),
    ] {
        let p = read(file, CheckKind::Test, root);
        let got = rows(&p);
        assert_eq!(got.len(), 3, "{file}: {got:#?}");
        assert!(
            got.iter().all(|r| r.contains(" | test/shop.test.js")),
            "{got:#?}"
        );
        assert!(
            got[0].starts_with("shop › multiplies the price"),
            "{got:#?}"
        );
        // vitest itself names only the line of the test.
        if file == "jest/jest.txt" {
            assert!(detail(&p.failures[1]).contains("src/shop.js:2"), "{file}");
        }
        assert_eq!(p.counted, Some(43), "{file}");
    }
}

/// Three packages, and one test fails in `@m/api`, whose folder is `packages/api`.
#[test]
fn runners_of_many_packages() {
    let repo = tempfile::tempdir().unwrap();
    for name in ["api", "core", "ui"] {
        let dir = repo.path().join("packages").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let package = format!(r#"{{"name":"@m/{name}"}}"#);
        std::fs::write(dir.join("package.json"), package).unwrap();
        std::fs::write(dir.join("i.test.js"), "").unwrap();
    }
    for file in ["turbo", "nx", "nx-stream", "lerna", "pnpm"] {
        let rel = format!("runners/{file}.txt");
        let p = read_in(&rel, CheckKind::Test, repo.path());
        let got = rows(&p);
        assert_eq!(got.len(), 1, "{file}: {got:#?}");
        assert!(
            got[0].starts_with("v is one in api | packages/api/i.test.js:3 | ")
                && got[0].contains("expected 42 to be 1"),
            "{file}: {got:#?}"
        );
        points_at_itself(&rel, &p);
    }
}

/// Ordinary text, and output that holds the words of a tool without being its output.
#[test]
fn other_text_is_not_taken_for_a_tool() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("x.log");
    let text = "building\n  1) first do this\n  2) then that\nerror: it broke\nnot ok yet\n[warn] src/a.js is old\nERROR: job (nightly) failed\nFAIL: nothing\nTests: many\nmain.go: 3: x\n";
    std::fs::write(&log, text).unwrap();
    let input = ParseInput {
        check: "check",
        kind: CheckKind::Test,
        report: None,
        parser: None,
        log: &log,
    };
    let p = parse_in(&input, None);
    assert_eq!(rows(&p), Vec::<String>::new());
}
