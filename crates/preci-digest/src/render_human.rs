//! The terminal view of a run: grouped by check, colored when asked, no stack traces.
//! Ends with the single most useful next command.

use crate::command;
use crate::render_agent::{
    CHANGED_HEADLINE, again_text, changed_line, eval_finding, eval_reservation, fix_command,
    guard_text, open_failures, percent, rule_name, verdict_tag,
};
use preci_core::config::CheckKind;
use preci_core::report::{
    CheckResult, CheckStatus, Failure, Novelty, RunReport, SkipReason, count_of,
};

const RESET: &str = "\x1b[0m";

struct Paint(bool);

impl Paint {
    fn wrap(&self, code: &str, text: &str) -> String {
        if self.0 {
            format!("\x1b[{code}m{text}{RESET}")
        } else {
            text.to_string()
        }
    }
    fn red(&self, t: &str) -> String {
        self.wrap("31", t)
    }
    fn green(&self, t: &str) -> String {
        self.wrap("32", t)
    }
    fn yellow(&self, t: &str) -> String {
        self.wrap("33", t)
    }
    fn bold(&self, t: &str) -> String {
        self.wrap("1", t)
    }
    fn dim(&self, t: &str) -> String {
        self.wrap("2", t)
    }
}

pub fn render_human(report: &RunReport, color: bool) -> String {
    let p = Paint(color);
    let id = report.id.0.as_str();
    let failed = report
        .checks
        .iter()
        .filter(|c| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut))
        .count();
    let base = report
        .base
        .as_deref()
        .map_or_else(String::new, |b| format!(", base {b}"));
    let mut out: Vec<String> = Vec::new();

    let headline = if failed == 0 && report.guard_blocked() {
        p.red(&format!(
            "✗ {}",
            crate::render_agent::guard_block_headline(report)
        ))
    } else if failed == 0 && report.changed_during_run.invalidates() {
        p.red(&format!(
            "✗ {CHANGED_HEADLINE}, {}",
            report.checks_summary()
        ))
    } else if report.only_waits() {
        p.yellow(&format!("⚠ {}", report.checks_summary()))
    } else if report.only_old() {
        let checks = report.checks_summary();
        p.yellow(&format!("⚠ {}: {checks}", crate::old::headline(report)))
    } else if report.lets_push_through() {
        p.yellow(&format!(
            "⚠ {}: {}",
            crate::shortage::NOT_CHECKED,
            report.checks_summary()
        ))
    } else if report.nothing_ran() {
        p.dim(&format!("- {}", report.checks_summary()))
    } else if failed == 0 {
        p.green(&format!("✓ {}", report.checks_summary()))
    } else {
        p.red(&format!("✗ {}", report.checks_summary()))
    };
    out.push(format!(
        "{} {headline} {}",
        p.bold("preci"),
        p.dim(&format!("(run {id}, {}{base})", secs(report.duration_ms)))
    ));

    out.extend(crate::old::push_line(report));
    if let Some(line) = changed_line(report) {
        out.push(p.yellow(&line));
    }
    if let Some(why) = &report.shared_missing {
        out.push(p.yellow(&format!("⚠ {why}")));
    }
    if let Some(what) = &report.checks_change {
        out.push(what.clone());
    }
    if !report.guard.is_empty() {
        out.push(String::new());
        out.push(p.yellow(if report.guard_holds_push() {
            "⚠ Test-integrity guard (blocks the push)"
        } else {
            "⚠ Test-integrity guard"
        }));
        for g in &report.guard {
            out.push(format!("  • {}", guard_text(g, usize::MAX)));
        }
    }
    if !report.approved.is_empty() {
        out.push(String::new());
        out.push(p.yellow("⚠ approved by human"));
        for g in &report.approved {
            let rule = rule_name(g.rule);
            out.push(format!("  • {rule} {}", guard_text(g, usize::MAX)));
        }
    }

    out.extend(crate::old::lines(report).iter().map(|line| p.yellow(line)));
    if let Some(line) = crate::shortage::waiting_line(report, usize::MAX) {
        out.push(p.yellow(&format!("⚠ {line}")));
    }
    if let Some(line) = crate::shortage::unfinished_line(report, usize::MAX) {
        out.push(p.yellow(&format!("⚠ {line}")));
        let cut = report.checks.iter().find(|c| c.unfinished());
        out.extend(cut.and_then(|c| crate::shortage::advice(c, report)));
    }

    out.push(String::new());
    for c in &report.checks {
        check_section(&mut out, c, report, &p);
    }
    out.extend(hosted_only(report).map(|line| format!("{} {line}", p.dim("-"))));
    for off in &report.off {
        out.push(format!(
            "{} {}  off, {} turned it off: {}",
            p.dim("-"),
            off.name,
            off.by,
            off.reason
        ));
        if let Some(again) = again_text(off) {
            out.push(p.yellow(&format!("  ⚠ {again}")));
        }
    }

    let left = report.left_out_by_paths();
    if left > 0 {
        let their = if left == 1 { "its" } else { "their" };
        out.push(format!(
            "{} {} left out, none of {their} `paths` changed. `preci run --all` runs every check.",
            p.dim("-"),
            count_of(left, "check")
        ));
    }
    out.push(p.bold("Next step:"));
    out.push(format!("  {}", next_command(report)));
    let mut text = out.join("\n");
    text.push('\n');
    text
}

