//! SARIF 2.1.0, as written by eslint's SARIF formatter, `ruff --output-format sarif`, semgrep,
//! and most other static analysers. Only `error`-level results are failures.

use serde_json::Value;

use super::{Cx, Report, to_u32};

pub(super) fn parse(cx: &Cx, body: &[u8]) -> Option<Report> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let runs = v.get("runs")?.as_array()?;
    let mut failures = Vec::new();
    for run in runs {
        let Some(results) = run.get("results").and_then(Value::as_array) else {
            continue;
        };
        for r in results {
            if r.get("level").and_then(Value::as_str) != Some("error") {
                continue;
            }
            let rule = r.get("ruleId").and_then(Value::as_str).map(str::to_string);
            let text = r
                .get("message")
                .and_then(|m| m.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let physical = r
                .get("locations")
                .and_then(Value::as_array)
                .and_then(|l| l.first())
                .and_then(|l| l.get("physicalLocation"));
            let file = physical
                .and_then(|p| p.get("artifactLocation"))
                .and_then(|a| a.get("uri"))
                .and_then(Value::as_str)
                .map(|u| cx.path(u));
            let line = physical
                .and_then(|p| p.get("region"))
                .and_then(|r| r.get("startLine"))
                .and_then(Value::as_u64)
                .and_then(to_u32);
            failures.push(cx.failure(rule, file, line, text, None, None));
        }
    }
    Some(Report {
        failures,
        ..Report::default()
    })
}
