//! Biome's own output: a line with place and rule, drawn to the edge, and under it `×` with the
//! message and the code.

use std::sync::LazyLock;

use regex::Regex;

use super::text::{block, wrap_up};
use super::{Cx, Report};

/// `src\a.js:2:5 lint/suspicious/noDoubleEquals  FIXABLE  ━━━`, or `src/a.js format ━━━`.
static HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\S.*?)(?::(\d+):\d+)? ([a-z][\w/-]*)(?:\s+[A-Z]+)*\s+━{3,}$")
        .expect("valid regex")
});

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    if !log.contains("━━━") {
        return Report::default();
    }
    let lines: Vec<&str> = log.lines().collect();
    let ends =
        |l: &str| HEAD.is_match(l) || l.starts_with("Checked ") || l.contains(" ━━━") || wrap_up(l);
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let Some(c) = HEAD.captures(line) else {
            continue;
        };
        let end = (at + 1..lines.len())
            .find(|&i| ends(lines[i]))
            .unwrap_or(lines.len());
        let (text, last) = block(&lines, at + 1, end);
        let said = |mark: char| {
            text.lines()
                .find_map(|l| l.trim_start().strip_prefix(mark))
                .map(|m| m.trim().to_string())
        };
        let (list, message) = match (said('×'), said('!')) {
            (Some(m), _) => (&mut errors, m),
            (None, Some(m)) => (&mut warnings, m),
            (None, None) => continue,
        };
        list.push(cx.failure(
            Some(c[3].trim_start_matches("lint/").to_string()),
            Some(cx.path(&c[1])),
            c.get(2).and_then(|m| m.as_str().parse().ok()),
            &message,
            Some(&text),
            Some((at as u64 + 1, last)),
        ));
    }
    Report {
        // Warnings fail a run only with `--error-on-warnings`, and then there may be no error.
        only_warnings: errors.is_empty() && !warnings.is_empty(),
        failures: if errors.is_empty() { warnings } else { errors },
        ..Report::default()
    }
}
