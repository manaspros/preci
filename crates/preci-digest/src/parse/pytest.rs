//! pytest's terminal output. The `short test summary info` block names every failing test;
//! the `FAILURES` section holds the details (assertion text, source line, location).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::{Cx, Report, TestRun};
use crate::facts::is_foreign;

static SUMMARY_LINE: LazyLock<Regex> = LazyLock::new(|| {
    // The values of a parametrized test are in the brackets, and can hold spaces and ` - `.
    Regex::new(r"^(FAILED|ERROR) ([^\[]+?(?:\[.*?\])?|\S+?)(?: - (.*))?$").expect("valid regex")
});

/// `_____ test_slugify _____` or `____ ERROR collecting tests/x.py ____`.
static SECTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^_{3,} (.+?) _{3,}$").expect("valid regex"));

/// Rule lines such as `===== short test summary info =====`.
static RULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^={3,} (.+?) ={3,}$").expect("valid regex"));

/// `tests\test_text.py:5: AssertionError`
static LOCATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\S+?\.py):(\d+): ").expect("valid regex"));

/// Where Python can't read a file: `E     File "/w/tests/test_a.py", line 2`, above its `SyntaxError`.
static UNREADABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^E\s+File "([^"<>]+)", line (\d+)$"#).expect("valid regex"));

/// `tests/a.py::test_x PASSED  [ 50%]` with `-v`, and `PASSED tests/a.py::test_x` with `-rA`.
static PASSED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\S+?\.py::.+?) PASSED(?:\s+\[ *\d+%\])?$|^PASSED (\S+?\.py::.+)$")
        .expect("valid regex")
});

static COUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\d+) (failed|passed|errors?|xfailed|xpassed)").expect("valid regex")
});

/// The test and the message of a line in the summary.
fn summary(line: &str) -> Option<(&str, Option<&str>)> {
    let rest = ["FAILED ", "ERROR "]
        .iter()
        .find_map(|w| line.strip_prefix(w))?;
    if !rest.contains('[') && !rest.starts_with(' ') && !rest.is_empty() {
        return Some(match rest.split_once(" - ") {
            Some((name, said)) => (name, Some(said)),
            None => (rest, None),
        });
    }
    let c = SUMMARY_LINE.captures(line)?;
    Some((c.get(2)?.as_str(), c.get(3).map(|m| m.as_str())))
}

fn rule(line: &str) -> Option<regex::Captures<'_>> {
    let first = line.starts_with("===");
    first.then(|| RULE.captures(line)).flatten()
}

struct Section<'a> {
    header: &'a str,
    /// 1-based, inclusive.
    first: u64,
    last: u64,
    body: Vec<&'a str>,
}

impl Section<'_> {
    /// Whether the traceback goes through the file of this node id.
    fn is_in(&self, nodeid: &str) -> bool {
        let file = nodeid.split("::").next().unwrap_or(nodeid);
        let mut places = self.body.iter().filter_map(|l| LOCATION.captures(l));
        places.any(|c| c[1].replace('\\', "/") == file)
    }
}

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    let lines: Vec<&str> = log.lines().collect();
    let sections = sections(&lines);
    let mut failures = Vec::new();

    let mut summaries = Vec::new();
    let mut in_summary = false;
    for (i, l) in lines.iter().enumerate() {
        if let Some(c) = rule(l) {
            in_summary = c[1].starts_with("short test summary");
            continue;
        }
        if in_summary && let Some((name, said)) = summary(l) {
            summaries.push((name.replace('\\', "/"), said, i as u64 + 1));
        }
    }

    if summaries.is_empty() {
        // `-q --tb=short` runs and older pytest may lack the summary block; the section headers
        // still name the tests.
        for s in &sections {
            failures.push(from_section(cx, s.header, None, None, Some(s)));
        }
    }
    let mut by_header: HashMap<&str, Vec<&Section>> = HashMap::new();
    for s in &sections {
        by_header.entry(s.header).or_default().push(s);
    }
    for (nodeid, summary_msg, at) in &summaries {
        // The header has no file, and two files can have a test of the same name.
        let names = (!by_header.is_empty()).then(|| headers(nodeid));
        let found: Vec<&Section> = names
            .iter()
            .flatten()
            .filter_map(|h| by_header.get(h.as_str()))
            .flatten()
            .copied()
            .collect();
        let named = || found.iter().copied();
        // Of two sections that don't go through the test's file, neither is for certain its own.
        let alone = named().next().filter(|_| found.len() == 1);
        let section = named().find(|s| s.is_in(nodeid)).or(alone);
        let mut failure = from_section(cx, nodeid, Some(nodeid), *summary_msg, section);
        // Without a section, the summary is all that pytest says about it.
        failure.log_lines = failure.log_lines.or(Some((*at, *at)));
        failures.push(failure);
    }

    let passed: HashSet<String> = lines
        .iter()
        .filter(|l| l.contains("PASSED"))
        .filter_map(|l| PASSED.captures(l))
        .filter_map(|c| Some(c.get(1).or(c.get(2))?.as_str().replace('\\', "/")))
        .collect();
    let run = |name: String, failed: bool| TestRun {
        failed: failed.then(|| name.clone()),
        name,
        ..TestRun::default()
    };
    let mut tests: Vec<TestRun> = passed.into_iter().map(|name| run(name, false)).collect();
    tests.extend(
        summaries
            .iter()
            .map(|(nodeid, ..)| run(nodeid.clone(), true)),
    );
    Report {
        failures,
        tests_run: tests_run(&lines),
        tests,
        ..Report::default()
    }
}

