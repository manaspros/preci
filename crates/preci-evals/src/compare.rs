//! Is the change worse than its base? The unit is the case: scores are averaged over the trials
//! of a case, then compared case by case, because trials of one case aren't independent samples.

use std::collections::{BTreeMap, BTreeSet};

use preci_core::config::EvalSpec;
use preci_core::report::{CaseDrop, EvalVerdict};

use crate::Trial;
use crate::stats::paired_interval;

/// With fewer paired cases the answer is always "can't tell".
pub const MIN_PAIRS: usize = 5;

/// How many of the worst cases are named.
const WORST: usize = 3;

/// Slack for float rounding, so that a drop of exactly the margin is inside it.
const EPS: f64 = 1e-9;

/// Scores are in basis points: 10000 is a score of 1.0.
#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    pub verdict: EvalVerdict,
    /// Mean over all cases of the change, new ones included.
    pub head_bp: i32,
    /// Mean over all cases of the base.
    pub base_bp: Option<i32>,
    /// Head minus base, over the paired cases only.
    pub interval_bp: Option<(i32, i32)>,
    pub pairs: u32,
    /// The paired cases that dropped most, at most 3.
    pub worst: Vec<CaseDrop>,
    /// Cases of the base that the change no longer has.
    pub removed: u32,
    /// Cases whose id stayed but whose input is different. They are not compared.
    pub changed: u32,
}

/// (id, input hash)
type Key<'a> = (&'a str, &'a str);

/// Compare the trials of a change with those of its base. `base: None` means the check doesn't
/// exist there; a base that could not be measured is `Some` with incomplete or missing trials.
pub fn compare(spec: &EvalSpec, base: Option<&[Trial]>, head: &[Trial]) -> Comparison {
    let mut out = Comparison {
        verdict: EvalVerdict::Partial,
        head_bp: 0,
        base_bp: None,
        interval_bp: None,
        pairs: 0,
        worst: Vec::new(),
        removed: 0,
        changed: 0,
    };
    let head_scores = averages(head);
    out.head_bp = bp(mean(&head_scores));
    let base_scores = base.map(averages);
    out.base_bp = base_scores.as_ref().map(|b| bp(mean(b)));

    if incomplete_reason(spec, head).is_some()
        || base.is_some_and(|b| incomplete_reason(spec, b).is_some())
    {
        return out;
    }

    let below = spec
        .min_score
        .is_some_and(|min| mean(&head_scores) < f64::from(min) / 100.0 - EPS);
    let (Some(base), Some(base_scores)) = (base, base_scores) else {
        out.verdict = if below {
            EvalVerdict::BelowMinimum
        } else {
            EvalVerdict::NoBase
        };
        return out;
    };

    (out.removed, out.changed) = missing(&counts(&base[0]), &counts(&head[0]));

    let mut pairs: Vec<(&str, f64, f64)> = base_scores
        .iter()
        .filter_map(|(key, b)| Some((key.0, *b, *head_scores.get(key)?)))
        .collect();
    out.pairs = u32::try_from(pairs.len()).unwrap_or(u32::MAX);
    let diffs: Vec<f64> = pairs.iter().map(|(_, b, h)| h - b).collect();
    let interval = paired_interval(&diffs, f64::from(spec.confidence) / 100.0);
    out.interval_bp = interval.map(|(_, (lo, hi))| (bp(lo), bp(hi)));

    pairs.retain(|(_, b, h)| b - h > EPS);
    // Stable: equal drops stay in the order of their ids.
    pairs.sort_by(|x, y| (y.1 - y.2).total_cmp(&(x.1 - x.2)));
    out.worst = pairs
        .iter()
        .take(WORST)
        .map(|(id, b, h)| CaseDrop {
            case: (*id).to_string(),
            base_bp: bp(*b),
            head_bp: bp(*h),
        })
        .collect();

    let max_drop = f64::from(spec.max_drop) / 100.0;
    let enough = diffs.len() >= MIN_PAIRS;
    out.verdict = match interval {
        Some((mean, (_, hi))) if enough && hi < -EPS && mean < -max_drop - EPS => {
            EvalVerdict::Regressed
        }
        _ if below => EvalVerdict::BelowMinimum,
        Some((_, (lo, _))) if enough && lo >= -max_drop - EPS => EvalVerdict::Passed,
        _ => EvalVerdict::Inconclusive,
    };
    out
}

