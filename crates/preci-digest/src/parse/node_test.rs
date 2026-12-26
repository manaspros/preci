//! `node --test`: TAP, which older versions write to a file or pipe, and the `spec` form with its
//! list of `failing tests` at the end.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use super::text::{block, wrap_up};
use super::thrown::{Thrown, uncaught};
use super::{Cx, Report, TestRun, to_u32};
use crate::facts::own_frame;

static NOT_OK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( *)not ok \d+ - (.*)$").expect("valid regex"));
static OK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( *)ok \d+ - (.*)$").expect("valid regex"));
/// `✔ adds (0.5ms)` and `▶ shop` in the `spec` form.
static SPEC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( *)([✔▶]) (.*?)(?: \([\d.]+ms\))?$").expect("valid regex"));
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
/// The result of any test or file, in both forms.
static RESULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ *(?:(?:not )?ok \d+ - |[✔✖▶﹣] |# Subtest: )").expect("valid regex")
});
/// The last line of a process that an error ended.
static LAST_WORDS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Node\.js v\d+\.\d+\.\d").expect("valid regex"));
static SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.[cm]?[jt]sx?$").expect("valid regex"));
static TOOK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" \([\d.]+ms\)$").expect("valid regex"));

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    if ![
        "TAP version ",
        "✖ failing tests:",
        "# pass ",
        "# fail ",
        "ℹ pass ",
        "ℹ fail ",
    ]
    .iter()
    .any(|w| log.contains(w))
    {
        return Report::default();
    }
    let lines: Vec<&str> = log.lines().collect();
    let counts = lines.iter().filter_map(|l| COUNT.captures(l));
    let counts: Vec<u32> = counts.filter_map(|c| c[1].parse().ok()).collect();
    let empty = lines.iter().filter(|l| EMPTY_FILE.is_match(l)).count();
    if counts.is_empty() && !log.contains("TAP version ") && !log.contains("✖ failing tests:") {
        return Report::default();
    }
    let mut tests = Vec::new();
    let mut failures = tap(cx, &lines, &mut tests);
    failures.extend(spec(cx, &lines));
    tests.extend(spec_passed(&lines));
    tests.extend(failures.iter().filter_map(|f| {
        let id = f.test_id.clone()?;
        Some(TestRun {
            name: id.clone(),
            failed: Some(id),
            ..TestRun::default()
        })
    }));
    Report {
        failures,
        tests_run: (!counts.is_empty()).then(|| {
            let all: u32 = counts.iter().sum();
            all.saturating_sub(u32::try_from(empty).unwrap_or(u32::MAX))
        }),
        tests,
        ..Report::default()
    }
}

/// Tests by their own name, as [`spec`] has it for those that failed. A suite ends with the line of a
/// test that passed.
fn spec_passed(lines: &[&str]) -> Vec<TestRun> {
    let mut tests = Vec::new();
    let mut suites: Vec<(usize, &str)> = Vec::new();
    for line in lines.iter().take_while(|l| **l != "✖ failing tests:") {
        let Some(c) = SPEC.captures(line) else {
            continue;
        };
        let (depth, name) = (c[1].len(), c.get(3).map_or("", |m| m.as_str()));
        if &c[2] == "▶" {
            suites.retain(|(d, _)| *d < depth);
            suites.push((depth, name));
        } else if suites.last() == Some(&(depth, name)) {
            suites.pop();
        } else {
            suites.retain(|(d, _)| *d < depth);
            tests.push(TestRun {
                name: name.to_string(),
                ..TestRun::default()
            });
        }
    }
    tests
}

/// What node says about an error that came after the test which started it: a comment, and nothing
/// under the result of the file.
static LATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^(?:Error|Warning): Test "(.*)" at (.+):(\d+):\d+ generated asynchronous activity after the test ended\. This activity created the error "(.*)" and would have"#,
    )
    .expect("valid regex")
});

