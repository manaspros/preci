//! What a repair needs from a failure beside its first line: the expected and the received value,
//! the assertion, and the place in one's own code. Read from the text that the parsers keep in
//! [`Failure::detail`], because every tool writes these a little differently.

use std::sync::LazyLock;

use preci_core::report::Failure;
use regex::Regex;

/// Most lines of values taken from one failure.
const MAX_VALUES: usize = 8;
/// Most lines of a message in no known form.
const MAX_REST: usize = 4;

fn pattern(p: &str) -> Regex {
    Regex::new(p).expect("pattern is valid")
}

/// `at user (file:///C:/a/shop.js:2:42)`, `❯ user src/shop.js:2:38`, `at a.js:4:1`.
static JS_FRAME: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^\s*(?:at |❯ )(?:.*?[\s(])??((?:file:///?)?(?:[A-Za-z]:)?[^\s:()]+\.\w+):(\d+)(?::\d+)?\)?",
    )
});
static PY_FRAME: LazyLock<Regex> = LazyLock::new(|| pattern(r#"^\s*File "([^"<>]+)", line (\d+)"#));
/// `shop.py:5: KeyError`, under each piece of code in pytest's output.
static PYTEST_FRAME: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(\S+\.py):(\d+): ?\w*$"));
static VALUE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^\s*(?i:(expected|received|actual|got|want|left|right))(?: \w+){0,3}:\s+(\S.*?),?\s*$",
    )
});
static PYTEST_ERROR: LazyLock<Regex> = LazyLock::new(|| pattern(r"^E\s{2,}(\S.*)$"));
/// The line of code an error is at: `> 45 |   expect(...)`, and Biome's `> 2 │ if`.
static CODE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\s*>\s*\d+ [|│]\s?(.*\S)\s*$"));
/// vitest marks that line only with a `^` under it.
static NUMBERED: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\s*\d+\s*[|│](.*)$"));
static CARET: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\s*[|│]\s*\^"));
static PYTEST_CODE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^>\s{2,}(\S.*)$"));

/// Not one's own code: dependencies, the runtime, and code without a file.
pub(crate) fn is_foreign(path: &str) -> bool {
    let path = path.replace('\\', "/");
    let lower = path.to_ascii_lowercase();
    [
        "node_modules/",
        "site-packages/",
        "dist-packages/",
        "/rustc/",
        "/.cargo/registry/",
    ]
    .iter()
    .any(|p| path.contains(p))
        || path.starts_with("node:")
        || path.starts_with('<')
        // Python's own, which Windows has in `Lib` without the version.
        || ["/lib/unittest/", "/lib/importlib/"].iter().any(|p| lower.contains(p))
        || lower.ends_with("/lib/ast.py")
        || path.contains("/lib/python")
}

/// The place in one's own code closest to the error: the first own frame of a JavaScript stack, the
/// last of a Python one, which is printed the other way round.
pub(crate) fn own_frame(text: &str) -> Option<(String, u32)> {
    let find = |re: &Regex, line: &str| {
        let c = re.captures(line)?;
        let line = c[2].parse().ok()?;
        (!is_foreign(&c[1])).then(|| (c[1].to_string(), line))
    };
    // Most lines are none of these, and a look at the first word is quicker than a pattern.
    let first = |line: &str, words: &[&str]| {
        let line = line.trim_start();
        words.iter().any(|w| line.starts_with(w))
    };
    let mut js = text.lines().filter(|l| first(l, &["at ", "❯ "]));
    let mut python = text.lines().rev().filter(|l| first(l, &["File "]));
    let mut pytest = text.lines().rev().filter(|l| l.contains(".py:"));
    js.find_map(|l| find(&JS_FRAME, l))
        .or_else(|| python.find_map(|l| find(&PY_FRAME, l)))
        .or_else(|| pytest.find_map(|l| find(&PYTEST_FRAME, l)))
}

/// `text` without the long rows of JavaScript frames in dependencies and the runtime. The first of
/// each row stays: it is what one's own code called.
pub(crate) fn short_stacks(text: &str) -> String {
    let foreign = |line: &str| {
        line.trim_start().starts_with("at ")
            && JS_FRAME.captures(line).is_none_or(|c| is_foreign(&c[1]))
            && (line.trim_end().ends_with(')') || line.contains("node:"))
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let row = lines[i..].iter().take_while(|l| foreign(l)).count();
        if row < 3 {
            out.extend(lines[i..i + row.max(1)].iter().map(|l| l.to_string()));
            i += row.max(1);
            continue;
        }
        out.push(lines[i].to_string());
        out.push(format!("    … {} more frames outside your code", row - 1));
        i += row;
    }
    out.join("\n")
}

