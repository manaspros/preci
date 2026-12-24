//! The statistics and the verdict. Reference values: Student t tables, and the paired interval
//! of Miller, "Adding Error Bars to Evals" (arXiv 2411.00640, section 4.2, equation 7).

use std::path::PathBuf;

use preci_core::config::{Budget, EvalSpec, EvalTool, OnInconclusive};
use preci_core::report::EvalVerdict;
use preci_evals::stats::t_quantile;
use preci_evals::{CaseScore, MIN_PAIRS, Trial, compare, incomplete_reason};

fn spec(trials: u8) -> EvalSpec {
    EvalSpec {
        tool: EvalTool::Cases,
        output: None::<PathBuf>,
        trials,
        confidence: 95,
        max_drop: 5,
        min_score: None,
        on_inconclusive: OnInconclusive::Warn,
        budget: Budget {
            tokens: Some(1000),
            micro_usd: None,
        },
        prices: Default::default(),
    }
}

fn case(id: &str, input: &str, score: f64) -> CaseScore {
    CaseScore {
        id: id.into(),
        input_hash: input.into(),
        score,
    }
}

fn of(cases: Vec<CaseScore>) -> Trial {
    Trial {
        cases,
        incomplete: None,
        reported_tokens: None,
    }
}

/// One trial whose cases are `c00`, `c01`, ... with these scores.
fn trial(scores: &[f64]) -> Trial {
    of(scores
        .iter()
        .enumerate()
        .map(|(i, s)| case(&format!("c{i:02}"), &format!("in{i}"), *s))
        .collect())
}

fn ones_then(zeros: usize, total: usize) -> Trial {
    let mut s = vec![0.0; zeros];
    s.resize(total, 1.0);
    trial(&s)
}

#[test]
fn t_quantile_matches_tables() {
    for (p, df, want) in [
        (0.975, 4, 2.776445),
        (0.975, 9, 2.262157),
        (0.975, 29, 2.045230),
        // The ends of what a config can ask for: 80% to 99%, few and many cases.
        (0.90, 4, 1.533206),
        (0.95, 9, 1.833113),
        (0.995, 4, 4.604095),
        (0.975, 1, 12.706205),
        (0.975, 1000, 1.962339),
    ] {
        let got = t_quantile(p, df);
        assert!(
            (got - want).abs() <= 1e-5,
            "t({p}, {df}) = {got}, not {want}"
        );
    }
}

#[test]
fn paired_interval_matches_reference() {
    let c = compare(&spec(1), Some(&[ones_then(0, 10)]), &[ones_then(2, 10)]);
    assert_eq!((c.head_bp, c.base_bp), (8000, Some(10000)));
    assert_eq!(c.interval_bp, Some((-5016, 1016)));
    assert_eq!(c.verdict, EvalVerdict::Inconclusive);
    assert_eq!(c.pairs, 10);
}

#[test]
fn clear_drop_is_a_regression() {
    let c = compare(&spec(1), Some(&[ones_then(0, 20)]), &[ones_then(8, 20)]);
    assert_eq!((c.head_bp, c.base_bp), (6000, Some(10000)));
    assert_eq!(c.interval_bp, Some((-6352, -1648)));
    assert_eq!(c.verdict, EvalVerdict::Regressed);
    let worst: Vec<_> = c.worst.iter().map(|w| w.case.as_str()).collect();
    assert_eq!(worst, ["c00", "c01", "c02"]);
    assert_eq!((c.worst[0].base_bp, c.worst[0].head_bp), (10000, 0));
}

#[test]
fn confidence_changes_the_interval() {
    let mut s = spec(1);
    s.confidence = 80;
    // t(0.90, 9) = 1.383029; standard error 0.133333.
    let c = compare(&s, Some(&[ones_then(0, 10)]), &[ones_then(2, 10)]);
    assert_eq!(c.interval_bp, Some((-3844, -156)));
    assert_eq!(c.verdict, EvalVerdict::Regressed);
}

/// splitmix64: a fixed seed gives the same run on every machine.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[test]
fn noise_is_not_a_regression() {
    let mut rng = Rng(20261222);
    let mut wrong = 0;
    for _ in 0..1000 {
        // 30 cases of different difficulty; both sides have the same chance on each.
        let p: Vec<f64> = (0..30).map(|_| rng.next()).collect();
        let mut side = || -> Vec<Trial> {
            (0..3)
                .map(|_| {
                    let s: Vec<f64> = p
                        .iter()
                        .map(|p| f64::from(u8::from(rng.next() < *p)))
                        .collect();
                    trial(&s)
                })
                .collect()
        };
        let (base, head) = (side(), side());
        if compare(&spec(3), Some(&base), &head).verdict == EvalVerdict::Regressed {
            wrong += 1;
        }
    }
    assert!(wrong <= 50, "{wrong} of 1000 were called regressions");
}

