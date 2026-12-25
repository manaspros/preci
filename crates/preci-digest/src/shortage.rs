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

/// What waits for a person's approval, on one line that ends with the command.
pub(crate) fn waiting_line(report: &RunReport, max: usize) -> Option<String> {
    let waiting: Vec<&CheckResult> = report.waiting().collect();
    let first = waiting.first()?;
    let why = first.not_started.as_ref();
    let end = why.map_or_else(String::new, |why| format!(". {}", why.fix));
    let lead = "not run, a person has to approve it first: ";
    let size = |s: &str| s.chars().count();
    // Who is asked has to know whose commands these are. It takes no room from the commands, which
    // have to be seen too.
    let mut from: Vec<&str> = waiting
        .iter()
        .filter_map(|c| c.not_started.as_ref()?.waits_from())
        .collect();
    from.sort_unstable();
    from.dedup();
    let source = match from.is_empty() {
        true => String::new(),
        false => crate::budget::clip(&format!(". From {}", from.join(" and ")), 160),
    };
    let room = max.saturating_sub(size(lead) + size(&end));
    let what: Vec<String> = waiting
        .iter()
        .map(|c| match &c.not_started {
            Some(why) => format!("{} ({})", c.name, why.program),
            None => c.name.clone(),
        })
        .collect();
    let mut what = what.join(", ");
    if size(&what) > room {
        // The names say more than one long command.
        let names: Vec<&str> = waiting.iter().map(|c| c.name.as_str()).collect();
        what = names.join(", ");
    }
    let what = crate::budget::clip(&what, room);
    Some(format!("{lead}{what}{source}{end}"))
}

/// Where the time went, and the command for a check that always takes so long. It may be one that was
/// done: the others had to wait for it.
fn slowest(report: &RunReport) -> Option<String> {
    let slow = report.checks.iter().max_by_key(|c| c.duration_ms)?;
    let took = match slow.duration_ms / 1000 {
        secs @ 0..=99 => format!("{secs}s"),
        secs => format!("{} min", (secs + 30) / 60),
    };
    Some(format!(
        "Slowest: {} ({took}). To leave it to hosted CI from now on, run `{}`.",
        slow.name,
        crate::command::ci_only(&slow.name)
    ))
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
            let what = match report.lets_push_through() {
                true => "The push goes ahead, and hosted CI checks the rest.",
                false if report.has_new_problems() => {
                    "Fix the other problems first. What was not finished says nothing about your code."
                }
                false if report.missing_central().any(CheckResult::unfinished) => {
                    "This says nothing about your code. Run `preci run`, which waits until the check is done and saves a pass, then push again."
                }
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
    } else {
        format!(
            "Commit your work, but the push waits: the computer still had enough {what}, so the check itself or a limit on it is the reason. Look at what the change makes it do, or tell the user, and don't run it again in a loop."
        )
    })
}

/// What a pass on the second try leaves open: the first one had failed.
pub(crate) const RAN_AGAIN: &str =
    "seemed to lack memory and ran again, alone and with fewer workers";

/// `used up to 4.2 GB, waited 12s for memory, passed on the second try with fewer workers`.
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
