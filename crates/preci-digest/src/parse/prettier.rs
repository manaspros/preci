//! `prettier --check`: one `[warn]` line for each file, and `[error]` for one it can't read.

use std::sync::LazyLock;

use regex::Regex;

use super::{Cx, Report};

static ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[error\] (\S.*?): (\w*Error: .*?)(?: \((\d+):\d+\))?$").expect("valid regex")
});

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    if !log.contains("[error] ") && !log.contains("[warn] ") {
        return Report::default();
    }
    let mut failures = Vec::new();
    let mut checking = false;
    for (i, line) in log.lines().enumerate() {
        let at = Some((i as u64 + 1, i as u64 + 1));
        checking |= line == "Checking formatting...";
        if let Some(c) = ERROR.captures(line) {
            let number = c.get(3).and_then(|m| m.as_str().parse().ok());
            failures.push(cx.failure(None, Some(cx.path(&c[1])), number, &c[2], None, at));
        } else if checking
            && let Some(file) = line.strip_prefix("[warn] ")
            && !file.starts_with("Code style issues")
        {
            let rule = Some("not formatted".to_string());
            let file = Some(cx.path(file));
            failures.push(cx.failure(rule, file, None, "", None, at));
        }
    }
    Report {
        failures,
        ..Report::default()
    }
}