#[test]
fn trials_are_averaged_per_case() {
    let base = vec![trial(&[1.0; 5]); 20];
    let mut head = vec![trial(&[1.0; 5]); 20];
    // The first case fails in half of its trials: one case at 0.5, not ten failures.
    for t in head.iter_mut().take(10) {
        t.cases[0].score = 0.0;
    }
    let c = compare(&spec(20), Some(&base), &head);
    assert_eq!(c.pairs, 5);
    assert_eq!(c.head_bp, 9000);
    assert_eq!((c.worst.len(), c.worst[0].head_bp), (1, 5000));
}

#[test]
fn identical_scores_pass() {
    let t = trial(&[1.0, 0.0, 0.5, 1.0, 1.0]);
    let c = compare(
        &spec(1),
        Some(std::slice::from_ref(&t)),
        std::slice::from_ref(&t),
    );
    assert_eq!(c.verdict, EvalVerdict::Passed);
    assert_eq!(c.interval_bp, Some((0, 0)));
    assert!(c.worst.is_empty());
}

#[test]
fn improvement_passes() {
    let c = compare(&spec(1), Some(&[ones_then(8, 20)]), &[ones_then(0, 20)]);
    assert_eq!(c.verdict, EvalVerdict::Passed);
    assert_eq!(c.interval_bp, Some((1648, 6352)));
}

#[test]
fn small_real_drop_inside_margin_passes() {
    let c = compare(&spec(1), Some(&[trial(&[0.9; 20])]), &[trial(&[0.88; 20])]);
    assert_eq!(c.verdict, EvalVerdict::Passed);
    assert_eq!(c.interval_bp, Some((-200, -200)));
}

#[test]
fn a_drop_of_exactly_the_margin_passes() {
    let c = compare(&spec(1), Some(&[trial(&[0.9; 20])]), &[trial(&[0.85; 20])]);
    assert_eq!(c.verdict, EvalVerdict::Passed);
}

#[test]
fn few_cases_are_inconclusive() {
    assert_eq!(MIN_PAIRS, 5);
    for n in 1..5 {
        let one = trial(&vec![1.0; n]);
        let zero = trial(&vec![0.0; n]);
        for (base, head) in [(&one, &one), (&one, &zero), (&zero, &one)] {
            let (base, head) = (std::slice::from_ref(base), std::slice::from_ref(head));
            let c = compare(&spec(1), Some(base), head);
            assert_eq!(c.verdict, EvalVerdict::Inconclusive, "{n} pairs");
            assert_eq!(c.pairs as usize, n);
        }
    }
    let c = compare(&spec(1), Some(&[trial(&[1.0; 5])]), &[trial(&[1.0; 5])]);
    assert_eq!(c.verdict, EvalVerdict::Passed);
}

#[test]
fn removed_and_changed_cases_are_reported() {
    let base = trial(&[1.0; 10]);
    let mut head = base.clone();
    head.cases.truncate(8); // c08 and c09 are gone
    head.cases[0].input_hash = "other".into();
    head.cases[0].score = 0.0;
    head.cases.push(case("new", "new", 0.0));
    let c = compare(&spec(1), Some(&[base]), &[head]);
    assert_eq!((c.pairs, c.removed, c.changed), (7, 2, 1));
    // The changed and the new case take no part in the comparison.
    assert_eq!(c.interval_bp, Some((0, 0)));
    assert!(c.worst.is_empty());
}

#[test]
fn every_case_changed_is_not_a_pass() {
    let base = trial(&[1.0; 6]);
    let mut head = base.clone();
    for c in &mut head.cases {
        c.input_hash.push('x');
    }
    let c = compare(&spec(1), Some(&[base]), &[head]);
    assert_eq!((c.pairs, c.changed, c.interval_bp), (0, 6, None));
    assert_eq!(c.verdict, EvalVerdict::Inconclusive);
}

#[test]
fn duplicate_ids_are_averaged() {
    let mut base = trial(&[1.0; 5]);
    base.cases.push(case("c00", "in0", 1.0));
    let mut head = base.clone();
    head.cases[5].score = 0.0;
    let c = compare(&spec(1), Some(&[base.clone()]), &[head.clone()]);
    assert_eq!((c.pairs, c.removed, c.changed), (5, 0, 0));
    assert_eq!((c.worst.len(), c.worst[0].head_bp), (1, 5000));

    // Deleting the failing one of two equal rows is still a deletion.
    head.cases.pop();
    let c = compare(&spec(1), Some(&[base]), &[head]);
    assert_eq!(c.removed, 1);
}

