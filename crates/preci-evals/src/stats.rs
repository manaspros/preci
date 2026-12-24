//! Student's t quantile and the paired interval, so no statistics crate is needed.

/// The `p` quantile (0.5 < p < 1) of Student's t distribution with `df` degrees of freedom.
pub fn t_quantile(p: f64, df: usize) -> f64 {
    let tail = 1.0 - p;
    let mut hi = 1.0;
    while upper_tail(hi, df) > tail && hi < 1e12 {
        hi *= 2.0;
    }
    let mut lo = 0.0;
    for _ in 0..100 {
        let mid = (lo + hi) / 2.0;
        if upper_tail(mid, df) > tail {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo + hi) / 2.0
}

/// Mean and two-sided interval of paired differences: mean ± t · sqrt(s² / n), with the n - 1
/// variance. `None` below two pairs, where there is no variance to estimate.
pub fn paired_interval(diffs: &[f64], confidence: f64) -> Option<(f64, (f64, f64))> {
    if diffs.len() < 2 {
        return None;
    }
    let n = diffs.len() as f64;
    let mean = diffs.iter().sum::<f64>() / n;
    let var = diffs.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let half = t_quantile((1.0 + confidence) / 2.0, diffs.len() - 1) * (var / n).sqrt();
    Some((mean, (mean - half, mean + half)))
}

/// P(T > t) for t >= 0.
fn upper_tail(t: f64, df: usize) -> f64 {
    let v = df as f64;
    0.5 * incomplete_beta(df, v / (v + t * t))
}

/// Regularized incomplete beta function I_x(df/2, 1/2).
fn incomplete_beta(df: usize, x: f64) -> f64 {
    if x <= 0.0 || x >= 1.0 {
        return x.clamp(0.0, 1.0);
    }
    let (a, b) = (df as f64 / 2.0, 0.5);
    let ln_front = ln_gamma_half(df + 1) - ln_gamma_half(df) - ln_gamma_half(1)
        + a * x.ln()
        + b * (1.0 - x).ln();
    let front = ln_front.exp();
    // The fraction converges fast only on one side of the mean; use the symmetry on the other.
    if x < (a + 1.0) / (a + b + 2.0) {
        front * beta_fraction(a, b, x) / a
    } else {
        1.0 - front * beta_fraction(b, a, 1.0 - x) / b
    }
}

/// Continued fraction for the incomplete beta function, evaluated with Lentz's method.
fn beta_fraction(a: f64, b: f64, x: f64) -> f64 {
    const TINY: f64 = 1e-300;
    let guard = |v: f64| if v.abs() < TINY { TINY } else { v };
    let mut c = 1.0;
    let mut d = 1.0 / guard(1.0 - (a + b) * x / (a + 1.0));
    let mut h = d;
    for m in 1..=500 {
        let m = f64::from(m);
        let even = m * (b - m) * x / ((a + 2.0 * m - 1.0) * (a + 2.0 * m));
        let odd = -(a + m) * (a + b + m) * x / ((a + 2.0 * m) * (a + 2.0 * m + 1.0));
        let mut step = 1.0;
        for term in [even, odd] {
            d = 1.0 / guard(1.0 + term * d);
            c = guard(1.0 + term / c);
            step = c * d;
            h *= step;
        }
        if (step - 1.0).abs() < 1e-15 {
            break;
        }
    }
    h
}

/// ln Γ(k / 2), exact up to rounding: Γ(x + 1) = x Γ(x), Γ(1) = 1, Γ(1/2) = √π.
fn ln_gamma_half(k: usize) -> f64 {
    let mut x = k as f64 / 2.0;
    let mut sum = 0.0;
    while x > 1.0 {
        x -= 1.0;
        sum += x.ln();
    }
    if x < 1.0 {
        sum += std::f64::consts::PI.ln() / 2.0;
    }
    sum
}
