//! The error that kept a whole test file from running, as node and the tools on it print it.

use std::sync::LazyLock;

use regex::Regex;

use super::Cx;
use crate::facts::{is_foreign, own_frame};

/// `/w/src/shop.js:2`, the first line of what node prints for an error that nobody caught. The line of
/// code and one with `^` follow.
static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+):(\d+)$").expect("valid regex"));
/// Babel names the file and the place in its message: `/w/src/shop.js: Unexpected token (2:12)`.
static BABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\w*Error: )(.+?\.\w+): (.+ \((\d+):\d+\))$").expect("valid regex")
});

pub(super) struct Thrown {
    /// The error with its stack, and the line of code as jest marks it.
    pub text: String,
    /// The closest place in one's own code.
    pub place: Option<(String, u32)>,
}

fn is_caret(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty() && line.chars().all(|c| c == '^')
}

/// Reads the last error in `lines` that begins with such a head.
pub(super) fn uncaught(cx: &Cx, lines: &[&str]) -> Option<(usize, Thrown)> {
    let at = (0..lines.len().saturating_sub(2))
        .rev()
        .find(|&i| is_caret(lines[i + 2]) && HEAD.is_match(lines[i]))?;
    let c = HEAD.captures(lines[at])?;
    let (file, line) = (cx.path(&c[1]), c[2].parse().ok()?);
    let hint = |l: &&&str| !l.starts_with("(Use `node --trace-");
    let error: Vec<&str> = lines[at + 3..].iter().filter(hint).copied().collect();
    let mut text = error.join("\n").trim().to_string();
    if text.is_empty() {
        return None;
    }
    // `[eval]` and `evalmachine.<anonymous>` are no files.
    let is_file = !file.starts_with("node:") && !file.starts_with('[') && !file.contains('<');
    let own = is_file && !is_foreign(&file);
    let place = if own {
        text.push_str(&format!("\n> {line} | {}", lines[at + 1].trim()));
        Some((file, line))
    } else {
        if is_file {
            // Which dependency it is about.
            let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
            text = format!("{first}\nin {file}:{line}\n{rest}");
        }
        own_frame(&text).map(|(file, line)| (cx.path(&file), line))
    };
    Some((at, Thrown { text, place }))
}

/// What jest says about a file that it can't parse. The error stands below a page of advice.
pub(super) fn not_parsed(cx: &Cx, text: &str) -> Option<Thrown> {
    let text = text.trim_start();
    let text = match text.strip_prefix("Jest encountered an unexpected token") {
        Some(advice) => {
            let at = advice.find("Details:\n")?;
            advice[at + "Details:\n".len()..].trim()
        }
        None => text,
    };
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    if let Some(c) = BABEL.captures(first.trim()) {
        let file = cx.path(&c[2]);
        return Some(Thrown {
            text: format!("{}{file}: {}\n{rest}", &c[1], &c[3]),
            place: (!is_foreign(&file)).then_some((file, c[4].parse().ok()?)),
        });
    }
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.strip_prefix("    ").unwrap_or(l))
        .collect();
    uncaught(cx, &lines)
        .filter(|(at, _)| *at == 0)
        .map(|(_, thrown)| thrown)
}
