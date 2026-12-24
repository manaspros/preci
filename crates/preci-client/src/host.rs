//! Asking the org server for a build host, and serving as one.
//!
//! What a server, or a host behind it, says is data here: names are checked by the caller, and
//! text is cleaned before it can reach a terminal.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use preci_attest::bundle::BundlePayload;
use preci_attest::dsse::Envelope;
use preci_attest::statement::{Outcome, RunPredicate, RunResult};
use preci_core::config::{HostReq, Os};
use preci_core::repo_name::RepoName;
use preci_core::report::Failure;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ureq::http::Method;

use crate::http::{ApiMessage, Client, ClientError, plain};

/// What a host says about its run besides the signed statement. Nothing here is proof.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostReport {
    /// At most 1600 characters.
    pub digest: String,
    /// At most 20.
    pub failures: Vec<Failure>,
    /// Where on the host the full log is.
    pub log_hint: String,
}

/// A job that this host was given. All of it is the server's word.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Job {
    pub id: i64,
    pub repo: String,
    pub commit: String,
    pub checks: Vec<String>,
    pub nonce: String,
}

/// How a job is doing, for the computer that asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    Queued,
    /// The host that has it.
    Running(String),
    Done {
        host: String,
        envelope: Box<Envelope>,
        report: HostReport,
    },
    /// There is no result. The code says why: `no_host` or `host_lost`.
    Failed(ApiMessage),
    Cancelled,
}

/// The policy the server has now, for a person to look at. No key was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offered {
    pub org: String,
    pub version: u64,
    /// The fingerprints of the keys that are said to have signed it.
    pub signers: Vec<String>,
}

/// What a statement says about a run, without looking at its signature.
pub fn unchecked(envelope: &Envelope) -> Option<(String, RunPredicate)> {
    let mut body: Value = serde_json::from_slice(&STANDARD.decode(&envelope.payload).ok()?).ok()?;
    let commit = body["subject"][0]["digest"]["gitCommit"].as_str()?.into();
    let predicate = serde_json::from_value(body["predicate"].take()).ok()?;
    Some((commit, predicate))
}

/// Whether this is a host's refusal: it started nothing, so there was no config either. A run whose
/// `setup` failed also skipped every check, but has the hash of its config.
pub fn is_refusal(run: &RunPredicate) -> bool {
    run.result == RunResult::Failed
        && run.config_hash.is_empty()
        && run.checks.iter().all(|c| c.status == Outcome::Skipped)
}

/// Text of several lines from another computer, without what could move the cursor.
fn plain_lines(text: &str) -> String {
    let lines: Vec<String> = text.lines().map(plain).collect();
    lines.join("\n")
}

fn odd_answer() -> ClientError {
    ClientError::Refused(ApiMessage {
        error: "bad_answer".into(),
        message: "its answer was not what this preci expects; one of the two may need an update"
            .into(),
        next: "preci doctor".into(),
    })
}

impl Client {
    // ---- for the computer that asks

    /// Put checks of `commit` in the queue. Returns the job's number.
    pub fn ask_host(
        &self,
        repo: &RepoName,
        commit: &str,
        checks: &[String],
        req: &HostReq,
        os: &[Os],
    ) -> Result<i64, ClientError> {
        #[derive(Deserialize)]
        struct Asked {
            id: i64,
        }
        let body = json!({
            "repo": repo.to_string(),
            "commit": commit,
            "checks": checks,
            "labels": req.labels,
            "os": os,
            "queue_seconds": req.queue_limit().as_secs().clamp(1, 24 * 3600),
        });
        let answer = self.call(Method::POST, "/api/v1/host-jobs", Some(&body))?;
        Ok(answer.json::<Asked>()?.id)
    }