/// The first such error of `file`, as [`whole_file`] takes it.
fn late(cx: &Cx, lines: &[&str], file: &str) -> Option<(usize, Thrown)> {
    lines.iter().enumerate().find_map(|(at, line)| {
        // A comment in TAP, a note in the `spec` form.
        let said = comment(line).or_else(|| line.strip_prefix("ℹ ").map(Cow::Borrowed))?;
        let c = LATE.captures(&said)?;
        let own = cx.path(&c[2]);
        (own == file).then(|| {
            let text = format!("{}, after the test \"{}\" ended", &c[4], &c[1]);
            let place = c[3].parse().ok().map(|line| (own, line));
            (at, Thrown { text, place })
        })
    })
}

/// All that node says about a file that fails as a whole. Why, stands in what the file printed.
const WHOLE_FILE: &str = "test failed";

/// The error that ended the process of a file, by the line of the file's result. Node puts what a file
/// prints between the result before it and its own. An error that ends a process is the last thing
/// there with node's version under it. Without that line nobody knows whose the output is: a test
/// before it can print something at its end.
fn ended_by(
    cx: &Cx,
    lines: &[&str],
    result: usize,
    said: fn(&str) -> Option<Cow<'_, str>>,
) -> Option<(usize, Thrown)> {
    let mut printed: Vec<(usize, Cow<'_, str>)> = Vec::new();
    for at in (0..result).rev() {
        if RESULT.is_match(lines[at]) {
            break;
        }
        let Some(line) = said(lines[at]) else { break };
        // What follows the last words can't be the error.
        if !printed.is_empty() || LAST_WORDS.is_match(&line) {
            printed.push((at, line));
        }
    }
    printed.reverse();
    // Without the last words themselves.
    printed.pop()?;
    let text: Vec<&str> = printed.iter().map(|(_, l)| &**l).collect();
    let (at, thrown) = uncaught(cx, &text)?;
    Some((printed[at].0, thrown))
}

/// What a file printed, as TAP has it: a comment, with `\\` and `\#` for the two characters.
fn comment(line: &str) -> Option<Cow<'_, str>> {
    let line = line.strip_prefix('#')?;
    Some(unescaped(line.strip_prefix(' ').unwrap_or(line)))
}

