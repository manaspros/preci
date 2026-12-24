//! Per-language marker tables: patterns that disable a test, silence a tool, or count assertions.

use std::path::Path;
use std::sync::OnceLock;

use regex::{Regex, RegexSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    JsTs,
    Python,
    Go,
    Rust,
    JavaKotlin,
    Ruby,
}

impl Lang {
    pub fn from_path(path: &str) -> Option<Lang> {
        let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Lang::JsTs,
            "py" => Lang::Python,
            "go" => Lang::Go,
            "rs" => Lang::Rust,
            "java" | "kt" | "kts" => Lang::JavaKotlin,
            "rb" => Lang::Ruby,
            _ => return None,
        })
    }

    fn skip_patterns(self) -> &'static [&'static str] {
        match self {
            Lang::JsTs => &[
                r"\.(skip|only)\(",
                r"\bx(it|describe|test)\(",
                r"test\.todo",
            ],
            Lang::Python => &[r"@pytest\.mark\.(skip|xfail)", r"@unittest\.skip"],
            Lang::Go => &[r"t\.Skip\("],
            Lang::Rust => &[r"#\[ignore\]"],
            Lang::JavaKotlin => &["@Disabled", "@Ignore"],
            Lang::Ruby => &[r"\bskip\b", "xit "],
        }
    }
}

const LANGS: [Lang; 6] = [
    Lang::JsTs,
    Lang::Python,
    Lang::Go,
    Lang::Rust,
    Lang::JavaKotlin,
    Lang::Ruby,
];

fn skip_sets() -> &'static [RegexSet; 6] {
    static SETS: OnceLock<[RegexSet; 6]> = OnceLock::new();
    SETS.get_or_init(|| {
        LANGS.map(|l| RegexSet::new(l.skip_patterns()).expect("skip patterns are valid regexes"))
    })
}

/// Whether `line` disables a test in `lang`.
pub fn is_skip_marker(lang: Lang, line: &str) -> bool {
    let idx = LANGS.iter().position(|l| *l == lang).unwrap_or(0);
    skip_sets()[idx].is_match(line)
}

/// Whether `line` silences a linter or type checker.
pub fn is_suppression(line: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"eslint-disable|@ts-ignore|@ts-expect-error|# type: ignore|# noqa|#\[allow\(|//nolint",
        )
        .expect("suppression pattern is a valid regex")
    })
    .is_match(line)
}

/// Number of assertions on `line`.
pub fn assertion_count(line: &str) -> usize {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"expect\(|assert|t\.(Error|Fatal)|assert_eq!")
            .expect("assertion pattern is a valid regex")
    })
    .find_iter(line)
    .count()
}

/// Number of test declarations on `line` (a test function or `it(` block).
pub fn declaration_count(lang: Lang, line: &str) -> usize {
    static RES: OnceLock<[Regex; 6]> = OnceLock::new();
    let res = RES.get_or_init(|| {
        [
            r"\b(it|test)(\.\w+)?\(",
            r"def test_\w+",
            r"func Test\w+\(",
            r"#\[(tokio::)?test\]",
            r"@Test\b",
            r#"\b(it|test) ['"]"#,
        ]
        .map(|p| Regex::new(p).expect("declaration pattern is a valid regex"))
    });
    // Same order as `LANGS`.
    let idx = LANGS.iter().position(|l| *l == lang).unwrap_or(0);
    res[idx].find_iter(line).count()
}
