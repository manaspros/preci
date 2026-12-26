//! The errors that vitest counts and that fail no test: a worker that doesn't start, a rejection
//! that nobody caught. Its JUnit report has none of them before version 5, so they are read from
//! what vitest printed.

use std::sync::LazyLock;

use preci_core::report::Failure;
use regex::Regex;

use super::Cx;
use crate::facts::own_frame;

/// The suite in which vitest 5 puts them in its JUnit report.
pub(super) const SUITE: &str = "vitest unhandled errors";

/// The line above each error. The one above them all says `Unhandled Errors`.
static HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^⎯+ (Unhandled Error|Unhandled [A-Za-z ]*Rejection|Uncaught Exception) ⎯+$")
        .expect("valid regex")
});
static ORIGIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^This error originated in "(.+)" test file\."#).expect("valid regex")
});
/// vitest 4 and later name the files whose worker did not start.
static FILES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.*\bfor test files) (.+?)\.?$").expect("valid regex"));

/// At most this many test files are named for one error.
const NAMED: usize = 3;

struct Seen {
    message: String,
    cause: Option<String>,
    place: Option<(String, u32)>,
    files: Vec<String>,
    times: usize,
    log_lines: (u64, u64),
}

/// One failure for each error, however many times or test files it is there for.
pub(super) fn unhandled(cx: &Cx, log: &str) -> Vec<Failure> {
    let lines: Vec<&str> = log.lines().collect();
    // A test can print the words of a head. vitest's own count of its errors can't be mistaken.
    let counted = |l: &&str| l.starts_with("Vitest caught ") && l.contains(" unhandled error");
    if !lines.iter().any(counted) {
        return Vec::new();
    }
    let mut seen: Vec<Seen> = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let Some(head) = HEAD.captures(line.trim()) else {
            continue;
        };
        let block: Vec<&str> = lines[at + 1..]
            .iter()
            .take_while(|l| !l.starts_with('⎯'))
            .copied()
            .collect();
        let Some(error) = block.iter().map(|l| l.trim()).find(|l| !l.is_empty()) else {
            continue;
        };
        let mut files = Vec::new();
        let error = match FILES.captures(error) {
            Some(c) => {
                files.extend(c[2].split(", ").map(|f| cx.path(f)));
                c[1].to_string()
            }
            None => error.to_string(),
        };
        let error = error.strip_prefix("Error: ").unwrap_or(&error);
        let message = format!("{}: {error}", &head[1]);
        files.extend(
            block
                .iter()
                .find_map(|l| ORIGIN.captures(l))
                .map(|c| cx.path(&c[1])),
        );
        let cause = block
            .iter()
            .find(|l| l.starts_with("Caused by: "))
            .map(|l| l.trim_end().to_string());
        let place = own_frame(&block.join("\n")).map(|(file, line)| (cx.path(&file), line));
        let used = block
            .iter()
            .rposition(|l| !l.trim().is_empty())
            .map_or(0, |last| last + 1);
        let log_lines = (at as u64 + 1, (at + 1 + used) as u64);
        match seen
            .iter_mut()
            .find(|s| s.message == message && s.cause == cause)
        {
            Some(s) => {
                s.times += 1;
                // The last lines, so that none of the others looks like one more error.
                s.log_lines = log_lines;
                for file in files {
                    if !s.files.contains(&file) {
                        s.files.push(file);
                    }
                }
            }
            None => seen.push(Seen {
                message,
                cause,
                place,
                files,
                times: 1,
                log_lines,
            }),
        }
    }
    seen.into_iter().map(|s| failure(cx, s)).collect()
}

fn failure(cx: &Cx, s: Seen) -> Failure {
    let mut detail: Vec<String> = s.cause.into_iter().collect();
    if s.files.len() > 1 {
        let more = if s.files.len() > NAMED { ", …" } else { "" };
        let named = s.files[..s.files.len().min(NAMED)].join(", ");
        detail.push(format!("{} test files: {named}{more}", s.files.len()));
    } else if s.times > 1 {
        detail.push(format!("{} times", s.times));
    }
    let (file, line) = match s.place {
        Some((file, line)) => (Some(file), Some(line)),
        None => (s.files.into_iter().next(), None),
    };
    let detail = detail.join("\n");
    cx.failure(
        None,
        file,
        line,
        &s.message,
        Some(&detail).filter(|d| !d.is_empty()).map(String::as_str),
        Some(s.log_lines),
    )
}
