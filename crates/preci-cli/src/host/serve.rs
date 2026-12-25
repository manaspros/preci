//! `preci host run`: take jobs from the queue and run them, until someone stops it.
//!
//! Each job runner has a thread and a runtime of its own, because a run's future stays on one
//! thread. Dropping that future ends the process tree of every check in it, so that is how a job
//! ends when it is cancelled, when its lease is lost and when the host is stopped.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use preci_attest::dsse::Envelope;
use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, Platform, RunPredicate, RunResult,
};
use preci_client::host::{HostReport, Job};
use preci_client::{Client, ClientError};
use preci_core::config::{CheckKind, Where};
use preci_core::repo_name::RepoName;
use preci_core::report::{CheckStatus, Compliance, Failure};
use tokio::sync::watch;

use super::mirror::{self, Remotes};
use super::status::{Board, JobNote, now};
use super::submit::REFUSED;
use super::trust::{self, HostTrust};
use super::{Refusal, every, folder, short, shown, stop_asked};
use crate::pipeline::current_os;
use crate::resolve::resolve_approved;
use crate::verify::{ForHost, run_for_host};

/// How often an idle host asks for work. The server calls a host offline after a minute.
const CLAIM: Duration = Duration::from_secs(5);
/// The server gives a job to another host after 60 seconds without a beat.
const BEAT: Duration = Duration::from_secs(15);
/// How long a finished result waits for a server that is down.
const DELIVER: Duration = Duration::from_secs(10 * 60);

const DIGEST_CHARS: usize = 1600;
const FAILURES: usize = 20;

pub struct ServeOpts {
    pub jobs: usize,
    /// `owner/name=URL`, see [`Remotes`].
    pub remotes: Vec<String>,
    pub once: bool,
}

struct Host {
    client: Arc<Client>,
    server: String,
    folder: PathBuf,
    remotes: Remotes,
    board: Board,
    once: bool,
    stop: watch::Receiver<bool>,
}

