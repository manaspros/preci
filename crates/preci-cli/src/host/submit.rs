//! Asking for a build host from a laptop.
//!
//! The commit reaches the host through the repo's own remote: it is pushed to one ref,
//! `refs/preci/host/<commit>`, which is deleted afterwards. A record next to the repo's other state
//! says so before the push, so that the next run can clean up after one that was killed.

use preci_core::proc::{Held, Input};
use std::fs::File;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use preci_attest::dsse::Envelope;
use preci_attest::statement::{Outcome, RunResult};
use preci_client::host::{HostReport, JobState, is_refusal, unchecked};
use preci_client::{Client, ClientError};
use preci_core::config::{HostReq, Os};
use preci_core::git::Repo;
use preci_core::lock::LockFile;
use preci_core::paths::PreciPaths;
use preci_core::repo_name::RepoName;
use preci_core::report::count_of;
use serde::{Deserialize, Serialize};

use super::mirror::{host_ref, is_commit, output};
use super::{every, short, stop_asked};

/// How often to ask how the job is doing.
const POLL: Duration = Duration::from_secs(3);
/// How long the server may be gone, for a restart, before preci gives up.
const PATIENCE: Duration = Duration::from_secs(120);

pub struct HostAsk<'a> {
    /// Where the commit is. Its state folder holds the record of the pushed ref.
    pub repo: &'a Repo,
    pub name: RepoName,
    pub commit: &'a str,
    pub checks: Vec<String>,
    pub req: HostReq,
    /// Empty: any.
    pub os: Vec<Os>,
}

/// A host ran the checks. They may have failed.
#[derive(Debug, Clone)]
pub struct HostDone {
    /// Signed by the host. The server checked it; this computer can't, it doesn't know the key.
    pub envelope: Envelope,
    pub report: HostReport,
    pub host: String,
}

/// Why there is no result. This never means that a test failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostFailure {
    /// No host was free in time.
    #[error("{0}")]
    NoHost(String),
    /// The host went away, or the job was cancelled.
    #[error("{0}")]
    Lost(String),
    /// Nothing was run: this computer, the server or the host said no.
    #[error("{0}")]
    Refused(String),
    #[error(
        "the org server could not be reached, so no build host ran the checks. Check your network, then run `preci doctor`"
    )]
    Unreachable,
}

/// Have a build host run checks of a commit, and wait for it.
///
/// Says on stderr that the commit goes to the remote, before it does. Needs a multi-threaded tokio
/// runtime. Ctrl+C cancels the job, deletes the ref and ends the process with exit code 130.
pub async fn run_on_host(client: &Client, ask: &HostAsk<'_>) -> Result<HostDone, HostFailure> {
    if !is_commit(ask.commit) {
        return Err(HostFailure::Refused(format!(
            "`{}` is not a full commit id, so nothing was sent to a build host. Run `git rev-parse HEAD` to see one",
            ask.commit.escape_debug()
        )));
    }
    sweep(client, ask.repo).await;
    nothing_uncommitted(ask).await?;
    let remote = remote_of(ask).await?;
    let mut sent = Sent::lock(client, ask, remote).await?;
    let done = tokio::select! {
        done = sent.run(ask) => Some(done),
        () = stop_asked() => None,
    };
    sent.clean_up();
    match done {
        Some(done) => done,
        None => {
            eprintln!("preci: stopped. The build host was told to stop too.");
            std::process::exit(130)
        }
    }
}

// --- before the push -----------------------------------------------------------------------------

/// A host sees commits only, so with uncommitted changes it would check something else.
async fn nothing_uncommitted(ask: &HostAsk<'_>) -> Result<(), HostFailure> {
    // The clean copy of a verified run holds the commit, and its checks may add files to it.
    let ours = crate::verify::worktree::folder_of(ask.repo)
        .is_ok_and(|home| ask.repo.root.starts_with(home));
    if ours {
        return Ok(());
    }
    let mut cmd = ask.repo.command();
    cmd.args(["-c", "core.fsmonitor=false"]).args([
        "status",
        "--porcelain",
        "--untracked-files=normal",
    ]);
    let changed = local_git(cmd, "look for uncommitted changes").await?;
    let head = ask.repo.head().unwrap_or_default();
    if changed.is_empty() && head == ask.commit {
        return Ok(());
    }
    Err(HostFailure::Refused(match changed.is_empty() {
        false => "Commit your changes first: a build host only sees commits, so nothing was sent. To see what is not committed, run `git status`".into(),
        true => format!(
            "HEAD is no longer {}, so nothing was sent to a build host. Run `preci verify` again",
            short(ask.commit)
        ),
    }))
}