/// What the signs of a diff stand for: (minus, plus).
fn legend(line: &str) -> Option<(&'static str, &'static str)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    match words.as_slice() {
        ["+", "expected", "-", "actual"] => Some(("received", "expected")),
        ["+", "actual", "-", "expected"] => Some(("expected", "received")),
        // jest puts the number of lines behind.
        ["-", "Expected" | "Snapshot", ..] => Some(("expected", "received")),
        _ => None,
    }
}

fn is_frame(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("at ")
        || line.starts_with("❯ ")
        || line.starts_with("File \"")
        || line.starts_with("Traceback ")
}

/// The lines worth showing under the first line of `f`'s message, most important first.
pub(crate) fn facts(f: &Failure) -> Vec<String> {
    let Some(detail) = f.detail.as_deref() else {
        return Vec::new();
    };
    let message = f.message.as_str();
    let mut out = values(detail, message).unwrap_or_else(|| rest(detail, message));
    if let Some((file, line)) = own_frame(detail) {
        let file = file.replace('\\', "/");
        let known = f.file.as_deref() == Some(file.as_str()) && f.line == Some(line);
        if !known && !file.starts_with("file:") {
            out.push(format!("at {file}:{line}"));
        }
    }
    if let Some(code) = code(detail) {
        out.push(format!("> {code}"));
    }
    out
}

/// Expected and received values, with a diff cut down to the lines that differ. Without those that
/// the message has already, and `None` when the tool names no values.
fn values(detail: &str, message: &str) -> Option<Vec<String>> {
    let mut found: Vec<Value> = Vec::new();
    let mut part = DiffPart::default();
    let mut signs = None;
    let mut in_diff = false;
    for line in detail.lines() {
        if is_frame(line) {
            if in_diff {
                break;
            }
            continue;
        }
        if let Some(new) = legend(line) {
            // mocha shows the diff of node's assertion and then its own of the same values.
            if in_diff {
                break;
            }
            signs = Some(new);
            continue;
        }
        let text = line.trim_start();
        if let Some((minus, plus)) = signs {
            if matches!(
                text.split_whitespace().take(2).collect::<Vec<_>>()[..],
                ["+", "Received"]
            ) && !in_diff
            {
                continue;
            }
            let of = |sign: char, label| Some((label, text.strip_prefix(sign)?.trim()));
            if let Some((label, value)) = of('-', minus).or_else(|| of('+', plus)) {
                in_diff = true;
                part.add(label, value.trim_end_matches(','), &mut found);
                continue;
            }
            part.end(&mut found);
        }
        if let Some(c) = PYTEST_ERROR.captures(line) {
            let said = c[1].trim();
            if said.starts_with("Full diff") {
                break;
            }
            let noise = ["Use -v", "Omitting ", "Skipping "];
            if !message.contains(said) && !noise.iter().any(|n| said.starts_with(n)) {
                found.push(Value::new("", said));
            }
        } else if let Some(c) = VALUE.captures(line)
            && !c[2].contains("[Object]")
            && !in_diff
        {
            let label = match c[1].to_ascii_lowercase().as_str() {
                "expected" | "want" => "expected",
                "received" | "actual" | "got" => "received",
                "left" => "left",
                _ => "right",
            };
            found.push(Value::new(label, &c[2]));
        } else if text.contains(" !== ") && !message.contains(text) && !in_diff {
            found.push(Value::new("", text.trim_end()));
        }
    }
    part.end(&mut found);
    found.dedup();
    // `253 !== 750` says it all.
    if found
        .iter()
        .any(|v| v.label.is_empty() && v.said.contains(" !== "))
    {
        found.retain(|v| v.label.is_empty());
    }
    (!found.is_empty()).then(|| pairs(&found, message))
}

#[derive(PartialEq)]
struct Value {
    label: &'static str,
    said: String,
    /// It belongs to no other value.
    alone: bool,
}

impl Value {
    fn new(label: &'static str, said: &str) -> Value {
        Value {
            label,
            said: said.to_string(),
            alone: false,
        }
    }
}

/// The lines of a diff that differ in one place: first those of one side, then those of the other.
#[derive(Default)]
struct DiffPart {
    sides: Vec<(&'static str, Vec<String>)>,
}

impl DiffPart {
    fn add(&mut self, label: &'static str, said: &str, found: &mut Vec<Value>) {
        if self.sides.last().is_none_or(|(last, _)| *last != label) {
            if self.sides.len() == 2 {
                self.end(found);
            }
            self.sides.push((label, Vec::new()));
        }
        if let Some((_, lines)) = self.sides.last_mut() {
            lines.push(said.to_string());
        }
    }