/// Serve until Ctrl+C. The caller has checked that a person trusted this server.
pub fn serve(client: Client, opts: &ServeOpts) -> Result<()> {
    let server = client.server().to_string();
    let remotes = Remotes::parse(&opts.remotes)?;
    let folder = folder(&server)?;
    let Some(board) = Board::open(&folder, &server)? else {
        bail!(
            "this computer already serves {server} in another terminal or service. For more jobs at a time, stop it and use `--jobs`. To see it, run `preci host status`"
        );
    };
    let (tell, stop) = watch::channel(false);
    let host = Arc::new(Host {
        client: Arc::new(client),
        server,
        folder,
        remotes,
        board,
        once: opts.once,
        stop,
    });
    // `--once` means one job, not one for each runner.
    let runners = if opts.once { 1 } else { opts.jobs.max(1) };
    let threads = (0..runners)
        .map(|slot| {
            let host = Arc::clone(&host);
            std::thread::Builder::new()
                .name(format!("job runner {slot}"))
                .spawn(move || crate::cmd::runtime().block_on(host.take_jobs(slot)))
                .context("could not start a thread")
        })
        .collect::<Result<Vec<_>>>()?;
    let finished = async {
        while !threads.iter().all(std::thread::JoinHandle::is_finished) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    crate::cmd::runtime().block_on(async {
        tokio::select! {
            () = finished => {}
            () = stop_asked() => println!("preci: stopping. Running checks are ended, and their jobs go back to the queue."),
        }
    });
    let _ = tell.send(true);
    let mut result = Ok(());
    for thread in threads {
        let ended = thread
            .join()
            .unwrap_or_else(|_| Err(anyhow!("a job runner crashed. Run `preci doctor`")));
        result = result.and(ended);
    }
    result
}

/// What came out of a job, for the server.
struct Answer {
    envelope: Envelope,
    report: HostReport,
    how: String,
    logs: Option<String>,
}

/// What the server says to a host that was suspended, taken away or revoked. It takes no result of
/// such a host.
const NO_HOST_ANY_MORE: [&str; 3] = ["host_inactive", "not_a_host", "not_logged_in"];

/// The task that beats for a job. It ends with the job.
struct Beats(tokio::task::JoinHandle<String>);

impl Drop for Beats {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Host {
    async fn stopped(&self) {
        let mut stop = self.stop.clone();
        // An error means that `serve` is gone.
        let _ = stop.wait_for(|stop| *stop).await;
    }

    async fn take_jobs(self: &Arc<Self>, slot: usize) -> Result<()> {
        let mut quiet_about: Option<String> = None;
        loop {
            blocking(|| mirror::sweep(&self.folder, slot));
            let claimed = blocking(|| self.client.claim_host_job(current_os()));
            if !matches!(claimed, Err(ClientError::Unreachable)) {
                self.board.change(|s| s.heard_at = Some(now()));
            }
            let mut wait = every(CLAIM);
            match claimed {
                Ok(job) => {
                    if quiet_about.take().is_some() {
                        println!("preci: the org server answers again");
                    }
                    if let Some(job) = job {
                        let ended = tokio::select! {
                            () = self.work(&job, slot) => true,
                            () = self.stopped() => false,
                        };
                        // Also for the last job: with `--once` or a stop there is no next turn.
                        blocking(|| mirror::sweep(&self.folder, slot));
                        if !ended {
                            self.forget(&job);
                            return Ok(());
                        }
                        if self.once {
                            return Ok(());
                        }
                        // There may be more.
                        wait = Duration::ZERO;
                    }
                }
                // Nothing that waiting could change.
                Err(
                    e @ (ClientError::NotLoggedIn | ClientError::BadUrl(_) | ClientError::Local(_)),
                ) => {
                    return Err(e.into());
                }
                Err(ClientError::Refused(m)) if m.error == "not_a_host" => {
                    return Err(ClientError::Refused(m).into());
                }
                // A server that restarts, or a host that has no repos yet.
                Err(e) => {
                    let said = e.to_string();
                    if quiet_about.as_ref() != Some(&said) {
                        eprintln!("preci: {said}\npreci: this host keeps asking.");
                        quiet_about = Some(said);
                    }
                }
            }
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = self.stopped() => return Ok(()),
            }
            if *self.stop.borrow() {
                return Ok(());
            }
        }
    }

    fn forget(&self, job: &Job) {
        self.board.change(|s| s.running.retain(|j| j.id != job.id));
    }

    async fn work(self: &Arc<Self>, job: &Job, slot: usize) {
        let mut note = JobNote {
            id: job.id,
            repo: job.repo.escape_debug().to_string(),
            commit: job.commit.escape_debug().to_string(),
            checks: job.checks.clone(),
            started_at: now(),
            ..JobNote::default()
        };
        let what = format!("job {}: {} {}", job.id, note.repo, short(&note.commit));
        println!("preci: {what} asks for {}", shown(&job.checks));
        self.board.started(&note);

        // A task of its own: a big checkout keeps this one busy for longer than a lease lasts.
        let mut beats = Beats(tokio::spawn(Arc::clone(self).beat(job.id)));
        let ended = tokio::select! {
            ended = self.run_and_deliver(job, slot) => ended,
            why = &mut beats.0 => Err(why.unwrap_or_else(|e| format!("was stopped: {e}"))),
        };
        drop(beats);
        match ended {
            Ok(answer) => {
                note.how = answer.how;
                note.logs = answer.logs;
            }
            Err(why) => note.how = why,
        }
        note.ended_at = Some(now());
        let logs = note.logs.as_ref();
        let logs = logs.map(|l| format!(", logs in {l}")).unwrap_or_default();
        println!("preci: {what} {}{logs}", note.how);
        self.board.ended(note);
    }

    /// Tell the server that the job goes on. Returns why it doesn't, when nobody wants it any more.
    async fn beat(self: Arc<Self>, id: i64) -> String {
        loop {
            tokio::time::sleep(every(BEAT)).await;
            match blocking(|| self.client.beat_host_job(id)) {
                Ok(true) => self.board.change(|s| s.heard_at = Some(now())),
                Ok(false) => {
                    return "was cancelled or given to another host, so it was stopped".into();
                }
                Err(ClientError::Refused(m)) if NO_HOST_ANY_MORE.contains(&m.error.as_str()) => {
                    return format!("was stopped: {}", m.message);
                }
                // The lease may outlive a short trouble. The result finds out.
                Err(_) => {}
            }
        }
    }

    async fn run_and_deliver(&self, job: &Job, slot: usize) -> Result<Answer, String> {
        let answer = match self.answer(job, slot).await {
            Ok(answer) => answer,
            Err(e) => return Err(format!("has no result: {e:#}")),
        };
        let give_up = Instant::now() + DELIVER;
        let mut told = false;
        loop {
            let sent = blocking(|| {
                self.client
                    .send_host_result(job.id, &answer.envelope, &answer.report)
            });
            match sent {
                Ok(()) => return Ok(answer),
                Err(e @ (ClientError::Unreachable | ClientError::Broken(_)))
                    if Instant::now() < give_up =>
                {
                    if !std::mem::replace(&mut told, true) {
                        eprintln!("preci: job {} waits to hand in its result: {e}", job.id);
                    }
                    tokio::time::sleep(every(CLAIM)).await;
                }
                Err(e) => return Err(format!("{}, but the result was not taken: {e}", answer.how)),
            }
        }
    }

    /// Run the job, or say why not. The outer error means that not even that can be signed.
    async fn answer(&self, job: &Job, slot: usize) -> Result<Answer> {
        let name = RepoName::parse(&job.repo)
            .ok_or_else(|| anyhow!("the server sent a repo name that is none"))?;
        let refusal = match self.run(job, &name, slot).await {
            Ok(Ok(answer)) => return Ok(answer),
            Ok(Err(Refusal(why))) => format!("{REFUSED}: {why}"),
            Err(e) => format!("the build host had a problem, so the checks have no result: {e:#}"),
        };
        let envelope = self
            .client
            .sign_run(&self.server, &name, &job.commit, &nothing_ran(job))?;
        let mut digest = refusal.clone();
        cut(&mut digest, DIGEST_CHARS);
        Ok(Answer {
            envelope,
            report: HostReport {
                digest,
                ..HostReport::default()
            },
            how: refusal,
            logs: None,
        })
    }

    async fn run(
        &self,
        job: &Job,
        name: &RepoName,
        slot: usize,
    ) -> Result<std::result::Result<Answer, Refusal>> {
        let refuse = |why: String| Ok(Err(Refusal(why)));
        // Read for each job, so that a new `preci host trust` counts at once.
        let Some(trust) = trust::load(&self.server)? else {
            return refuse(format!(
                "nobody trusts {} on this host any more. A person has to run this on the host: preci host trust {}",
                self.server, self.server
            ));
        };
        if let Err(refusal) = trust.check_repo(name) {
            return Ok(Err(refusal));
        }
        let seat = match mirror::fetch(&self.folder, &self.remotes, name, &job.commit, slot).await?
        {
            Ok(seat) => seat,
            Err(refusal) => return Ok(Err(refusal)),
        };
        // The laptop checks with the newest policy, and the server wants the same from both.
        crate::resolve::forget_policy();
        let resolved = match blocking(|| resolve_approved(&seat.repo)) {
            Ok(resolved) => resolved,
            Err(e) => return refuse(format!("{e:#}")),
        };
        if let Err(refusal) = blocking(|| trust.check_policy(&seat.repo, &resolved, name)) {
            return Ok(Err(refusal));
        }
        if let Err(refusal) = can_run(&resolved.config.checks, &job.checks) {
            return Ok(Err(refusal));
        }

        let run = run_for_host(
            &seat.repo,
            &job.commit,
            ForHost {
                client: Arc::clone(&self.client),
                resolved,
                repo: name.clone(),
                nonce: job.nonce.clone(),
                checks: job.checks.clone(),
                env: super::env::for_checks(),
            },
        )
        .await?;
        let report = &run.outcome.report;
        let Some(envelope) = run.envelope else {
            bail!("{}", run.why_not.unwrap_or_default());
        };
        let logs = report
            .checks
            .iter()
            .find(|c| !matches!(c.status, CheckStatus::Skipped(_)))
            .and_then(|c| c.log_path.parent())
            .map(|dir| dir.display().to_string());
        // Only the id: the folder has the name of whoever runs the host.
        let log_hint = logs
            .as_ref()
            .map(|_| format!("the full log is on the build host, in run {}", report.id.0))
            .unwrap_or_default();
        let mut digest = preci_digest::render_for_sending(report);
        cut(&mut digest, DIGEST_CHARS);
        let sent = preci_digest::for_sending(report);
        let failures = sent.checks.into_iter().flat_map(|c| c.failures);
        // The detail can quote lines of code.
        let failures = failures.map(|f| Failure { detail: None, ..f });
        Ok(Ok(Answer {
            envelope,
            how: report.checks_summary(),
            report: HostReport {
                digest,
                failures: failures.take(FAILURES).collect(),
                log_hint,
            },
            logs,
        }))
    }
}

/// Whether all of `wanted` are approved checks that this host can answer for.
fn can_run(
    approved: &indexmap::IndexMap<String, preci_core::config::CheckDef>,
    wanted: &[String],
) -> Result<(), Refusal> {
    let unknown: Vec<String> = wanted
        .iter()
        .filter(|name| !approved.contains_key(*name))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return Err(Refusal(format!(
            "neither the org policy nor `.preci.yml` on the default branch defines {}. A check has to be on the default branch before a build host runs it. To get it there, run `preci propose`",
            shown(&unknown)
        )));
    }
    let not_here = |why: &str, is: &dyn Fn(&preci_core::config::CheckDef) -> bool| {
        let names: Vec<String> = wanted
            .iter()
            .filter(|name| approved.get(*name).is_some_and(is))
            .cloned()
            .collect();
        match names.is_empty() {
            true => Ok(()),
            false => Err(Refusal(format!("{} {why}", shown(&names)))),
        }
    };
    not_here("runs in hosted CI only (`where: remote`)", &|def| {
        def.r#where == Where::Remote
    })?;
    // Without its base and its verdict an eval would count as passed when its tool exits with 0.
    not_here(
        "is an eval, and build hosts can't judge those yet",
        &|def| def.kind == CheckKind::Eval,
    )?;
    not_here("does not run on this host's operating system", &|def| {
        !def.os.is_empty() && !def.os.contains(&current_os())
    })
}

