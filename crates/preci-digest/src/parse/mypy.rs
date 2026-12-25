//! mypy's default output: `file:line: error: message  [code]`, optionally with a column and
//! followed by `note:` lines that belong to the error above them.

use std::sync::LazyLock;

use regex::Regex;

use super::{Cx, Report};

static LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?):(\d+):(?:\d+:)? (error|note|warning): (.*)$").expect("valid regex")
});

static CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.*?)\s+\[([\w-]+)\]$").expect("valid regex"));

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    if !log.contains(": error: ") {
        return Report::default();
    }
    let mut failures = Vec::new();
    let mut open: Option<Open> = None;

    for (i, line) in log.lines().enumerate() {
        let n = i as u64 + 1;
        match LINE.captures(line) {
            Some(c) if &c[3] == "error" => {
                if let Some(o) = open.take() {
                    failures.push(o.finish(cx));
                }
                let text = c[4].to_string();
                let (message, code) = match CODE.captures(&text) {
                    Some(cc) => (cc[1].to_string(), Some(cc[2].to_string())),
                    None => (text, None),
                };
                open = Some(Open {
                    code,
                    file: cx.path(&c[1]),
                    line: c[2].parse().ok(),
                    message,
                    notes: Vec::new(),
                    first: n,
                    last: n,
                });
            }
            Some(c) if &c[3] == "note" => {
                if let Some(o) = open.as_mut()
                    && cx.path(&c[1]) == o.file
                {
                    o.notes.push(c[4].to_string());
                    o.last = n;
                }
            }
            _ => {
                if let Some(o) = open.take() {
                    failures.push(o.finish(cx));
                }
            }
        }
    }
    if let Some(o) = open.take() {
        failures.push(o.finish(cx));
    }
    Report {
        failures,
        ..Report::default()
    }
}

struct Open {
    code: Option<String>,
    file: String,
    line: Option<u32>,
    message: String,
    notes: Vec<String>,
    first: u64,
    last: u64,
}

impl Open {
    fn finish(self, cx: &Cx) -> preci_core::report::Failure {
        let detail = self.notes.join("\n");
        cx.failure(
            self.code,
            Some(self.file),
            self.line,
            &self.message,
            Some(&detail).filter(|d| !d.is_empty()).map(String::as_str),
            Some((self.first, self.last)),
        )
    }
}
