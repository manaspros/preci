//! Errors in the plain output of cargo and rustc: an `error:` line and the `-->` line under it.
//! A hosted log has no report file, and what else such a step printed is noise beside these.

use std::collections::HashSet;
use std::sync::LazyLock;

use preci_core::config::CheckKind;
use preci_core::report::{Failure, Novelty};
use regex::Regex;

/// How far under the `-->` line the source line is looked for.
const BLOCK: usize = 8;
const MAX_CHARS: usize = 300;

/// cargo can say what it was doing first: ``... exited with an error: error: duplicate key``.
static ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|: )(?P<said>error(?:\[E\d+\])?: \S.*)$").expect("error pattern")
});
static ARROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*--> (?P<at>(?P<file>.+?):(?P<line>\d+):\d+)$").expect("arrow pattern")
});
/// A numbered line of source, with the mark that starts a span of several lines.
static SOURCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*\d+ \|\s+(?:[/|] )?(?P<code>\S.*)$").expect("source pattern")
});

/// The compiler errors in `log`, each once. The `detail` of one is its `--> file:line:column`
/// line and, when there is one, the line of source it points at.
pub fn compiler_errors(check: &str, kind: CheckKind, log: &str) -> Vec<Failure> {
    let lines: Vec<&str> = log.lines().collect();
    let mut found: Vec<Failure> = Vec::new();
    let mut known = HashSet::new();
    for (at, line) in lines.iter().enumerate() {
        let Some(error) = line
            .contains("error")
            .then(|| ERROR.captures(line))
            .flatten()
        else {
            continue;
        };
        let under = lines.iter().enumerate().skip(at + 1).take(2);
        let Some((arrow, place)) = under
            .into_iter()
            .find_map(|(i, l)| Some((i, ARROW.captures(l)?)))
        else {
            continue;
        };
        let message: String = error["said"].chars().take(MAX_CHARS).collect();
        let file = place["file"].to_string();
        let number = place["line"].parse().ok();
        if !known.insert((message.clone(), file.clone(), number)) {
            continue;
        }
        let source = lines
            .iter()
            .enumerate()
            .skip(arrow + 1)
            .take(BLOCK)
            // Not into the next error, when nothing keeps the two apart.
            .take_while(|(_, l)| !l.is_empty() && !ERROR.is_match(l) && !ARROW.is_match(l))
            .find_map(|(i, l)| Some((i, SOURCE.captures(l)?["code"].to_string())));
        let mut detail = format!("--> {}", &place["at"]);
        let mut end = arrow;
        if let Some((i, code)) = source {
            detail.push('\n');
            detail.extend(code.chars().take(MAX_CHARS));
            end = i;
        }
        found.push(Failure {
            check: check.to_string(),
            kind,
            test_id: None,
            file: Some(file),
            line: number,
            message,
            detail: Some(detail),
            log_lines: Some((at as u64 + 1, end as u64 + 1)),
            novelty: Novelty::Unknown,
            fingerprint: String::new(),
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(log: &str) -> Vec<(String, String, u32, String)> {
        compiler_errors("c", CheckKind::Lint, log)
            .into_iter()
            .map(|f| {
                (
                    f.message,
                    f.file.unwrap(),
                    f.line.unwrap(),
                    f.detail.unwrap(),
                )
            })
            .collect()
    }

    fn one(message: &str, file: &str, line: u32, detail: &str) -> (String, String, u32, String) {
        (message.into(), file.into(), line, detail.into())
    }

    #[test]
    fn a_cargo_error_after_other_words() {
        let log = "`cargo metadata` exited with an error: error: duplicate key\n  --> Cargo.toml:97:1\n   |\n97 | base64 = \"0.23\"\n   | ^^^^^^\n";
        assert_eq!(
            found(log),
            [one(
                "error: duplicate key",
                "Cargo.toml",
                97,
                "--> Cargo.toml:97:1\nbase64 = \"0.23\""
            )]
        );
    }

    #[test]
    fn rustc_and_clippy_once_each() {
        let block = "error: this `impl` can be derived\n  --> a/mod.rs:90:1\n   |\n90 | / impl Default for Part {\n91 | |     fn default() -> Self {\n\nerror[E0425]: cannot find value `x`\n --> src\\lib.rs:2:5\n";
        let log = format!("{block}{block}error: could not compile `a` (lib)\n");
        assert_eq!(
            found(&log),
            [
                one(
                    "error: this `impl` can be derived",
                    "a/mod.rs",
                    90,
                    "--> a/mod.rs:90:1\nimpl Default for Part {"
                ),
                one(
                    "error[E0425]: cannot find value `x`",
                    "src\\lib.rs",
                    2,
                    "--> src\\lib.rs:2:5"
                ),
            ]
        );
    }

    #[test]
    fn an_error_without_a_place_and_a_warning_are_not_these() {
        let log = "error: build failed\n\nwarning: unused\n --> src/lib.rs:1:1\n";
        assert_eq!(found(log), []);
    }
}