/// The statement of a refusal: not passed, and without a config, because none was run.
fn nothing_ran(job: &Job) -> RunPredicate {
    RunPredicate {
        nonce: job.nonce.clone(),
        device_id: String::new(),
        base_commit: String::new(),
        tree: String::new(),
        config_hash: String::new(),
        config_format: CONFIG_FORMAT,
        bundle_version: 0,
        compliance: Compliance::Unknown,
        result: RunResult::Failed,
        checks: job
            .checks
            .iter()
            .map(|name| CheckOutcome {
                name: name.clone(),
                status: Outcome::Skipped,
                required: true,
                duration_ms: 0,
                eval: None,
                quarantined: Vec::new(),
                toolchain: None,
            })
            .collect(),
        guard: Vec::new(),
        platform: Platform {
            os: current_os(),
            arch: std::env::consts::ARCH.to_string(),
            toolchain: Default::default(),
        },
        agent: None,
        preci_version: env!("CARGO_PKG_VERSION").to_string(),
        started_at: now(),
        finished_at: now(),
        host_runs: Vec::new(),
    }
}

fn blocking<T>(work: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(work)
}

fn cut(text: &mut String, chars: usize) {
    if let Some((end, _)) = text.char_indices().nth(chars) {
        text.truncate(end);
    }
}

/// What `preci host run` needs before it starts: `None` when nobody ran `preci host trust`.
pub fn trusted(server: &str) -> Result<Option<HostTrust>> {
    trust::load(server)
}
