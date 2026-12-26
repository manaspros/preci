//! Signed results waiting to be sent.
//!
//! A result counts only for a commit the remote has, and at the time of the run it often has not
//! been pushed. It is saved as `<repo state>/outbox/<commit>.json`, and a background process waits
//! for the push. One that could not be sent stays there with the reason, for `preci status`.

use preci_core::proc::{Held, Input};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use preci_attest::dsse::Envelope;
use preci_client::{Client, ClientError};
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::proc::command;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::cmd::signoff::{POLL_FOR, ls_remote, poll_interval};

/// The server takes a result for an hour. Older ones are kept for a while only to say what
/// happened.
const KEEP_SECONDS: i64 = 24 * 3600;

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    commit: String,
    server: String,
    envelope: Envelope,
    /// The short digest shown on the pull request.
    digest: String,
    saved_at: i64,
    /// Why it was not sent, or not accepted.
    problem: Option<String>,
}

fn folder(repo: &Repo) -> PathBuf {
    PreciPaths::for_repo(repo).state.join("outbox")
}

fn file(repo: &Repo, commit: &str) -> PathBuf {
    folder(repo).join(format!("{commit}.json"))
}

fn read(path: &Path) -> Option<Entry> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write(path: &Path, entry: &Entry) -> Result<()> {
    preci_core::atomic::write(path, serde_json::to_vec_pretty(entry)?).map_err(|e| {
        anyhow!(
            "could not write {}: {e}. Check that the folder is writable",
            path.display()
        )
    })
}

pub(super) fn save(
    repo: &Repo,
    commit: &str,
    server: &str,
    envelope: Envelope,
    digest: String,
) -> Result<()> {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    for old in std::fs::read_dir(folder(repo))
        .into_iter()
        .flatten()
        .flatten()
    {
        if read(&old.path()).is_some_and(|e| now - e.saved_at > KEEP_SECONDS) {
            let _ = std::fs::remove_file(old.path());
        }
    }
    let entry = Entry {
        commit: commit.to_string(),
        server: server.to_string(),
        envelope,
        digest,
        saved_at: now,
        problem: None,
    };
    write(&file(repo, commit), &entry)
}

/// Why the result for `commit` is not on the server, if one was saved and that has failed.
pub(crate) fn problem(repo: &Repo, commit: &str) -> Option<String> {
    read(&file(repo, commit))?.problem
}

/// What became of a saved result.
pub(crate) enum Sent {
    Accepted(Option<String>),
    /// It stays in the outbox with this reason.
    Not(String),
    /// Another process has sent it, or it was dropped.
    Gone,
}

/// Send the result for `commit`, trying again for up to `patience` while the server can't be
/// reached.
pub(crate) fn send(repo: &Repo, commit: &str, patience: Duration) -> Sent {
    let path = file(repo, commit);
    let give_up = Instant::now() + patience;
    // Two senders for one commit would use up its nonce twice.
    let _lock = preci_client::state::lock(&folder(repo).join("sending"));
    let Some(mut entry) = read(&path) else {
        return Sent::Gone;
    };
    let answer = loop {
        let answer = Client::for_server(&entry.server)
            .and_then(|c| c.submit(&entry.envelope, &entry.digest));
        if !matches!(answer, Err(ClientError::Unreachable)) || Instant::now() >= give_up {
            break answer;
        }
        std::thread::sleep(poll_interval());
    };
    // A later run may have saved a newer result for this commit in the meantime.
    let still_mine = || read(&path).is_some_and(|now| now.envelope == entry.envelope);
    let problem = match answer {
        Ok(s) if s.accepted => {
            if still_mine() {
                let _ = std::fs::remove_file(&path);
            }
            return Sent::Accepted(s.url);
        }
        Ok(s) => format!("not accepted: {}", s.reason.unwrap_or_default()),
        Err(e) => format!("not sent: {e}"),
    };
    if still_mine() {
        entry.problem = Some(problem.clone());
        let _ = write(&path, &entry);
    }
    Sent::Not(problem)
}

