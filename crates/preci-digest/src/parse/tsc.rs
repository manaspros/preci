//! `tsc` plain (non-`--pretty`) output: `file(line,col): error TS1234: message`, with indented
//! continuation lines for chained diagnostics.

use std::sync::LazyLock;

use regex::Regex;

use super::{Cx, Report};

static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?)\((\d+),\d+\): error (TS\d+): (.*)$").expect("valid regex")
});

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    if !log.contains("): error TS") {
        return Report::default();
    }
    let mut failures = Vec::new();
    // (code, file, line, message, detail lines, first log line, last log line)
    let mut open: Option<Open> = None;

    for (i, line) in log.lines().enumerate() {
        let n = i as u64 + 1;
        if let Some(c) = DIAGNOSTIC.captures(line) {
            if let Some(o) = open.take() {
                failures.push(o.finish(cx));
            }
            open = Some(Open {
                code: c[3].to_string(),
                file: cx.path(&c[1]),
                line: c[2].parse().ok(),
                message: c[4].to_string(),
                detail: Vec::new(),
                first: n,
                last: n,
            });
        } else if line.starts_with(' ')
            && !line.trim().is_empty()
            && let Some(o) = open.as_mut()
        {
            o.detail.push(line.trim_end().to_string());
            o.last = n;
        } else if let Some(o) = open.take() {
            failures.push(o.finish(cx));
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
    code: String,
    file: String,
    line: Option<u32>,
    message: String,
    detail: Vec<String>,
    first: u64,
    last: u64,
}

impl Open {
    fn finish(self, cx: &Cx) -> preci_core::report::Failure {
        let detail = self.detail.join("\n");
        cx.failure(
            Some(self.code),
            Some(self.file),
            self.line,
            &self.message,
            Some(&detail).filter(|d| !d.is_empty()).map(String::as_str),
            Some((self.first, self.last)),
        )
    }
}
