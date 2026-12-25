//! ESLint's `--format json`. Only errors (severity 2) fail a lint run; warnings are ignored.

use serde_json::Value;

use super::{Cx, Report, to_u32};

pub(super) fn parse(cx: &Cx, body: &[u8]) -> Option<Report> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let files = v.as_array()?;
    let mut failures = Vec::new();
    for f in files {
        let path = f.get("filePath").and_then(Value::as_str).unwrap_or("");
        let file = cx.path(path);
        let Some(messages) = f.get("messages").and_then(Value::as_array) else {
            continue;
        };
        for m in messages {
            if m.get("severity").and_then(Value::as_u64) != Some(2) {
                continue;
            }
            let rule = m.get("ruleId").and_then(Value::as_str).map(str::to_string);
            let line = m.get("line").and_then(Value::as_u64).and_then(to_u32);
            let text = m.get("message").and_then(Value::as_str).unwrap_or("");
            failures.push(cx.failure(rule, Some(file.clone()), line, text, None, None));
        }
    }
    Some(Report {
        failures,
        ..Report::default()
    })
}