fn unescaped(text: &str) -> Cow<'_, str> {
    if !text.contains('\\') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.next_if(|next| c == '\\' && matches!(next, '\\' | '#')) {
            Some(next) => out.push(next),
            None => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// The failure of a file as a whole, whose result is at `lines[result]`.
fn whole_file(
    cx: &Cx,
    name: &str,
    error: Option<(usize, Thrown)>,
    last: u64,
    otherwise: u64,
) -> preci_core::report::Failure {
    let file = cx.path(name);
    let (from, text, place) = match error {
        Some((at, thrown)) => (at as u64 + 1, thrown.text, thrown.place),
        None => (otherwise, WHOLE_FILE.to_string(), None),
    };
    // Node says line 1 for every such file, which is no place.
    let (at, line) = place.map_or_else(|| (file.clone(), None), |(at, line)| (at, Some(line)));
    cx.failure(Some(file), Some(at), line, &text, None, Some((from, last)))
}

fn tap(cx: &Cx, lines: &[&str], tests: &mut Vec<TestRun>) -> Vec<preci_core::report::Failure> {
    let mut found = Vec::new();
    // The open suites and tests, each with its indentation.
    let mut open: Vec<(usize, &str)> = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        // Most lines are none of these.
        if !line.trim_start().starts_with(['#', 'o', 'n']) {
            continue;
        }
        if let Some(c) = SUBTEST.captures(line) {
            let depth = c[1].len();
            open.retain(|(d, _)| *d < depth);
            open.push((depth, c.get(2).map_or("", |m| m.as_str())));
            continue;
        }
        let own = |c: &regex::Captures<'_>| c[1].len();
        if let Some(c) = OK.captures(line) {
            let about = lines[at + 1..].iter().take(6).map(|l| l.trim());
            let is_suite = about
                .take_while(|l| *l != "...")
                .any(|l| l == "type: 'suite'");
            if !is_suite && !c[2].contains(" # TODO") && !c[2].contains(" # SKIP") {
                let above = open
                    .iter()
                    .filter(|(d, _)| *d < own(&c))
                    .map(|(_, name)| *name);
                let name: Vec<&str> = above.chain(c.get(2).map(|m| m.as_str())).collect();
                tests.push(TestRun {
                    name: name.join(" › "),
                    ..TestRun::default()
                });
            }
            continue;
        }
        let Some(c) = NOT_OK.captures(line) else {
            continue;
        };
        let depth = own(&c);
        // `# TODO` and `# SKIP` don't fail the run.
        if c[2].contains(" # TODO") || c[2].contains(" # SKIP") {
            continue;
        }
        if lines.get(at + 1).is_none_or(|l| l.trim() != "---") {
            continue;
        }
        let close = format!("{}...", " ".repeat(depth + 2));
        // The next result, should the end be missing.
        let next = |l: &str| {
            l.trim_start().starts_with("# Subtest: ") && l.len() - l.trim_start().len() <= depth
                || NOT_OK
                    .captures(l)
                    .or_else(|| OK.captures(l))
                    .is_some_and(|c| c[1].len() <= depth)
        };
        let end = (at + 2..lines.len())
            .find(|&i| lines[i] == close || next(lines[i]))
            .unwrap_or(lines.len());
        let yaml = Yaml::read(&lines[at + 2..end], depth + 2);
        // A suite fails because of a test in it, which has its own entry.
        if yaml.get("failureType") == Some("subtestsFailed") {
            continue;
        }
        let own = c.get(2).map_or("", |m| m.as_str());
        // Only a file has the exit code of a process.
        if yaml.get("exitCode").is_some() && yaml.get("error") == Some(WHOLE_FILE) {
            // The line with the file's name stands between the two.
            let named = at.checked_sub(1).filter(|&i| SUBTEST.is_match(lines[i]));
            let error = ended_by(cx, lines, named.unwrap_or(at), comment)
                .or_else(|| late(cx, lines, &cx.path(&unescaped(own))));
            let (first, last) = (at as u64 + 1, end as u64 + 1);
            found.push(whole_file(cx, &unescaped(own), error, last, first));
            continue;
        }
        let mut names: Vec<&str> = open
            .iter()
            .filter(|(d, _)| *d < depth)
            .map(|(_, name)| *name)
            .collect();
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
    let mut tests: Vec<usize> = (start..end)
        .filter(|&i| TEST_AT.is_match(lines[i]))
        .collect();
    // In node 18.18 the list has only the names.
    let has_places = !tests.is_empty();
    if !has_places {
        tests = (start + 1..end)
            .filter(|&i| lines[i].starts_with("✖ "))
            .collect();
    }
    let mut results: HashMap<&str, usize> = HashMap::new();
    for (i, line) in lines[..start].iter().enumerate() {
        if line.starts_with("✖ ") {
            results.entry(line).or_insert(i);
        }
    }
    let mut found = Vec::new();
    for (n, &at) in tests.iter().enumerate() {
        let stop = tests.get(n + 1).copied().unwrap_or(end);
        let title = at + usize::from(has_places);
        let named = lines.get(title).and_then(|l| l.strip_prefix("✖ "));
        let named = named.map(|n| TOOK.replace(n, ""));
        let (text, last) = block(lines, title + 1, stop);
        if let Some(name) = &named
            && SCRIPT.is_match(name)
            && text.trim().trim_matches('\'') == WHOLE_FILE
        {
            let result = results.get(lines[title]).copied();
            let error = result.and_then(|r| {
                ended_by(cx, lines, r, |line| Some(Cow::Borrowed(line))).map(|e| (r, e))
            });
            let (to, error) = error.map_or((last, None), |(r, e)| (r as u64 + 1, Some(e)));
            // Said far above the list at the end, so the lines stay those of the list.
            let error = error.or_else(|| {
                let (_, thrown) = late(cx, lines, &cx.path(name))?;
                Some((at, thrown))
            });
            found.push(whole_file(cx, name, error, to, at as u64 + 1));
            continue;
        }
        let place = own_frame(&text).or_else(|| {
            let c = TEST_AT.captures(lines[at])?;
            Some((c[1].to_string(), c[2].parse::<u64>().ok().and_then(to_u32)?))
        });
        found.push(cx.failure(
            named.map(Cow::into_owned),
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