fn sections<'a>(lines: &[&'a str]) -> Vec<Section<'a>> {
    let mut out: Vec<Section<'a>> = Vec::new();
    let mut open: Option<Section<'a>> = None;
    let mut in_failures = false;
    for (i, l) in lines.iter().enumerate() {
        let n = i as u64 + 1;
        if let Some(c) = rule(l) {
            if let Some(mut s) = open.take() {
                s.last = n - 1;
                out.push(s);
            }
            in_failures = matches!(&c[1], "FAILURES" | "ERRORS");
            continue;
        }
        if !in_failures {
            continue;
        }
        if l.starts_with("___")
            && let Some(c) = SECTION.captures(l)
        {
            if let Some(mut s) = open.take() {
                s.last = n - 1;
                out.push(s);
            }
            open = Some(Section {
                header: c.get(1).map_or("", |m| m.as_str()),
                first: n,
                last: n,
                body: Vec::new(),
            });
        } else if let Some(s) = open.as_mut() {
            s.body.push(l);
            s.last = n;
        }
    }
    if let Some(s) = open.take() {
        out.push(s);
    }
    out
}

/// The section headers (`test_slugify`, `TestSlug.test_a`, `ERROR collecting x.py`) that this node
/// id (`tests/test_text.py::TestSlug::test_a`) can have.
fn headers(nodeid: &str) -> [String; 4] {
    let tail = nodeid.split_once("::").map_or(nodeid, |(_, t)| t);
    [
        tail.replace("::", "."),
        format!("ERROR collecting {nodeid}"),
        format!("ERROR at setup of {tail}"),
        format!("ERROR at teardown of {tail}"),
    ]
}

/// What pytest says in its `E ` lines: the first, or for a file that Python can't read the last, which
/// names the error below the piece of code.
pub(super) fn explained<'a>(body: &[&'a str]) -> Option<&'a str> {
    let said = |l: &&'a str| {
        let said = l.strip_prefix('E').filter(|rest| rest.starts_with(' '))?;
        Some(said.trim()).filter(|t| !t.is_empty())
    };
    let first = body.iter().position(|l| said(l).is_some())?;
    if UNREADABLE.is_match(body[first]) {
        return body.iter().rev().find_map(said);
    }
    said(&body[first])
}

/// The place in one's own code closest to the error. Python's and pytest's own come only when there is
/// no other.
pub(super) fn own_place(cx: &Cx, body: &[&str]) -> Option<(String, u32)> {
    let places = |re: &Regex| -> Vec<(String, u32)> {
        let found = body.iter().rev().filter_map(|l| re.captures(l));
        found
            .filter_map(|c| Some((c[1].to_string(), c[2].parse().ok()?)))
            .collect()
    };
    let (unreadable, passed) = (places(&UNREADABLE), places(&LOCATION));
    let mut all = unreadable.iter().chain(&passed);
    let own = all.find(|(file, _)| !is_foreign(file));
    let (file, line) = own.or(passed.first())?;
    Some((cx.path(file), *line))
}

fn from_section(
    cx: &Cx,
    test_id: &str,
    nodeid: Option<&str>,
    summary_msg: Option<&str>,
    section: Option<&Section<'_>>,
) -> preci_core::report::Failure {
    let node_file = nodeid.map(|n| n.split("::").next().unwrap_or(n).to_string());

    let mut file = node_file;
    let mut line = None;
    let mut message = summary_msg.unwrap_or("").to_string();
    let mut detail = String::new();
    let mut log_lines = None;

    if let Some(s) = section {
        log_lines = Some((s.first, s.last));
        detail = s.body.join("\n");
        // The `E ` lines carry pytest's own explanation, untruncated (the summary line cuts long
        // assertion text with `...`).
        if let Some(e) = explained(&s.body) {
            message = e.to_string();
        }
        if let Some((at, n)) = own_place(cx, &s.body) {
            file = Some(at);
            line = Some(n);
        }
    }
    if message.trim().is_empty() {
        message = "test failed".to_string();
    }
    cx.failure(
        Some(test_id.to_string()),
        file,
        line,
        &message,
        Some(&detail)
            .filter(|d| !d.trim().is_empty())
            .map(String::as_str),
        log_lines,
    )
}

/// Total from the closing `1 failed, 1 passed in 1.77s` line.
fn tests_run(lines: &[&str]) -> Option<u32> {
    let last = lines.iter().rev().find(|l| {
        let t = l.trim_matches(|c: char| c == '=' || c.is_whitespace());
        t.contains(" in ") && COUNT.is_match(t)
    })?;
    Some(
        COUNT
            .captures_iter(last)
            .filter_map(|c| c[1].parse::<u32>().ok())
            .sum(),
    )
}
