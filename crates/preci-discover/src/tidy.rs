//! What is left of the steps of all workflows: each command once, and none that only prepares when
//! nothing here uses what it prepared.

use std::collections::{HashMap, HashSet};

use preci_core::config::Where;

use crate::{DiscoveredCheck, verdict};

pub(crate) fn tidy(checks: Vec<DiscoveredCheck>) -> Vec<DiscoveredCheck> {
    without_idle(once(checks))
}

fn here(check: &DiscoveredCheck) -> bool {
    check.def.r#where == Where::Local
}

/// The same command in two jobs runs once, also when two workflows call the same one. Twice in one
/// job may be meant: before and after a build. It isn't when the step in between stays hosted.
fn once(mut checks: Vec<DiscoveredCheck>) -> Vec<DiscoveredCheck> {
    let mut i = 0;
    while i < checks.len() {
        // The last step before this one that runs here, with a hosted one in between.
        let last = (0..i).rfind(|&k| here(&checks[k]));
        let last = last.filter(|k| k + 1 < i).map(|k| checks[k].name.as_str());
        let same = |a: &DiscoveredCheck, b: &DiscoveredCheck| {
            here(a)
                && a.def.run == b.def.run
                && a.def.shell == b.def.shell
                && a.def.cwd == b.def.cwd
                && a.def.env == b.def.env
                && (a.origin != b.origin
                    || last == Some(a.name.as_str())
                    || !waits_for(&checks, &b.name, &a.name))
        };
        let first = (0..i).find(|&k| here(&checks[i]) && same(&checks[k], &checks[i]));
        match first {
            // The first one may wait for this one, by the `needs:` of its job.
            Some(k) if !waits_for(&checks, &checks[k].name, &checks[i].name) => {
                let name = checks[k].name.clone();
                remove(&mut checks, i, Some(name));
            }
            _ => i += 1,
        }
    }
    checks
}

/// Whether `name` runs after `other`.
fn waits_for(checks: &[DiscoveredCheck], name: &str, other: &str) -> bool {
    let by_name: HashMap<&str, &DiscoveredCheck> =
        checks.iter().map(|c| (c.name.as_str(), c)).collect();
    let mut seen = HashSet::new();
    let mut next = vec![name];
    while let Some(name) = next.pop() {
        if name == other {
            return true;
        }
        if seen.insert(name)
            && let Some(check) = by_name.get(name)
        {
            next.extend(check.def.depends_on.iter().map(String::as_str));
        }
    }
    false
}

/// Whatever waited for it waits for `instead`, and for what it waited for itself.
fn remove(checks: &mut Vec<DiscoveredCheck>, at: usize, instead: Option<String>) {
    let gone = checks.remove(at);
    for check in checks {
        let deps = &mut check.def.depends_on;
        let Some(place) = deps.iter().position(|d| *d == gone.name) else {
            continue;
        };
        deps.remove(place);
        for dep in gone.def.depends_on.iter().chain(&instead) {
            if !deps.contains(dep) && *dep != check.name {
                deps.push(dep.clone());
            }
        }
    }
}

/// Without the installs that no check here waits for, and without what only prints.
fn without_idle(mut checks: Vec<DiscoveredCheck>) -> Vec<DiscoveredCheck> {
    // From the end: what the last one needed may be idle without it.
    for i in (0..checks.len()).rev() {
        let text = checks[i].def.run.join(" ");
        let says = verdict::says_only(&text);
        if !here(&checks[i]) || !(says || verdict::surely_no_check(&text)) {
            continue;
        }
        let name = checks[i].name.as_str();
        let used = checks
            .iter()
            .any(|c| here(c) && c.name != name && c.def.depends_on.iter().any(|d| d == name));
        if !used || says {
            remove(&mut checks, i, None);
        }
    }
    checks
}