    /// Lines belong together by their position when both sides have the same number of them.
    /// Otherwise nobody knows which ones do.
    fn end(&mut self, found: &mut Vec<Value>) {
        let sides = std::mem::take(&mut self.sides);
        let value = |label, said: &String, alone| Value {
            label,
            said: said.clone(),
            alone,
        };
        let both = match &sides[..] {
            [(a, first), (b, second)] if first.len() == second.len() => {
                for (x, y) in first.iter().zip(second) {
                    let alone = x.is_empty() || y.is_empty();
                    found.extend([value(*a, x, alone), value(*b, y, alone)]);
                }
                true
            }
            _ => false,
        };
        if !both {
            for (label, lines) in &sides {
                found.extend(lines.iter().map(|said| value(*label, said, true)));
            }
        }
        // A blank line that differs says nothing by itself.
        found.retain(|v| !v.said.is_empty());
    }
}

/// Two values that belong together on one line.
fn pairs(found: &[Value], message: &str) -> Vec<String> {
    let in_message = |value: &str| {
        let bare = |c: char| c.is_alphanumeric() || c == '_';
        message.match_indices(value).any(|(at, _)| {
            !message[..at].ends_with(bare) && !message[at + value.len()..].starts_with(bare)
        })
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < found.len() {
        let Value { label, said, alone } = &found[i];
        let value = said;
        let pair = found.get(i + 1).filter(|next| {
            !alone
                && !next.alone
                && next.label != *label
                && !next.label.is_empty()
                && !label.is_empty()
        });
        i += 1 + usize::from(pair.is_some());
        let text = match pair.map(|v| (v.label, &v.said)) {
            Some((_, other)) if in_message(value) && in_message(other) => continue,
            Some((next, other)) => {
                // Always in this order, whatever the tool does.
                if matches!(*label, "received" | "right") {
                    format!("{next} {other}, {label} {value}")
                } else {
                    format!("{label} {value}, {next} {other}")
                }
            }
            None if label.is_empty() => value.clone(),
            None => format!("{label} {value}"),
        };
        out.push(text);
    }
    // Some reports have a message twice.
    let mut seen = std::collections::HashSet::new();
    out.retain(|line| seen.insert(line.clone()));
    if out.len() > MAX_VALUES {
        let more = out.len() - MAX_VALUES;
        out.truncate(MAX_VALUES);
        out.push(format!("… {more} more lines that differ"));
    }
    out
}

/// The next lines of a message in no known form: the causes of an error, a list of problems.
fn rest(detail: &str, message: &str) -> Vec<String> {
    let lines = detail
        .lines()
        .take_while(|l| !is_frame(l))
        .filter(|l| {
            let text = l.trim();
            text.chars().any(char::is_alphanumeric)
                && !text.contains(message)
                && !message.contains(text)
                && !NUMBERED.is_match(l)
                && !CODE.is_match(l)
                && !PYTEST_CODE.is_match(l)
                && !PYTEST_FRAME.is_match(l)
                && !text.starts_with("note: run with")
        })
        .map(|l| l.trim().to_string());
    lines.take(MAX_REST).collect()
}

/// The line of code the tool points at.
fn code(detail: &str) -> Option<String> {
    let lines: Vec<&str> = detail.lines().collect();
    lines.iter().enumerate().find_map(|(i, l)| {
        let marked = CODE.captures(l).or_else(|| PYTEST_CODE.captures(l));
        let marked = marked.or_else(|| {
            let under = lines.get(i + 1).is_some_and(|n| CARET.is_match(n));
            under.then(|| NUMBERED.captures(l)).flatten()
        });
        let code = marked?[1].trim().to_string();
        (!code.is_empty()).then_some(code)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(message: &str, detail: &str) -> Vec<String> {
        facts(&Failure {
            check: "t".into(),
            kind: preci_core::config::CheckKind::Test,
            test_id: Some("a".into()),
            file: Some("test/shop.test.js".into()),
            line: Some(45),
            message: message.into(),
            detail: Some(detail.into()),
            log_lines: None,
            novelty: preci_core::report::Novelty::New,
            fingerprint: String::new(),
        })
    }

    #[test]
    fn jest_says_the_values_under_its_message() {
        let said = of(
            "expect(received).toBe(expected) // Object.is equality",
            "Expected: 750\nReceived: 253\n    at Object.<anonymous> (test/shop.test.js:45:24)",
        );
        assert_eq!(said, ["expected 750, received 253"]);
    }

    #[test]
    fn long_rows_of_foreign_frames_are_counted() {
        let own = "Error: x\n    at user (src/a.js:2:3)";
        let far = "    at run (/w/node_modules/jest-circus/build/a.js:1:2)";
        let text =
            format!("{own}\n{far}\n    at new Promise (<anonymous>)\n{far}\n{far}\nand the end");
        assert_eq!(
            short_stacks(&text),
            format!("{own}\n{far}\n    … 3 more frames outside your code\nand the end")
        );
        let text = format!("{own}\n{far}\n{far}\n    at user (src/b.js:2:3)");
        assert_eq!(short_stacks(&text), text);
        // Words of a message, not a stack.
        let text = "at first\nat second\nat third";
        assert_eq!(short_stacks(text), text);
    }

    #[test]
    fn each_diff_has_its_own_signs_and_is_read_once() {
        let node = "+ actual - expected\n\n  {\n+   currency: 'USD',\n-   currency: 'EUR',\n    total: 350\n  }\n";
        let mocha = "      + expected - actual\n\n       {\n      -  \"currency\": \"USD\"\n      +  \"currency\": \"EUR\"\n";
        let want = ["expected currency: 'EUR', received currency: 'USD'"];
        assert_eq!(of("not equal:", node), want);
        assert_eq!(of("not equal:", &format!("{node}\n{mocha}")), want);
        assert_eq!(
            of("x", mocha),
            ["expected \"currency\": \"EUR\", received \"currency\": \"USD\""]
        );
    }

    #[test]
    fn a_diff_of_several_lines_is_paired_line_by_line() {
        let jest = |diff: &str| {
            of(
                "x",
                &format!("- Expected\n+ Received\n\n  {{\n{diff}  }}\n"),
            )
        };
        let two = "-   \"currency\": \"EUR\",\n-   \"total\": 350,\n+   \"currency\": \"USD\",\n+   \"total\": 400,\n";
        assert_eq!(
            jest(two),
            [
                "expected \"currency\": \"EUR\", received \"currency\": \"USD\"",
                "expected \"total\": 350, received \"total\": 400",
            ]
        );
        // One line more on one side: which belong together, nobody knows.
        let odd = "-   \"a\": 1,\n-   \"b\": 2,\n+   \"b\": 3,\n";
        let want = [
            "expected \"a\": 1",
            "expected \"b\": 2",
            "received \"b\": 3",
        ];
        assert_eq!(jest(odd), want);
        // Two places that differ.
        let apart = "-   \"a\": 1,\n    \"same\": 0,\n+   \"b\": 3,\n";
        assert_eq!(jest(apart), ["expected \"a\": 1", "received \"b\": 3"]);
    }

    #[test]
    fn what_the_message_says_is_not_said_again() {
        let detail =
            "AssertionError: expected 253 to be 750\n\n- Expected\n+ Received\n\n- 750\n+ 253\n";
        assert!(of("expected 253 to be 750", detail).is_empty());
        // 25 is not 253.
        let detail = "- Expected\n+ Received\n\n- 75\n+ 25\n";
        assert_eq!(
            of("expected 253 to be 750", detail),
            ["expected 75, received 25"]
        );
    }

    #[test]
    fn the_closest_own_line_and_the_code() {
        let js = "TypeError: x\n    at get (node_modules/a/b.js:1:1)\n    at user (src/shop.js:2:42)\n    at Context.<anonymous> (test/shop.test.js:45:1)";
        assert_eq!(of("x", js), ["at src/shop.js:2"]);
        let py = "Traceback (most recent call last):\n  File \"test_shop.py\", line 8, in test_user\n    user()\n  File \"shop.py\", line 5, in user\n    return u['profil']\n";
        assert_eq!(of("KeyError: 'profil'", py), ["at shop.py:5"]);
        let jest = "  44 | it()\n> 45 |   expect(1).toBe(2)\n     |   ^\n";
        assert_eq!(of("x", jest), ["> expect(1).toBe(2)"]);
    }

    #[test]
    fn an_error_in_no_known_form_keeps_its_next_lines() {
        let said = of(
            "Error: could not start",
            "Caused by:\n    0: no file\n    1: gone\n",
        );
        assert_eq!(said, ["Caused by:", "0: no file", "1: gone"]);
    }
}