/// How long a background sender waits for the push, and then for the server.
fn patience() -> Duration {
    // Test hook (debug builds only, R7).
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("PRECI_TEST_POLL_FOR_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    POLL_FOR
}

/// Wait until `remote` (any remote when `None`) has `commit`, then send its result. A commit that
/// was amended or never arrives has nothing to say to anyone: its result is dropped.
pub(crate) fn deliver(repo: &Repo, commit: &str, remote: Option<&str>) -> Result<(), String> {
    let give_up = Instant::now() + patience();
    loop {
        let there = is_pushed(repo, commit, remote);
        if there == Some(true) {
            break;
        }
        let late = Instant::now() >= give_up;
        if in_use(repo, commit) == Some(false) || (late && there == Some(false)) {
            let _ = std::fs::remove_file(file(repo, commit));
            return Ok(());
        }
        if late {
            let why = "not sent: git could not ask the remote whether it has the commit. Check your network, then run `preci verify`.";
            let path = file(repo, commit);
            if let Some(mut entry) = read(&path) {
                entry.problem = Some(why.to_string());
                write(&path, &entry).map_err(|e| format!("{e:#}"))?;
            }
            return Err(why.to_string());
        }
        std::thread::sleep(poll_interval());
    }
    match send(repo, commit, patience()) {
        Sent::Not(problem) => Err(problem),
        Sent::Accepted(_) | Sent::Gone => Ok(()),
    }
}

/// Whether a remote has `commit`. `None` when none could be asked.
pub(crate) fn is_pushed(repo: &Repo, commit: &str, remote: Option<&str>) -> Option<bool> {
    // git notes a push in the remote-tracking branches, where later pushes don't hide it.
    let tracking = match remote {
        Some(remote) => format!("refs/remotes/{remote}"),
        None => "refs/remotes".into(),
    };
    if any_ref(repo, commit, &tracking) == Some(true) {
        return Some(true);
    }
    let remotes = match remote {
        Some(remote) => vec![remote.to_string()],
        None => lines(repo, &["remote"])?,
    };
    let mut answered = remotes.is_empty();
    for remote in &remotes {
        if let Some(refs) = ls_remote(repo, remote) {
            if refs.lines().any(|l| l.starts_with(commit)) {
                return Some(true);
            }
            answered = true;
        }
    }
    answered.then_some(false)
}

/// Whether `commit` is still part of `HEAD` or a branch here. An amended one is not. `None` when
/// git can't tell.
fn in_use(repo: &Repo, commit: &str) -> Option<bool> {
    let in_head = repo.merge_base(commit).ok();
    let in_head = in_head.map(|base| base.as_deref() == Some(commit));
    if in_head == Some(true) {
        return in_head;
    }
    match any_ref(repo, commit, "refs/heads")? {
        true => Some(true),
        false => in_head,
    }
}

fn any_ref(repo: &Repo, commit: &str, under: &str) -> Option<bool> {
    let args = ["for-each-ref", "--count=1", "--contains", commit, under];
    lines(repo, &args).map(|found| !found.is_empty())
}

/// What git prints, or `None` when it fails.
fn lines(repo: &Repo, args: &[&str]) -> Option<Vec<String>> {
    let out = repo.command().args(args).held_output(Input::Nothing).ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    out.status
        .success()
        .then(|| text.lines().map(str::to_string).collect())
}

/// Start `preci verify --submit <commit> --wait-remote` in the background and return at once.
pub(crate) fn start_sender(repo: &Repo, commit: &str, remote: Option<&str>) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = command(exe);
    cmd.args(["verify", "--submit", commit, "--wait-remote"])
        .current_dir(&repo.root);
    if let Some(remote) = remote {
        cmd.args(["--remote", remote]);
    }
    repo.hand_over(&mut cmd);
    preci_core::proc::spawn_detached(&mut cmd)
        .map(drop)
        .map_err(|e| format!("could not start the background sender: {e}"))
}
