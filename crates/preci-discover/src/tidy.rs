//! What is left of the steps of all workflows: each command once, and none that only prepares when
//! nothing here uses what it prepared.

use std::collections::HashMap;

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
    // The checks by their numbers, so that nothing below looks for a name again and again.
    let numbers: HashMap<String, usize> = checks
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.clone(), i))
        .collect();
    let of = |c: &DiscoveredCheck| -> Vec<usize> {
        let names = c.def.depends_on.iter();
        names.filter_map(|n| numbers.get(n).copied()).collect()
    };
    let mut needs: Vec<Vec<usize>> = checks.iter().map(of).collect();
    let mut gone = vec![false; checks.len()];
    // Those that stay, by all that makes two steps the same.
    let mut kept: HashMap<String, Vec<usize>> = HashMap::new();
    let mut last_here = None;
    for i in 0..checks.len() {
        if !here(&checks[i]) {
            continue;
        }
        let def = &checks[i].def;
        let key = format!("{:?}", (&def.run, def.shell, &def.cwd, &def.env, &def.when));
        let same = kept.entry(key).or_default();
        // The last step before this one that runs here, with a hosted one in between.
        let last = last_here.filter(|k| (k + 1..i).any(|j| !gone[j]));
        let mut first = None;
        if !same.is_empty() {
            let before = all_before(&needs, i);
            let twice = |k: &usize| {
                checks[*k].origin != checks[i].origin || last == Some(*k) || !before[*k]
            };
            // The first one may wait for this one, by the `needs:` of its job.
            first = same.iter().copied().find(twice);
            first = first.filter(|k| !all_before(&needs, *k)[i]);
        }
        let Some(first) = first else {
            same.push(i);
            last_here = Some(i);
            continue;
        };
        // Whatever waited for it waits for the first one, and for what it waited for itself.
        gone[i] = true;
        let own = std::mem::take(&mut needs[i]);
        for (j, needs) in needs.iter_mut().enumerate() {
            let Some(place) = needs.iter().position(|k| *k == i) else {
                continue;
            };
            needs.remove(place);
            for k in own.iter().chain([&first]) {
                if !needs.contains(k) && *k != j {
                    needs.push(*k);
                }
            }
        }
    }
    let names: Vec<String> = checks.iter().map(|c| c.name.clone()).collect();
    for (check, needs) in checks.iter_mut().zip(needs) {
        check.def.depends_on = needs.into_iter().map(|k| names[k].clone()).collect();
    }
    let mut gone = gone.into_iter();
    checks.retain(|_| gone.next() == Some(false));
    checks
}

/// Which checks run before number `i`.
fn all_before(needs: &[Vec<usize>], i: usize) -> Vec<bool> {
    let mut before = vec![false; needs.len()];
    let mut next = needs[i].clone();
    while let Some(k) = next.pop() {
        if !std::mem::replace(&mut before[k], true) {
            next.extend(&needs[k]);
        }
    }
    before
}

/// Whatever waited for it waits for what it waited for itself.
fn remove(checks: &mut Vec<DiscoveredCheck>, at: usize) {
    let gone = checks.remove(at);
    for check in checks {
        let deps = &mut check.def.depends_on;
        let Some(place) = deps.iter().position(|d| *d == gone.name) else {
            continue;
        };
        deps.remove(place);
        for dep in &gone.def.depends_on {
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
            remove(&mut checks, i);
        }
    }
    checks
}