    pub fn host_job(&self, id: i64) -> Result<JobState, ClientError> {
        #[derive(Deserialize)]
        struct Answer {
            state: String,
            host: Option<String>,
            result: Value,
        }
        #[derive(Deserialize)]
        struct Done {
            envelope: Envelope,
            report: HostReport,
        }
        let path = format!("/api/v1/host-jobs/{id}");
        let answer: Answer = self.call(Method::GET, &path, None)?.json()?;
        let host = plain(&answer.host.unwrap_or_default());
        Ok(match answer.state.as_str() {
            "queued" => JobState::Queued,
            "running" => JobState::Running(host),
            "cancelled" => JobState::Cancelled,
            "done" => {
                let done: Done = serde_json::from_value(answer.result).map_err(|_| odd_answer())?;
                JobState::Done {
                    host,
                    envelope: Box::new(done.envelope),
                    report: HostReport {
                        digest: plain_lines(&done.report.digest),
                        log_hint: plain(&done.report.log_hint),
                        failures: done.report.failures.into_iter().map(clean).collect(),
                    },
                }
            }
            "failed" => {
                let said = |name: &str| plain(answer.result[name].as_str().unwrap_or_default());
                JobState::Failed(ApiMessage {
                    error: said("error"),
                    message: said("message"),
                    next: said("next"),
                })
            }
            _ => return Err(odd_answer()),
        })
    }

    /// A job that has ended stays as it is.
    pub fn cancel_host_job(&self, id: i64) -> Result<(), ClientError> {
        let path = format!("/api/v1/host-jobs/{id}/cancel");
        self.call(Method::POST, &path, None).map(drop)
    }

    // ---- for a build host

    /// The next job for this host, if there is one.
    pub fn claim_host_job(&self, os: Os) -> Result<Option<Job>, ClientError> {
        let body = json!({"os": os, "arch": std::env::consts::ARCH});
        let answer = self.call(Method::POST, "/api/v1/host/claim", Some(&body))?;
        if answer.body.is_empty() {
            return Ok(None);
        }
        answer.json().map(Some)
    }

    /// Say that this host still works on the job. False: stop, nobody wants the result any more.
    pub fn beat_host_job(&self, id: i64) -> Result<bool, ClientError> {
        #[derive(Deserialize)]
        struct Beat {
            cancelled: bool,
        }
        let path = format!("/api/v1/host-jobs/{id}/beat");
        match self.call(Method::POST, &path, None) {
            Ok(answer) => Ok(!answer.json::<Beat>()?.cancelled),
            Err(ClientError::Refused(m)) if m.error == "not_your_job" => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn send_host_result(
        &self,
        id: i64,
        envelope: &Envelope,
        report: &HostReport,
    ) -> Result<(), ClientError> {
        let body = json!({"envelope": envelope, "report": report});
        let path = format!("/api/v1/host-jobs/{id}/result");
        self.call(Method::POST, &path, Some(&body)).map(drop)
    }

    /// The policy on the server, for a person to compare with what an admin says. `None` when there
    /// is none yet.
    pub fn offered_policy(&self) -> Result<Option<Offered>, ClientError> {
        let Some((envelope, _)) = self.latest_bundle()? else {
            return Ok(None);
        };
        let body = STANDARD
            .decode(&envelope.payload)
            .map_err(|_| odd_answer())?;
        let bundle: BundlePayload = serde_json::from_slice(&body).map_err(|_| odd_answer())?;
        Ok(Some(Offered {
            org: plain(&bundle.org),
            version: bundle.version,
            signers: envelope
                .signatures
                .iter()
                .map(|s| plain(&s.keyid))
                .collect(),
        }))
    }
}

fn clean(mut failure: Failure) -> Failure {
    failure.check = plain(&failure.check);
    failure.message = plain_lines(&failure.message);
    failure.fingerprint = plain(&failure.fingerprint);
    failure.test_id = failure.test_id.as_deref().map(plain);
    failure.file = failure.file.as_deref().map(plain);
    failure.detail = failure.detail.as_deref().map(plain_lines);
    failure
}
