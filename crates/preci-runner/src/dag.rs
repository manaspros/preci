//! The `depends_on` graph: which checks may start, and which can never run.
//!
//! The scheduler tells the graph when a check has been settled. A settled check either blocks
//! its dependents (it failed or timed out) or releases them (it passed, was cached, or was
//! skipped on purpose). Blocking spreads: a dependent of a blocked check is blocked too.
//! Dependencies that name no check in the plan are ignored, so a check whose dependency was
//! filtered out of the plan still runs.

use std::collections::{HashMap, HashSet, VecDeque};

pub(crate) struct Dag {
    order: Vec<String>,
    /// Dependencies not yet settled, per check.
    remaining: HashMap<String, usize>,
    dependents: HashMap<String, Vec<String>>,
    /// Checks already handed out as ready, or marked blocked.
    taken: HashSet<String>,
}

/// What settling a check changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Settled {
    pub ready: Vec<String>,
    pub blocked: Vec<String>,
}

impl Dag {
    /// `checks` is `(name, depends_on)` in plan order.
    pub fn new(checks: &[(String, Vec<String>)]) -> Dag {
        let known: HashSet<&str> = checks.iter().map(|(n, _)| n.as_str()).collect();
        let mut remaining = HashMap::new();
        let mut dependents: HashMap<String, Vec<String>> = HashMap::new();
        for (name, deps) in checks {
            let mut seen = HashSet::new();
            let mut count = 0;
            for d in deps {
                if known.contains(d.as_str()) && seen.insert(d.as_str()) {
                    count += 1;
                    dependents.entry(d.clone()).or_default().push(name.clone());
                }
            }
            remaining.insert(name.clone(), count);
        }
        Dag {
            order: checks.iter().map(|(n, _)| n.clone()).collect(),
            remaining,
            dependents,
            taken: HashSet::new(),
        }
    }

    /// Checks with no unsettled dependency, in plan order. Call once, before any `settle`.
    pub fn initial_ready(&mut self) -> Vec<String> {
        let ready: Vec<String> = self
            .order
            .iter()
            .filter(|n| self.remaining[n.as_str()] == 0)
            .cloned()
            .collect();
        self.taken.extend(ready.iter().cloned());
        ready
    }

    /// Record that `name` is settled. `blocks` is true when its dependents must not run.
    pub fn settle(&mut self, name: &str, blocks: bool) -> Settled {
        let mut out = Settled::default();
        let mut queue = VecDeque::from([(name.to_string(), blocks)]);
        while let Some((current, blocks)) = queue.pop_front() {
            let Some(children) = self.dependents.get(&current).cloned() else {
                continue;
            };
            for child in children {
                if blocks {
                    if self.taken.insert(child.clone()) {
                        out.blocked.push(child.clone());
                        queue.push_back((child, true));
                    }
                } else if let Some(n) = self.remaining.get_mut(&child) {
                    *n = n.saturating_sub(1);
                    if *n == 0 && self.taken.insert(child.clone()) {
                        out.ready.push(child);
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dag(spec: &[(&str, &[&str])]) -> Dag {
        let checks: Vec<_> = spec
            .iter()
            .map(|(n, d)| {
                (
                    (*n).to_string(),
                    d.iter().map(|s| (*s).to_string()).collect(),
                )
            })
            .collect();
        Dag::new(&checks)
    }

    #[test]
    fn roots_are_ready_in_plan_order() {
        let mut d = dag(&[("c", &[]), ("a", &[]), ("b", &["a"])]);
        assert_eq!(d.initial_ready(), ["c", "a"]);
    }

    #[test]
    fn diamond_is_ready_only_after_both_parents() {
        let mut d = dag(&[("a", &[]), ("b", &["a"]), ("c", &["a"]), ("d", &["b", "c"])]);
        d.initial_ready();
        assert_eq!(d.settle("a", false).ready, ["b", "c"]);
        assert!(d.settle("b", false).ready.is_empty());
        assert_eq!(d.settle("c", false).ready, ["d"]);
    }

    #[test]
    fn blocking_spreads_transitively_once() {
        let mut d = dag(&[("a", &[]), ("b", &["a"]), ("c", &["b"]), ("d", &["a", "b"])]);
        d.initial_ready();
        let s = d.settle("a", true);
        assert!(s.ready.is_empty());
        let mut blocked = s.blocked;
        blocked.sort();
        assert_eq!(blocked, ["b", "c", "d"]);
    }

    #[test]
    fn unknown_and_duplicate_dependencies_are_ignored() {
        let mut d = dag(&[("a", &["ghost"]), ("b", &["a", "a"])]);
        assert_eq!(d.initial_ready(), ["a"]);
        assert_eq!(d.settle("a", false).ready, ["b"]);
    }

    #[test]
    fn a_cycle_never_becomes_ready() {
        let mut d = dag(&[("a", &["b"]), ("b", &["a"]), ("c", &[])]);
        assert_eq!(d.initial_ready(), ["c"]);
        assert_eq!(d.settle("c", false), Settled::default());
    }
}
