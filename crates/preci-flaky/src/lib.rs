//! Failure fingerprints and flaky-test history.
//!
//! A fingerprint identifies "the same failure" across runs by hashing the test,
//! kind, file and a noise-stripped first line of the message. `History` records
//! outcomes per fingerprint and input hash in `index.db` and classifies new
//! failures as new, already failing at the base commit, or flaky.

mod history;
mod normalize;

pub use history::{History, Summary};
pub use normalize::{fingerprint, normalize};