/// Why the trials of one side can't be judged, or `None` when they can. [`compare`] answers
/// `Partial` exactly when this is `Some` for either side.
pub fn incomplete_reason(spec: &EvalSpec, trials: &[Trial]) -> Option<String> {
    for (i, t) in trials.iter().enumerate() {
        let n = i + 1;
        if let Some(why) = &t.incomplete {
            return Some(format!("trial {n} did not finish: {why}"));
        }
        if t.cases.is_empty() {
            return Some(format!("trial {n} has no cases"));
        }
        if let Some(c) = t.cases.iter().find(|c| !(0.0..=1.0).contains(&c.score)) {
            return Some(format!(
                "trial {n} scored case `{}` as {}, which is not between 0 and 1",
                c.id, c.score
            ));
        }
    }
    if trials.len() < usize::from(spec.trials.max(1)) {
        return Some(format!(
            "only {} of {} trials ran",
            trials.len(),
            spec.trials
        ));
    }
    // A case that some trials lack was dropped by the tool. Averaging the rest would hide it.
    let all: Vec<_> = trials.iter().map(counts).collect();
    let keys: BTreeSet<_> = all.iter().flat_map(BTreeMap::keys).copied().collect();
    for key in keys {
        let most = all.iter().filter_map(|c| c.get(&key)).max().copied();
        if let Some(i) = all.iter().position(|c| c.get(&key).copied() != most) {
            return Some(format!(
                "trial {} has no result for case `{}`, but another trial has",
                i + 1,
                key.0
            ));
        }
    }
    None
}

/// Mean score of each case over all trials and repeated rows. Scores that aren't numbers are
/// left out here; [`incomplete_reason`] has already refused the comparison because of them.
fn averages(trials: &[Trial]) -> BTreeMap<Key<'_>, f64> {
    let mut sums: BTreeMap<Key<'_>, (f64, u32)> = BTreeMap::new();
    for c in trials.iter().flat_map(|t| &t.cases) {
        if c.score.is_finite() {
            let e = sums.entry((&c.id, &c.input_hash)).or_default();
            e.0 += c.score;
            e.1 += 1;
        }
    }
    sums.into_iter()
        .map(|(k, (sum, n))| (k, sum / f64::from(n)))
        .collect()
}

fn counts(trial: &Trial) -> BTreeMap<Key<'_>, u32> {
    let mut n = BTreeMap::new();
    for c in &trial.cases {
        *n.entry((c.id.as_str(), c.input_hash.as_str())).or_default() += 1;
    }
    n
}

/// (removed, changed): rows of the base without a match on the head. One counts as changed when
/// the head has a row with the same id that the base doesn't.
fn missing(base: &BTreeMap<Key<'_>, u32>, head: &BTreeMap<Key<'_>, u32>) -> (u32, u32) {
    let only_in = |a: &BTreeMap<Key<'_>, u32>, b: &BTreeMap<Key<'_>, u32>| {
        let mut by_id: BTreeMap<String, u32> = BTreeMap::new();
        for (key, n) in a {
            *by_id.entry(key.0.to_string()).or_default() +=
                n.saturating_sub(b.get(key).copied().unwrap_or(0));
        }
        by_id
    };
    let new = only_in(head, base);
    let (mut removed, mut changed) = (0, 0);
    for (id, gone) in only_in(base, head) {
        let edited = gone.min(new.get(&id).copied().unwrap_or(0));
        changed += edited;
        removed += gone - edited;
    }
    (removed, changed)
}

fn mean(scores: &BTreeMap<Key<'_>, f64>) -> f64 {
    if scores.is_empty() {
        return 0.0;
    }
    scores.values().sum::<f64>() / scores.len() as f64
}

/// Basis points. The cast saturates, and NaN can't get here.
fn bp(score: f64) -> i32 {
    (score * 10_000.0).round() as i32
}