#[test]
fn one_id_with_two_inputs_is_two_cases() {
    let mut base = trial(&[1.0; 5]);
    base.cases.push(case("c00", "second", 1.0));
    let mut head = base.clone();
    head.cases[5].score = 0.0;
    let c = compare(&spec(1), Some(&[base]), &[head]);
    assert_eq!((c.pairs, c.removed, c.changed), (6, 0, 0));
    assert_eq!(c.worst[0].head_bp, 0);
}

#[test]
fn no_base_uses_min_score_only() {
    let head = [trial(&[1.0, 1.0, 0.0])];
    let c = compare(&spec(1), None, &head);
    assert_eq!(c.verdict, EvalVerdict::NoBase);
    assert_eq!((c.base_bp, c.interval_bp, c.pairs), (None, None, 0));

    let mut s = spec(1);
    s.min_score = Some(60);
    assert_eq!(compare(&s, None, &head).verdict, EvalVerdict::NoBase);
    s.min_score = Some(70);
    assert_eq!(compare(&s, None, &head).verdict, EvalVerdict::BelowMinimum);
}

#[test]
fn below_minimum_fails_even_without_a_drop() {
    let mut s = spec(1);
    s.min_score = Some(70);
    let t = [trial(&[0.6; 10])];
    assert_eq!(compare(&s, Some(&t), &t).verdict, EvalVerdict::BelowMinimum);
    s.min_score = Some(60);
    assert_eq!(compare(&s, Some(&t), &t).verdict, EvalVerdict::Passed);
    // Too few cases to compare doesn't hide it either.
    s.min_score = Some(70);
    let t = [trial(&[0.6; 2])];
    assert_eq!(compare(&s, Some(&t), &t).verdict, EvalVerdict::BelowMinimum);
}

#[test]
fn any_incomplete_trial_is_partial() {
    let good = vec![trial(&[1.0; 10]); 3];
    let mut bad = good.clone();
    bad[1].incomplete = Some("the budget is spent".into());
    for (base, head) in [(Some(&good), &bad), (Some(&bad), &good), (None, &bad)] {
        let c = compare(&spec(3), base.map(|b| &b[..]), head);
        assert_eq!(c.verdict, EvalVerdict::Partial);
        assert_eq!(c.interval_bp, None);
    }
    let why = incomplete_reason(&spec(3), &bad).unwrap();
    assert!(
        why.contains("trial 2") && why.contains("the budget is spent"),
        "{why}"
    );
    assert_eq!(incomplete_reason(&spec(3), &good), None);
}

#[test]
fn missing_trials_are_partial() {
    let three = vec![trial(&[1.0; 10]); 3];
    let c = compare(&spec(3), Some(&three), &three[..2]);
    assert_eq!(c.verdict, EvalVerdict::Partial);
    let why = incomplete_reason(&spec(3), &three[..2]).unwrap();
    assert!(why.contains("2 of 3"), "{why}");
}

#[test]
fn a_case_missing_from_one_trial_is_partial() {
    let good = vec![trial(&[1.0; 10]); 3];
    let mut head = good.clone();
    head[2].cases.remove(4); // a tool that drops a case it could not run
    let c = compare(&spec(3), Some(&good), &head);
    assert_eq!(c.verdict, EvalVerdict::Partial);
    let why = incomplete_reason(&spec(3), &head).unwrap();
    assert!(why.contains("trial 3") && why.contains("c04"), "{why}");
}

#[test]
fn no_cases_at_all_is_partial() {
    let empty = [of(vec![])];
    let good = [trial(&[1.0; 10])];
    for (base, head) in [
        (Some(&good[..]), &empty[..]),
        (Some(&empty[..]), &good[..]),
        (None, &empty[..]),
        (None, &[][..]),
        (Some(&[][..]), &good[..]),
    ] {
        assert_eq!(compare(&spec(1), base, head).verdict, EvalVerdict::Partial);
    }
}

#[test]
fn nan_never_reaches_a_comparison() {
    let good = [trial(&[1.0; 10])];
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1.5, -0.1] {
        let mut t = good.clone();
        t[0].cases[3].score = bad;
        for (base, head) in [(&good, &t), (&t, &good)] {
            let c = compare(&spec(1), Some(&base[..]), &head[..]);
            assert_eq!(c.verdict, EvalVerdict::Partial, "{bad}");
            assert_eq!(c.interval_bp, None);
        }
    }
}