async fn local_git(cmd: Command, what: &str) -> Result<String, HostFailure> {
    match output(cmd).await {
        Ok(Ok(said)) => Ok(said),
        Ok(Err(why)) => Err(HostFailure::Refused(format!(
            "git could not {what}, so nothing was sent to a build host: {why}. Run `git status`"
        ))),
        Err(e) => Err(HostFailure::Refused(format!("{e:#}"))),
    }
}

/// The remote that is `ask.name`, `origin` before others.
async fn remote_of(ask: &HostAsk<'_>) -> Result<String, HostFailure> {
    let mut cmd = ask.repo.command();
    cmd.arg("remote");
    let said = local_git(cmd, "list the remotes").await?;
    let mut remotes: Vec<&str> = said.lines().filter(|r| !r.starts_with('-')).collect();
    remotes.sort_by_key(|r| *r != "origin");
    let is_it = |remote: &&&str| {
        RepoName::of_remote(ask.repo, remote).is_some_and(|name| {
            // An alias from someone's SSH config has no dot, see `resolve::without_alias`.
            name == ask.name || (!name.host().contains('.') && name.slug() == ask.name.slug())
        })
    };
    match remotes.iter().find(is_it) {
        Some(remote) => Ok((*remote).to_string()),
        None => Err(HostFailure::Refused(format!(
            "none of this repo's remotes is {}, so a build host could not get the commit from it, and nothing was sent. Run `git remote -v` to see them",
            ask.name
        ))),
    }
}

// --- the pushed ref ------------------------------------------------------------------------------

/// What was, or is about to be, left on the remote.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    remote: String,
    commit: String,
    server: String,
    job: Option<i64>,
}

fn folder(repo: &Repo) -> PathBuf {
    PreciPaths::for_repo(repo).state.join("host-refs")
}

/// One use of a host. While it lives no other preci uses the same ref; when it goes, so do the ref
/// and the job.
struct Sent<'a> {
    client: &'a Client,
    repo: &'a Repo,
    record: Record,
    file: PathBuf,
    /// The record is on disk, so there can be something to clean up.
    noted: bool,
    /// The job has ended by itself.
    ended: bool,
    _lock: LockFile,
}

impl Drop for Sent<'_> {
    fn drop(&mut self) {
        self.clean_up();
    }
}

