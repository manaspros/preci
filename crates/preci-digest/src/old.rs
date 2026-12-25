//! What both views say about a failed check that was compared with the base.

use preci_core::config::Mode;
use preci_core::report::{CheckResult, CheckStatus, Novelty, OnBase, RunReport, SkipReason};

use crate::command;

/// Before the counts, for a run whose only failures the base has too.
pub(crate) fn headline(report: &RunReport) -> &'static str {
    let all = report.checks.iter().all(|c| {
        c.not_checked().is_none() && c.status != CheckStatus::Skipped(SkipReason::NotApproved)
    });
    match all {
        true => "nothing new found",
        false => "nothing new found in what was checked",
    }
}

/// The branch in `origin/main@a1b9c8d`.
pub(crate) fn base_name(report: &RunReport) -> &str {
    let base = report.base.as_deref();
    base.map_or("base", |b| b.split('@').next().unwrap_or(b))
}

/// What the base says about `c`, in whole sentences.
pub fn about(c: &CheckResult, report: &RunReport) -> Option<String> {
    let base = base_name(report);
    Some(match c.on_base.as_ref()? {
        OnBase::Same => format!(
            "already broken on {base}, not by this change. Leave it, unless you are asked to repair it."
        ),
        OnBase::Unclear { why } => format!(
            "preci can't tell whether {base} fails in the same way, so this counts as new: {why}."
        ),
        OnBase::Required => {
            format!("the shared rules require this check, so it counts even if {base} fails too.")
        }
    })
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
        if c.on_base == Some(OnBase::Same) {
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
    lines
}

/// Whether the push goes ahead, for a run with checks that failed on the base too, or that wait for a
/// person. Nobody should have to work that out.
pub(crate) fn push_line(report: &RunReport) -> Option<String> {
    let old = |c: &CheckResult| {
        let labelled = c.failures.iter().any(|f| f.novelty == Novelty::BaseFailing);
        c.on_base.is_some() || labelled
    };
    let says = report.waiting().next().is_some()
        || report.missing_central().next().is_some()
        || report.checks.iter().any(old);
    // A check that waits holds the push in every mode.
    let held = report.held_by_waiting();
    if !says || (held.is_empty() && !matches!(report.mode, None | Some(Mode::Block))) {
        return None;
    }
    let missing: Vec<&str> = report.missing_central().map(|c| c.name.as_str()).collect();
    Some(if report.lets_push_through() {
        "The push goes ahead.".into()
    } else if missing.is_empty() && !held.is_empty() {
        let names: Vec<String> = held.iter().map(|n| format!("`{n}`")).collect();
        format!(
            "The push is held until a person approves what waits for {}: `preci approve policy`. Don't edit the check to get around this.",
            names.join(", ")
        )
    } else if missing.is_empty() {
        "The push is held.".into()
    } else {
        let names = missing.join(", ");
        format!("The push is held: the shared rules require {names}.")
    })
}
