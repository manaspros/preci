//! Linters that print one line for each finding: ESLint's own form (the file on a line above),
//! oxlint, and ruff and flake8.

use std::sync::LazyLock;

use regex::Regex;

use super::{Cx, Report};

/// `  2:7  error  'unused' is assigned a value but never used  no-unused-vars`.
static ESLINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+(\d+):\d+\s+(error|warning)\s+(.+?)(?:\s{2,}(\S+))?$").expect("valid regex")
});
static ESLINT_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\S.*\.\w+$").expect("valid regex"));
/// `src/a.js:2:11: warning eslint(no-debugger): message help: what to do`.
static OXLINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\S.*?):(\d+):\d+: (error|warning) ([\w@/-]+\([\w@/-]+\)): (.*)$")
        .expect("valid regex")
});
/// `a.py:1:8: F401 [*] message`.
static RUFF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\S.*?\.pyi?):(\d+):\d+: ([A-Z]+\d+) (?:\[\*\] )?(.*)$").expect("valid regex")
});

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    if !["error", "warning", ".py"].iter().any(|w| log.contains(w)) {
        return Report::default();
    }
    let mut file: Option<&str> = None;
    for (i, line) in log.lines().enumerate() {
        let at = Some((i as u64 + 1, i as u64 + 1));
        let mut add = |level: &str, rule: Option<&str>, file: &str, number: &str, said: &str| {
            let list = if level == "error" {
                &mut errors
            } else {
                &mut warnings
            };
            list.push(cx.failure(
                rule.map(str::to_string),
                Some(cx.path(file)),
                number.parse().ok(),
                said,
                None,
                at,
            ));
        };
        // Most lines are none of these.
        let level = line.contains("error") || line.contains("warning");
        if level && let Some(c) = OXLINT.captures(line) {
            add(&c[3], Some(&c[4]), &c[1], &c[2], &c[5]);
        } else if line.contains(".py")
            && let Some(c) = RUFF.captures(line)
        {
            add("error", Some(&c[3]), &c[1], &c[2], &c[4]);
        } else if level
            && let Some(name) = file
            && let Some(c) = ESLINT.captures(line)
        {
            add(&c[2], c.get(4).map(|m| m.as_str()), name, &c[1], &c[3]);
        } else {
            file = ESLINT_FILE.is_match(line).then_some(line);
        }
    }
    Report {
        // Only with a flag do warnings fail a run, and then there may be no error.
        only_warnings: errors.is_empty() && !warnings.is_empty(),
        failures: if errors.is_empty() { warnings } else { errors },
        ..Report::default()
    }
}
