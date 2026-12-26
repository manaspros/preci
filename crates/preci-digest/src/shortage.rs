//! What both views say about a check that has no result because memory or disk space ran out.

use preci_core::report::{CheckResult, Resource, RunReport, Shortage, size_of};

/// The first word of a run whose only problem this is, and of each such check.
pub const NOT_CHECKED: &str = "NOT CHECKED";

/// `NOT CHECKED, not enough memory: the linker asked for more memory and got none`.
pub(crate) fn what(s: &Shortage) -> String {
    format!("{NOT_CHECKED}, {}: {}", s.title(), s.why)
}

/// `Most memory then: node 3.1 GB, test of web`.
pub(crate) fn running(s: &Shortage) -> Option<String> {
    (!s.running.is_empty()).then(|| format!("running then: {}", s.running.join(", ")))
}

/// `not checked: over 25 minutes. Not finished: e2e, load`. One line for all such checks, since the
/// reason is the same.
pub(crate) fn unfinished_line(report: &RunReport, max: usize) -> Option<String> {
    let cut: Vec<&CheckResult> = report.checks.iter().filter(|c| c.unfinished()).collect();
    let why = &cut.first()?.not_checked()?.why;
    let lead = format!("not checked: {why}. Not finished: ");
    let mut names = String::new();
    for (i, c) in cut.iter().enumerate() {
        let more = format!(" and {} more", cut.len() - i);
        let sep = if i == 0 { "" } else { ", " };
        let size = |s: &str| s.chars().count();
        let last = i + 1 == cut.len();
        let room = if last { 1 } else { size(&more) };
        if i > 0 && size(&lead) + size(&names) + size(sep) + size(&c.name) + room > max {
            names.push_str(&more);
            break;
        }
        names.push_str(sep);
        names.push_str(&c.name);
    }
    Some(crate::budget::clip(&format!("{lead}{names}."), max))
}

/// Where the time went, and the command for a check that always takes so long. It may be one that was
/// done: the others had to wait for it.
fn slowest(report: &RunReport) -> Option<String> {
    let slow = report.checks.iter().max_by_key(|c| c.duration_ms)?;
    let took = match slow.duration_ms / 1000 {
        secs @ 0..=99 => format!("{secs}s"),
        secs => format!("{} min", (secs + 30) / 60),
    };
    let name = &slow.name;
    let then = match report.hosted.contains(name) {
        true => format!(
            "Left to hosted CI it counts as hosted minutes: `{}`. If you are an agent, ask the user first.",
            crate::command::ci_only(name)
        ),
        // Nothing else would run it.
        false => {
            "To make it shorter, give it `paths`, so that it runs only when those files change."
                .to_string()
        }
    };
    Some(format!("Slowest: {name} ({took}). {then}"))
}

/// What may lie behind a failure, without a proof. It never replaces the failure.
pub fn hint(c: &CheckResult) -> Option<&str> {
    c.resources.as_ref()?.hint.as_deref()
}

/// What to do now, in at most two plain sentences. Agents follow it to the letter.
pub fn advice(c: &CheckResult, report: &RunReport) -> Option<String> {
    let s = c.not_checked()?;
    let what = match s.of {
        Resource::Memory => "memory",
        Resource::Disk => "disk space",
        Resource::Time => {
            let again = crate::command::again(report.clean);
            let saves = format!(
                "This says nothing about your code. Run `{again}`, which waits until the check is done and saves a pass, then push again."
            );
            let what = match report.lets_push_through() {
                true => "The push goes ahead, and hosted CI checks the rest.",
                false if report.has_new_problems() => {
                    "Fix the other problems first. What was not finished says nothing about your code."
                }
                false if report.missing_central().any(CheckResult::unfinished) => &saves,
                false => "What was not finished says nothing about your code.",
            };
            return Some(match slowest(report) {
                Some(slow) => format!("{what} {slow}"),
                None => what.to_string(),
            });
        }
    };
    Some(if report.lets_push_through() {
        "Commit and push: the push goes ahead unchecked, and hosted CI checks it. This says nothing about your code, so don't debug it and don't run it again in a loop.".to_string()
    } else if report.missing_central().next().is_some() {
        format!(
            "Commit your work and tell the user that the push waits for a check that the shared rules require. This says nothing about your code: the computer lacked {what}. Don't run it again in a loop."
        )
    } else if s.computer && !report.has_new_problems() {
        format!(
            "Commit your work and tell the user that this repo holds a push that wasn't checked (`on_no_resources: block`). This says nothing about your code, and running it in a loop won't help while the computer lacks {what}."
        )
    } else if s.computer {
        format!(
            "Fix the other problems first. This one says nothing about your code: the computer lacked {what}."
        )
    } else if s.why.contains(Shortage::NEVER_FITS) {
        "Commit your work, but the push waits: this check does not fit the memory here. Run it where there is more, such as a larger container, or tell the user, and don't run it again in a loop.".to_string()
    } else {
        format!(
            "Commit your work, but the push waits: the computer still had enough {what}, so the check itself or a limit on it is the reason. Look at what the change makes it do, or tell the user, and don't run it again in a loop."
        )
    })
}

/// What a pass on the second try leaves open: the first one had failed.
pub(crate) const RAN_AGAIN: &str = "seemed to lack memory and ran again, alone";

/// `used up to 4.2 GB, waited 12s for memory, passed on the second try`.
pub fn use_of(c: &CheckResult) -> Option<String> {
    let r = c.resources.as_ref()?;
    let mut parts = Vec::new();
    if r.peak_bytes > 0 {
        parts.push(format!("used up to {} of memory", size_of(r.peak_bytes)));
    }
    if r.waited_ms >= 1000 {
        parts.push(format!("waited {}s for its turn", r.waited_ms / 1000));
    }
    if r.retried {
        parts.push(RAN_AGAIN.into());
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}