impl<'a> Sent<'a> {
    async fn lock(
        client: &'a Client,
        ask: &HostAsk<'a>,
        remote: String,
    ) -> Result<Sent<'a>, HostFailure> {
        let file = folder(ask.repo).join(format!("{}.json", ask.commit));
        let mut told = false;
        let lock = loop {
            match try_lock(&file) {
                Ok(Some(lock)) => break lock,
                Ok(None) => {
                    if !told {
                        eprintln!("preci: waiting for another run of this commit on a build host");
                        told = true;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => return Err(not_noted(&file, &e)),
            }
        };
        Ok(Sent {
            client,
            repo: ask.repo,
            record: Record {
                remote,
                commit: ask.commit.to_string(),
                server: client.server().to_string(),
                job: None,
            },
            file,
            noted: false,
            ended: false,
            _lock: lock,
        })
    }

    fn note(&mut self) -> Result<(), HostFailure> {
        let text = serde_json::to_vec_pretty(&self.record).expect("a record is plain JSON");
        preci_core::atomic::write(&self.file, text).map_err(|e| not_noted(&self.file, &e))?;
        self.noted = true;
        Ok(())
    }

    async fn run(&mut self, ask: &HostAsk<'_>) -> Result<HostDone, HostFailure> {
        let own = host_ref(ask.commit);
        eprintln!(
            "preci: a build host runs {}, so commit {} goes to the remote `{}` ({}) now, as {own}. That ref is deleted afterwards, but the remote may keep the commit.",
            count_of(ask.checks.len(), "check"),
            short(ask.commit),
            self.record.remote,
            ask.name,
        );
        // Before the push: a crash right after it must leave a trace.
        self.note()?;
        let mut cmd = quiet_push(self.repo);
        cmd.args(["--", &self.record.remote])
            .arg(format!("{}:{own}", ask.commit));
        match output(cmd).await {
            Ok(Ok(_)) => {}
            Ok(Err(why)) => {
                return Err(HostFailure::Refused(format!(
                    "git could not push {own} to `{}`, so no build host ran anything: {why}. To see why, run `git push --dry-run {} {}:{own}`",
                    self.record.remote, self.record.remote, ask.commit
                )));
            }
            Err(e) => return Err(HostFailure::Refused(format!("{e:#}"))),
        }

        let id = blocking(|| {
            self.client
                .ask_host(&ask.name, ask.commit, &ask.checks, &ask.req, &ask.os)
        })
        .map_err(refused_by_server)?;
        self.record.job = Some(id);
        // Not fatal: the job ends by itself, too.
        let _ = self.note();
        self.wait(ask, id).await
    }

    async fn wait(&mut self, ask: &HostAsk<'_>, id: i64) -> Result<HostDone, HostFailure> {
        let mut heard = Instant::now();
        let mut on: Option<String> = None;
        loop {
            let state = match blocking(|| self.client.host_job(id)) {
                Ok(state) => state,
                Err(ClientError::Unreachable | ClientError::Broken(_))
                    if heard.elapsed() < PATIENCE =>
                {
                    tokio::time::sleep(poll()).await;
                    continue;
                }
                Err(e) => return Err(refused_by_server(e)),
            };
            heard = Instant::now();
            self.ended = !matches!(state, JobState::Queued | JobState::Running(_));
            match state {
                JobState::Queued => {}
                JobState::Running(host) => {
                    if on.as_ref() != Some(&host) {
                        eprintln!(
                            "preci: the build host {host:?} runs {}",
                            ask.checks.join(", ")
                        );
                        on = Some(host);
                    }
                }
                JobState::Done {
                    host,
                    envelope,
                    report,
                } => return judge(ask, host, *envelope, report),
                JobState::Failed(m) => {
                    let said = format!("{} Next: {}", m.message, m.next);
                    return Err(match m.error.as_str() {
                        "no_host" => HostFailure::NoHost(said),
                        _ => HostFailure::Lost(said),
                    });
                }
                JobState::Cancelled => {
                    return Err(HostFailure::Lost(
                        "the job on the build host was cancelled, so it has no result. Run `preci verify` again".into(),
                    ));
                }
            }
            tokio::time::sleep(poll()).await;
        }
    }

    /// Cancel the job if it still goes on, and delete the ref. What can't be done now is left to
    /// [`sweep`].
    fn clean_up(&mut self) {
        if !std::mem::take(&mut self.noted) {
            return;
        }
        if self.ended {
            self.record.job = None;
        }
        if undo(self.client, self.repo, &self.record) {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

fn not_noted(file: &std::path::Path, e: &std::io::Error) -> HostFailure {
    HostFailure::Refused(format!(
        "could not write {}: {e}. Nothing was sent to a build host. Check that the folder is writable, then run `preci doctor`",
        file.display()
    ))
}

fn try_lock(file: &std::path::Path) -> std::io::Result<Option<LockFile>> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file.with_extension("lock"))?;
    let lock = LockFile::new(lock);
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// `git push` of exactly what is named: no hooks, no tags, no submodules, no questions.
fn quiet_push(repo: &Repo) -> Command {
    let mut cmd = repo.command();
    for setting in [
        "core.hooksPath=/dev/null",
        "push.followTags=false",
        "push.recurseSubmodules=no",
    ] {
        cmd.args(["-c", setting]);
    }
    cmd.args(["push", "--quiet", "--no-verify"]);
    cmd.env("LC_ALL", "C").env("GIT_TERMINAL_PROMPT", "0");
    // It runs inside `preci run` and the hooks, where no window may wait for a login.
    cmd.env("GCM_INTERACTIVE", "never");
    cmd
}

/// Whether nothing is left on the remote or in the queue.
fn undo(client: &Client, repo: &Repo, record: &Record) -> bool {
    // The record is a file that others can write too.
    if !is_commit(&record.commit) || record.remote.starts_with('-') {
        return true;
    }
    if let Some(job) = record.job
        && record.server == client.server()
    {
        let _ = client.cancel_host_job(job);
    }
    let own = host_ref(&record.commit);
    let mut cmd = quiet_push(repo);
    // Only if it still is what preci pushed.
    cmd.arg(format!("--force-with-lease={own}:{}", record.commit))
        .args(["--", &record.remote])
        .arg(format!(":{own}"));
    let gone = |said: &str| {
        ["remote ref does not exist", "stale info"]
            .iter()
            .any(|m| said.contains(m))
    };
    match cmd
        .stdin(std::process::Stdio::null())
        .held_output(Input::Nothing)
    {
        Ok(out) => out.status.success() || gone(&String::from_utf8_lossy(&out.stderr)),
        Err(_) => false,
    }
}

/// Clean up after runs that were killed.
async fn sweep(client: &Client, repo: &Repo) {
    let entries = std::fs::read_dir(folder(repo))
        .into_iter()
        .flatten()
        .flatten();
    for file in entries.map(|e| e.path()) {
        if file.extension().is_none_or(|e| e != "json") {
            continue;
        }
        // Locked: that run is still going.
        let Ok(Some(_lock)) = try_lock(&file) else {
            continue;
        };
        let record = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Record>(&b).ok());
        if record.is_none_or(|r| blocking(|| undo(client, repo, &r))) {
            let _ = std::fs::remove_file(&file);
        }
    }
}

// --- the answer ----------------------------------------------------------------------------------

fn blocking<T>(work: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(work)
}

fn poll() -> Duration {
    every(POLL)
}

fn refused_by_server(e: ClientError) -> HostFailure {
    match e {
        ClientError::Unreachable => HostFailure::Unreachable,
        e => HostFailure::Refused(format!("no build host ran the checks: {e}")),
    }
}

fn judge(
    ask: &HostAsk<'_>,
    host: String,
    envelope: Envelope,
    report: HostReport,
) -> Result<HostDone, HostFailure> {
    let odd = |what: &str| {
        Err(HostFailure::Lost(format!(
            "the build host {host:?} sent a result {what}, so it does not count. Update preci on the host, then run `preci verify` again"
        )))
    };
    let Some((commit, run)) = unchecked(&envelope) else {
        return odd("that can't be read");
    };
    if commit != ask.commit {
        return odd("for another commit");
    }
    if is_refusal(&run) {
        return Err(HostFailure::Refused(match report.digest.is_empty() {
            true => format!("{REFUSED}. It gave no reason"),
            false => report.digest,
        }));
    }
    let named = |name: &String| run.checks.iter().any(|c| c.name == *name);
    if run.checks.len() != ask.checks.len() || !ask.checks.iter().all(named) {
        return odd("for other checks");
    }
    if run.result == RunResult::Passed && run.checks.iter().any(|c| c.status != Outcome::Passed) {
        return odd("that contradicts itself");
    }
    Ok(HostDone {
        envelope,
        report,
        host,
    })
}

/// How every refusal of a host starts.
pub(super) const REFUSED: &str = "the build host refused, and nothing was run";

#[cfg(test)]
mod credential_tests {
    use super::*;

    #[test]
    fn the_push_to_a_build_host_asks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init(dir.path());
        let push = quiet_push(&repo);
        let never = Some(std::ffi::OsStr::new("never"));
        assert!(
            push.get_envs()
                .any(|(n, v)| n == "GCM_INTERACTIVE" && v == never)
        );
    }

    fn init(dir: &std::path::Path) -> Repo {
        let mut git = preci_core::proc::command("git");
        git.args(["init", "-q"]).arg(dir);
        assert!(git.held_output(Input::Nothing).unwrap().status.success());
        Repo::discover(dir).unwrap().unwrap()
    }
}
