//! What one run of the checks found, as an in-toto Statement v1:
//! <https://github.com/in-toto/attestation/blob/main/spec/v1/statement.md>

use std::collections::BTreeMap;

use preci_core::config::Os;
use preci_core::report::{Compliance, EvalResult, GuardFlag};
use serde::{Deserialize, Serialize};

use crate::dsse::{self, Envelope, VerifyError};
use crate::keys::{PublicKey, SecretKey};

pub const RUN_TYPE: &str = "application/vnd.in-toto+json";
pub const PREDICATE_TYPE: &str = "https://github.com/manaspros/preci/attestation/run/v1";
/// Raised when the same config starts to hash differently, so that a version difference is not
/// mistaken for a local edit.
pub const CONFIG_FORMAT: u32 = 1;

const STATEMENT_TYPE: &str = "https://in-toto.io/Statement/v1";
const COMMIT_DIGEST: &str = "gitCommit";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPredicate {
    pub nonce: String,
    pub device_id: String,
    pub base_commit: String,
    pub tree: String,
    pub config_hash: String,
    /// The signer's [`CONFIG_FORMAT`]. Other values open fine: the reader compares.
    pub config_format: u32,
    pub bundle_version: u64,
    pub compliance: Compliance,
    pub result: RunResult,
    pub checks: Vec<CheckOutcome>,
    /// Always without message text once signed, see [`sign_run`].
    pub guard: Vec<GuardFlag>,
    pub platform: Platform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub preci_version: String,
    /// Unix seconds, by the clock of the machine that ran the checks.
    pub started_at: i64,
    pub finished_at: i64,
    /// What build hosts found: statements like this one, each signed by its host's own key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_runs: Vec<Envelope>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum RunResult {
    Passed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckOutcome {
    pub name: String,
    pub status: Outcome,
    pub required: bool,
    pub duration_ms: u64,
    /// What a `kind: eval` check measured. Without case names once signed, see [`sign_run`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval: Option<EvalResult>,
    /// Failed tests that the org's quarantine file is said to excuse.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quarantined: Vec<String>,
    /// The tool versions in this check's folder and with its variables. `None` when they are not
    /// known: a result of an older preci, or a check that sets `PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Passed,
    Failed,
    TimedOut,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platform {
    pub os: Os,
    pub arch: String,
    /// The versions at the top of the repo, for information. What a check ran with is in
    /// [`CheckOutcome::toolchain`].
    pub toolchain: BTreeMap<String, String>,
}

/// A run statement whose signature was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStatement {
    pub repo: String,
    pub commit: String,
    pub predicate: RunPredicate,
}

#[derive(Serialize, Deserialize)]
struct Statement<P> {
    #[serde(rename = "_type")]
    statement_type: String,
    subject: Vec<Subject>,
    #[serde(rename = "predicateType")]
    predicate_type: String,
    predicate: P,
}

#[derive(Serialize, Deserialize)]
struct Subject {
    name: String,
    digest: BTreeMap<String, String>,
}

/// Sign what a run of `commit` in `repo` found.
///
/// The messages of guard flags are left out: they can quote source code, which never leaves the
/// machine. Rule, file and line stay. So are the case names and the reason of an eval, which can
/// quote prompts.
pub fn sign_run(repo: &str, commit: &str, p: &RunPredicate, key: &SecretKey) -> Envelope {
    let mut predicate = p.clone();
    for flag in &mut predicate.guard {
        flag.message.clear();
    }
    for eval in predicate.checks.iter_mut().filter_map(|c| c.eval.as_mut()) {
        eval.worst.clear();
        eval.why.clear();
    }
    let statement = Statement {
        statement_type: STATEMENT_TYPE.to_string(),
        subject: vec![Subject {
            name: repo.to_string(),
            digest: BTreeMap::from([(COMMIT_DIGEST.to_string(), commit.to_string())]),
        }],
        predicate_type: PREDICATE_TYPE.to_string(),
        predicate,
    };
    let body = serde_json::to_vec(&statement).expect("a statement has only string keys");
    dsse::sign(RUN_TYPE, &body, key)
}

/// Check the signature with the device's `key`, then read the statement.
///
/// Whether the nonce, repo, commit, tree and config are the expected ones is for the caller to
/// judge.
pub fn open_run(env: &Envelope, key: &PublicKey) -> Result<RunStatement, VerifyError> {
    let body = dsse::verify(env, RUN_TYPE, std::slice::from_ref(key))?;
    let malformed = |what: &str| VerifyError::Format(what.to_string());
    // The types come first: another type of statement has another predicate.
    let raw: Statement<serde_json::Value> =
        serde_json::from_slice(&body).map_err(|e| malformed(&e.to_string()))?;
    if raw.statement_type != STATEMENT_TYPE {
        return Err(malformed("it is not an in-toto v1 statement"));
    }
    if raw.predicate_type != PREDICATE_TYPE {
        return Err(malformed("it is not the statement of a preci run"));
    }
    let Ok([mut subject]) = <[Subject; 1]>::try_from(raw.subject) else {
        return Err(malformed("it must be about exactly one commit"));
    };
    let commit = subject
        .digest
        .remove(COMMIT_DIGEST)
        .ok_or_else(|| malformed("it does not name a git commit"))?;
    let predicate = serde_json::from_value(raw.predicate).map_err(|e| malformed(&e.to_string()))?;
    Ok(RunStatement {
        repo: subject.name,
        commit,
        predicate,
    })
}
