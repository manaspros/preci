//! `ruff check --output-format json`.

use serde_json::Value;

use super::{Cx, Report, to_u32};

pub(super) fn parse(cx: &Cx, body: &[u8]) -> Option<Report> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let items = v.as_array()?;
    let failures = items
        .iter()
        .map(|d| {
            let code = d.get("code").and_then(Value::as_str).map(str::to_string);
            let file = d
                .get("filename")
                .and_then(Value::as_str)
                .map(|f| cx.path(f));
            let line = d
                .get("location")
                .and_then(|l| l.get("row"))
                .and_then(Value::as_u64)
                .and_then(to_u32);
            let message = d.get("message").and_then(Value::as_str).unwrap_or("");
            let url = d.get("url").and_then(Value::as_str);
            cx.failure(code, file, line, message, url, None)
        })
        .collect();
    Some(Report {
        failures,
        ..Report::default()
    })
}
