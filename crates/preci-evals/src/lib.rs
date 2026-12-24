//! Judges evals: reads what an eval tool wrote, pairs the cases of the change with those of the
//! base branch, and says whether the score dropped. No processes and no network.

pub mod compare;
pub mod stats;
pub mod tools;

pub use compare::{Comparison, MIN_PAIRS, compare, incomplete_reason};
pub use tools::{EvalError, Prepared, prepare, read_trial};

/// The score of one case in one trial.
#[derive(Debug, Clone, PartialEq)]
pub struct CaseScore {
    pub id: String,
    /// SHA-256 of what the case asks. Two cases are compared only when this is equal too.
    pub input_hash: String,
    /// 0.0..=1.0
    pub score: f64,
}

/// One run of the eval tool.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Trial {
    pub cases: Vec<CaseScore>,
    /// Why this trial can't be trusted as a whole, if it can't.
    pub incomplete: Option<String>,
    /// Tokens the tool says it used: a lower bound, for noticing calls that went past the meter.
    /// A tool that reports only money spent counts as 1.
    pub reported_tokens: Option<u64>,
}
