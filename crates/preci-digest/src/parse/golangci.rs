//! golangci-lint's default text output: `file:line:col: message (linter)`, followed by the
//! offending source line and a caret marker.

use std::sync::LazyLock;

use regex::Regex;

use super::{Cx, Report};

static FINDING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?\.go):(\d+):(?:\d+:)? (.*) \(([\w.-]+)\)$").expect("valid regex")
});

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    if !log.contains(".go:") {
        return Report::default();
    }
    let mut failures = Vec::new();
    let mut open: Option<Open> = None;

    for (i, line) in log.lines().enumerate() {
        let n = i as u64 + 1;
        if let Some(c) = FINDING.captures(line) {
            if let Some(o) = open.take() {
                failures.push(o.finish(cx));
            }
            open = Some(Open {
                linter: c[4].to_string(),
                file: cx.path(&c[1]),
                line: c[2].parse().ok(),
                message: c[3].to_string(),
                context: Vec::new(),
                first: n,
                last: n,
            });
        } else if (line.starts_with('\t') || line.starts_with(' '))
            && !line.trim().is_empty()
            && let Some(o) = open.as_mut()
        {
            o.context.push(line.trim_end().to_string());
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
    linter: String,
    file: String,
    line: Option<u32>,
    message: String,
    context: Vec<String>,
    first: u64,
    last: u64,
}

impl Open {
    fn finish(self, cx: &Cx) -> preci_core::report::Failure {
        let detail = self.context.join("\n");
        cx.failure(
            Some(self.linter),
            Some(self.file),
            self.line,
            &self.message,
            Some(&detail).filter(|d| !d.is_empty()).map(String::as_str),
            Some((self.first, self.last)),
        )
    }
}