fn secs(ms: u64) -> String {
    format!("{}s", (ms + 500) / 1000)
}

/// One line for all checks that never run here, because there can be many of them.
fn hosted_only(report: &RunReport) -> Option<String> {
    let remote = CheckStatus::Skipped(SkipReason::RemoteOnly);
    let checks = report.checks.iter().filter(|c| c.status == remote);
    let names: Vec<&str> = checks.map(|c| c.name.as_str()).collect();
    let first = names[..names.len().min(3)].join(", ");
    let (run, more) = match names.len() {
        0 => return None,
        1 => ("runs", String::new()),
        2 | 3 => ("run", String::new()),
        n => ("run", format!(" and {} more", n - 3)),
    };
    let count = count_of(names.len(), "check");
    Some(format!("{count} {run} only in hosted CI: {first}{more}"))
}

fn check_section(out: &mut Vec<String>, c: &CheckResult, report: &RunReport, p: &Paint) {
    let took = p.dim(&format!("({:.1}s)", c.duration_ms as f64 / 1000.0));
    let host = c.ran_on.as_ref();
    let took = host.map_or(took.clone(), |h| format!("{took} on the build host {h}"));
    match c.status {
        CheckStatus::Passed => {
            out.push(format!("{} {}  passed {took}", p.green("✓"), c.name));
            passed_with(out, c, p);
        }
        CheckStatus::Cached => out.push(format!(
            "{} {}  passed earlier, cached (`preci run --fresh` runs it again)",
            p.green("✓"),
            c.name
        )),
        CheckStatus::Skipped(reason) => {
            let why = match reason {
                SkipReason::Condition => "its `when` is false for this change",
                SkipReason::PathsUnaffected => "none of its `paths` changed",
                SkipReason::OsMismatch => "it is for another operating system",
                SkipReason::DependencyFailed => "a check it needs did not pass",
                SkipReason::NotApproved => "a person has not approved it yet",
                // `hosted_only` says it once for all of them.
                SkipReason::RemoteOnly => return,
            };
            out.push(format!("{} {}  skipped, {why}", p.dim("-"), c.name));
        }
        CheckStatus::Failed | CheckStatus::TimedOut => {
            if let Some(short) = c.not_checked().filter(|_| c.unfinished()) {
                out.push(format!(
                    "{} {}  {} {took}",
                    p.yellow("⚠"),
                    p.bold(&c.name),
                    p.yellow(&format!("not finished, not checked: {}", short.why))
                ));
                return;
            }
            if let Some(short) = c.not_checked() {
                out.push(format!(
                    "{} {}  {} {took}",
                    p.yellow("⚠"),
                    p.bold(&c.name),
                    p.yellow(short.title())
                ));
                out.push(format!("    {}.", short.why));
                out.extend(crate::shortage::running(short).map(|r| format!("    {r}")));
                out.extend(crate::shortage::advice(c, report).map(|a| format!("    {a}")));
                return;
            }
            if let Some(why) = c.not_started.as_ref().filter(|_| c.could_not_start()) {
                out.push(format!(
                    "{} {}  could not start",
                    p.red("✗"),
                    p.bold(&c.name)
                ));
                out.push(format!("    {}. {}.", why.reason, why.fix));
                return;
            }
            if let Some(eval) = c.eval.as_ref().filter(|_| c.status == CheckStatus::Failed) {
                let tag = p.red(verdict_tag(eval.verdict).trim_end());
                out.push(format!("{} {}  {tag} {took}", p.red("✗"), p.bold(&c.name)));
                out.push(format!("    {}", eval_finding(eval)));
                for w in &eval.worst {
                    let (base, head) = (percent(w.base_bp), percent(w.head_bp));
                    out.push(format!("    {base} → {head}  {}", w.case));
                }
                return;
            }
            let what = if c.status == CheckStatus::TimedOut {
                "timed out"
            } else {
                "failed"
            };
            out.push(format!("{} {}  {what} {took}", p.red("✗"), p.bold(&c.name)));
            for f in &c.failures {
                failure_block(out, f, report, p);
            }
            if let Some(why) = &c.not_started {
                out.push(format!(
                    "    it also needs a missing program: {}. {}.",
                    why.reason, why.fix
                ));
            }
            out.extend(crate::shortage::hint(c).map(|h| format!("    {h}.")));
            if c.failures.is_empty() {
                out.push(format!(
                    "    no errors could be read from the log: {}",
                    command::log(&report.id.0, &c.name, None)
                ));
            }
        }
    }
}

