//! `node --test`: TAP, which older versions write to a file or pipe, and the `spec` form with its
//! list of `failing tests` at the end.

use std::sync::LazyLock;

use regex::Regex;

use super::text::{block, wrap_up};
use super::{Cx, Report, to_u32};
use crate::facts::own_frame;

static NOT_OK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( *)not ok \d+ - (.*)$").expect("valid regex"));
static SUBTEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( *)# Subtest: (.*)$").expect("valid regex"));
/// One line of the YAML under a result: `location: 'a.js:48:2'`.
static KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( *)([a-zA-Z_]+): (.*)$").expect("valid regex"));
static COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:#|ℹ) (?:pass|fail) (\d+)$").expect("valid regex"));
/// A file in which no test ran, because of `--test-name-pattern` for example. Node counts it as a
/// test that passed.
static EMPTY_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:ok \d+ - |✔ )\S.*\.[cm]?[jt]sx?(?: \([\d.]+ms\))?$").expect("valid regex")
});
static TEST_AT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^test at (.+):(\d+):\d+$").expect("valid regex"));
static TOOK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" \([\d.]+ms\)$").expect("valid regex"));

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    let lines: Vec<&str> = log.lines().collect();
    let counts = lines.iter().filter_map(|l| COUNT.captures(l));
    let counts: Vec<u32> = counts.filter_map(|c| c[1].parse().ok()).collect();
    let empty = lines.iter().filter(|l| EMPTY_FILE.is_match(l)).count();
    let mut failures = tap(cx, &lines);
    failures.extend(spec(cx, &lines));
    Report {
        failures,
        tests_run: (!counts.is_empty()).then(|| {
            let all: u32 = counts.iter().sum();
            all.saturating_sub(u32::try_from(empty).unwrap_or(u32::MAX))
        }),
    }
}

fn tap(cx: &Cx, lines: &[&str]) -> Vec<preci_core::report::Failure> {
    let mut found = Vec::new();
    // The open suites and tests, each with its indentation.
    let mut open: Vec<(usize, &str)> = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        if let Some(c) = SUBTEST.captures(line) {
            let depth = c[1].len();
            open.retain(|(d, _)| *d < depth);
            open.push((depth, c.get(2).map_or("", |m| m.as_str())));
            continue;
        }
        let Some(c) = NOT_OK.captures(line) else {
            continue;
        };
        let depth = c[1].len();
        // `# TODO` and `# SKIP` don't fail the run.
        if c[2].contains(" # TODO") || c[2].contains(" # SKIP") {
            continue;
        }
        if lines.get(at + 1).is_none_or(|l| l.trim() != "---") {
            continue;
        }
        let close = format!("{}...", " ".repeat(depth + 2));
        let end = (at + 2..lines.len())
            .find(|&i| lines[i] == close)
            .unwrap_or(lines.len());
        let yaml = Yaml::read(&lines[at + 2..end], depth + 2);
        // A suite fails because of a test in it, which has its own entry.
        if yaml.get("failureType") == Some("subtestsFailed") {
            continue;
        }
        let mut names: Vec<&str> = open
            .iter()
            .filter(|(d, _)| *d < depth)
            .map(|(_, name)| *name)
            .collect();
        let own = c.get(2).map_or("", |m| m.as_str());
        names.push(own);
        let error = yaml.get("error").unwrap_or("test failed");
        let kind = yaml.get("name").filter(|n| !error.contains(n));
        let mut text = kind.map_or_else(|| error.to_string(), |k| format!("{k}: {error}"));
        for (key, label) in [("expected", "expected"), ("actual", "received")] {
            if let Some(value) = yaml.get(key).filter(|v| !v.trim().is_empty()) {
                text.push_str(&format!("\n{label}: {value}"));
            }
        }
        if let Some(stack) = yaml.get("stack") {
            for frame in stack.lines() {
                text.push_str(&format!("\n    at {}", frame.trim()));
            }
        }
        let place = own_frame(&text).or_else(|| {
            let (file, line) = yaml.get("location")?.rsplit_once(':')?.0.rsplit_once(':')?;
            Some((file.to_string(), line.parse().ok()?))
        });
        found.push(cx.failure(
            Some(names.join(" › ")),
            place.as_ref().map(|(file, _)| cx.path(file)),
            place.map(|(_, line)| line),
            &text,
            None,
            Some((at as u64 + 1, end as u64 + 1)),
        ));
    }
    found
}

fn spec(cx: &Cx, lines: &[&str]) -> Vec<preci_core::report::Failure> {
    let Some(start) = lines.iter().position(|l| *l == "✖ failing tests:") else {
        return Vec::new();
    };
    let end = (start..lines.len())
        .find(|&i| wrap_up(lines[i]))
        .unwrap_or(lines.len());
    let tests: Vec<usize> = (start..end)
        .filter(|&i| TEST_AT.is_match(lines[i]))
        .collect();
    let mut found = Vec::new();
    for (n, &at) in tests.iter().enumerate() {
        let stop = tests.get(n + 1).copied().unwrap_or(end);
        let c = TEST_AT.captures(lines[at]).expect("matched above");
        let named = lines.get(at + 1).and_then(|l| l.strip_prefix("✖ "));
        let (text, last) = block(lines, at + 2, stop);
        let place = own_frame(&text)
            .or_else(|| Some((c[1].to_string(), c[2].parse::<u64>().ok().and_then(to_u32)?)));
        found.push(cx.failure(
            named.map(|n| TOOK.replace(n, "").into_owned()),
            place.as_ref().map(|(file, _)| cx.path(file)),
            place.map(|(_, line)| line),
            &text,
            None,
            Some((at as u64 + 1, last)),
        ));
    }
    found
}

/// The keys of the YAML that node writes under a result: one line, or a `|-` block.
struct Yaml(Vec<(String, String)>);

impl Yaml {
    fn read(lines: &[&str], depth: usize) -> Yaml {
        let mut keys: Vec<(String, String)> = Vec::new();
        let mut in_block = false;
        for line in lines {
            if let Some(c) = KEY.captures(line).filter(|c| c[1].len() == depth) {
                in_block = matches!(&c[3], "|-" | "|");
                let value = if in_block {
                    String::new()
                } else {
                    scalar(&c[3])
                };
                keys.push((c[2].to_string(), value));
            } else if in_block && let Some((_, value)) = keys.last_mut() {
                if !value.is_empty() {
                    value.push('\n');
                }
                value.push_str(line.get(depth + 2..).unwrap_or(""));
            }
        }
        Yaml(keys)
    }

    fn get(&self, key: &str) -> Option<&str> {
        let found = self.0.iter().find(|(k, _)| k == key);
        found.map(|(_, v)| v.as_str())
    }
}

fn scalar(raw: &str) -> String {
    let inner = ['\'', '"']
        .iter()
        .find_map(|q| raw.strip_prefix(*q)?.strip_suffix(*q));
    inner.map_or_else(
        || raw.to_string(),
        |s| {
            s.replace("\\\\", "\\")
                .replace("\\\"", "\"")
                .replace("\\'", "'")
        },
    )
}
