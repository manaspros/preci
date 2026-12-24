//! What both views say about a failed check that was compared with the base.

use preci_core::report::{CheckResult, CheckStatus, OnBase, RunReport, SkipReason};

use crate::command;

/// Before the counts, for a run whose only failures the base has too.
pub(crate) const HEADLINE: &str = "nothing new found";

/// The branch in `origin/main@a1b9c8d`.
pub(crate) fn base_name(report: &RunReport) -> &str {
    let base = report.base.as_deref();
    base.map_or("base", |b| b.split('@').next().unwrap_or(b))
}

/// What the base says about `c`, in whole sentences.
pub fn about(c: &CheckResult, report: &RunReport) -> Option<String> {
    let base = base_name(report);
    let mut text = match c.on_base.as_ref()? {
        OnBase::Same { .. } => format!(
            "already broken on {base}, not by this change. Leave it, unless you are asked to repair it."
        ),
        OnBase::Unclear { why } => {
            return Some(format!(
                "preci can't tell whether {base} fails in the same way, so this counts as new: {why}."
            ));
        }
        OnBase::Required => {
            return Some(format!(
                "the shared rules require this check, so it counts even if {base} fails too."
            ));
        }
    };
    if let Some(OnBase::Same { unseen: Some(why) }) = &c.on_base {
        text.push_str(&format!(" Not everything was checked: {why}."));
    }
    Some(text)
}

fn explain(check: &str) -> String {
    let name = command::quote(check).filter(|_| !check.starts_with('-'));
    command::explain(name.as_deref().unwrap_or(""))
        .trim_end()
        .to_string()
}

/// One line for each check that was compared, and one for those that could not run because of it.
pub(crate) fn lines(report: &RunReport) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut old = false;
    for c in &report.checks {
        let Some(text) = about(c, report) else {
            continue;
        };
        let mut line = format!("⚠ {}: {text}", c.name);
        if matches!(c.on_base, Some(OnBase::Same { .. })) {
            old = true;
            line.push_str(&format!(" To see it: `{}`.", explain(&c.name)));
            if c.fixable {
                line.push_str(&format!(" To repair it: `{}`.", command::fix(&c.name)));
            }
        }
        lines.push(line);
    }
    let waits = CheckStatus::Skipped(SkipReason::DependencyFailed);
    let names: Vec<&str> = report
        .checks
        .iter()
        .filter(|c| c.status == waits)
        .map(|c| c.name.as_str())
        .collect();
    if old && !names.is_empty() {
        lines.push(format!(
            "⚠ not checked, because a check they need failed: {}.",
            names.join(", ")
        ));
    }
    if report.only_old() {
        lines.push("The push goes ahead.".into());
    }
    lines
}
