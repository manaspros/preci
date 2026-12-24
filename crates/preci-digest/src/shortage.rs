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
    };
    Some(if report.lets_push_through() {
        "Commit and push: the push goes ahead unchecked, and hosted CI checks it. This says nothing about your code, so don't debug it and don't run it again in a loop.".to_string()
    } else if report.only_short() {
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