/// What a reader has to know about a check that passed all the same.
fn passed_with(out: &mut Vec<String>, c: &CheckResult, p: &Paint) {
    if c.resources.as_ref().is_some_and(|r| r.retried)
        && let Some(used) = crate::shortage::use_of(c)
    {
        out.push(format!("    {used}"));
    }
    for test in &c.quarantined {
        let until = c.quarantine_ends.get(test).map_or_else(String::new, |day| {
            p.dim(&format!("  (failed, excused until {day})"))
        });
        out.push(format!("  {}   {test}{until}", p.yellow("QUARANTINED")));
    }
    if let Some((tag, what)) = c.eval.as_ref().and_then(eval_reservation) {
        out.push(format!("  {} {}{what}", p.yellow("⚠"), p.yellow(tag)));
    }
}

fn failure_block(out: &mut Vec<String>, f: &Failure, report: &RunReport, p: &Paint) {
    let tag = match f.novelty {
        Novelty::New => p.red("NEW         "),
        Novelty::BaseFailing => p.yellow("BASE-FAILING"),
        Novelty::Flaky => p.yellow("FLAKY       "),
        Novelty::Unknown => "            ".to_string(),
    };
    let title = f
        .test_id
        .as_deref()
        .unwrap_or_else(|| f.message.lines().next().unwrap_or(""));
    let mut line = format!("  {tag}  {title}");
    if let Some(file) = &f.file {
        let loc = match f.line {
            Some(l) => format!("{file}:{l}"),
            None => file.clone(),
        };
        line.push_str(&format!("  {}", p.dim(&loc)));
    }
    if f.novelty == Novelty::BaseFailing {
        let base = report
            .base
            .as_deref()
            .map_or("base", |b| b.split('@').next().unwrap_or(b));
        line.push_str(&format!("  {}", p.dim(&format!("(also fails on {base})"))));
    }
    out.push(line);
    // The message only; stack traces live in the log.
    if f.test_id.is_some()
        && f.kind != CheckKind::Lint
        && matches!(f.novelty, Novelty::New | Novelty::Unknown)
        && let Some(msg) = f.message.lines().next().filter(|m| !m.trim().is_empty())
    {
        out.push(format!("                {}", msg.trim()));
    }
}

/// The one command most likely to help next.
fn next_command(report: &RunReport) -> String {
    if report.only_waits() {
        return "preci approve policy".to_string();
    }
    if report.only_old() {
        return "git push".to_string();
    }
    let id = report.id.0.as_str();
    // Same order as the agent digest: NEW first, then untagged, base failures, flakes.
    let first = report
        .checks
        .iter()
        .flat_map(open_failures)
        .min_by_key(|f| crate::render_agent::novelty_rank(f.novelty));
    if first.is_none() && report.checks.iter().any(|c| c.not_checked().is_some()) {
        return match report.lets_push_through() {
            true => "git push".to_string(),
            false => command::explain(id),
        };
    }
    let not_started = report.checks.iter().find(|c| c.could_not_start());
    if let Some(c) = not_started
        && first.is_none_or(|f| f.novelty != Novelty::New)
    {
        return command::rerun(&c.name);
    }
    let failed = report
        .checks
        .iter()
        .find(|c| first.map_or(c.fixable, |f| c.name == f.check));
    if failed.is_some_and(|c| c.fixable)
        && let Some(fix) = fix_command(report)
    {
        return fix;
    }
    if let Some(f) = first {
        return command::log(id, &f.check, f.log_lines);
    }
    if let Some(c) = report
        .checks
        .iter()
        .find(|c| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut))
    {
        return command::log(id, &c.name, None);
    }
    if report.changed_during_run.invalidates() && !report.guard_blocked() {
        return command::after_changes(&report.changed_during_run);
    }
    if !report.guard.is_empty() {
        return command::explain(id);
    }
    "git push".to_string()
}
