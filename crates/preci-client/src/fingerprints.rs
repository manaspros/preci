//! Flaky-test fingerprints shared through the org server.
//!
//! Only fingerprints (hashes), commit ids and pass or fail leave the computer. Everything here is
//! best effort: when the server can't be had, nothing changes except that fewer failures are
//! labelled flaky.
//!
//! `<state>/fingerprints/<host>.json` holds, for one server, the results that wait to be sent and
//! the last list of flaky fingerprints of each repo.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use preci_core::repo_name::RepoName;
use serde::{Deserialize, Serialize};
use serde_json::json;
use ureq::http::Method;

use crate::http::{Client, ClientError, file_stem, now, server_url};
use crate::state::{Saved, lock, read_json, state_dir};

/// The longest a run waits for the server.
const WAIT: Duration = Duration::from_secs(1);
/// How old the saved list may be, in seconds.
const MAX_AGE: i64 = 60 * 60;
/// The most results the server takes in one report.
const BATCH: usize = 1000;
/// The most results kept for later. The oldest go first.
const MAX_QUEUE: usize = 5000;

/// One test result at one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub fingerprint: String,
    pub commit: String,
    pub passed: bool,
}

impl Seen {
    /// Both are hashes, so no test name or message can be in them.
    fn is_hashes_only(&self) -> bool {
        let is_hex = |text: &str, lengths: &[usize]| {
            lengths.contains(&text.len())
                && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };
        is_hex(&self.fingerprint, &[16]) && is_hex(&self.commit, &[40, 64])
    }
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    /// The server this is about. Two addresses can share a file name.
    server: String,
    /// Oldest first.
    queue: Vec<Queued>,
    known: BTreeMap<String, Known>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Queued {
    repo: String,
    #[serde(flatten)]
    seen: Seen,
}

#[derive(Serialize, Deserialize)]
struct Known {
    fetched_at: i64,
    fingerprints: BTreeSet<String>,
}

impl Known {
    fn is_recent(&self) -> bool {
        (0..=MAX_AGE).contains(&(now() - self.fetched_at))
    }
}

fn file_of(state: &Path, server: &str) -> PathBuf {
    state
        .join("fingerprints")
        .join(format!("{}.json", file_stem(server)))
}

fn read(path: &Path, server: &str) -> File {
    match read_json::<File>(path) {
        Saved::Found(file) if file.server == server => file,
        _ => File {
            server: server.to_string(),
            ..File::default()
        },
    }
}

/// Changes the file of `server` while no other preci does.
fn change(state: &Path, server: &str, f: impl FnOnce(&mut File)) {
    let path = file_of(state, server);
    let Ok(_locked) = lock(&path) else { return };
    let mut file = read(&path, server);
    f(&mut file);
    if let Ok(bytes) = serde_json::to_vec(&file) {
        // Lost on failure: these are only labels.
        let _ = preci_core::atomic::write(&path, &bytes);
    }
}

/// Which of `fps` the org knows to be flaky. Sends what is queued and fetches a new list when the
/// saved one is an hour old, and waits at most 1 s for that.
///
/// `server` is `org.server` of the repo's policy. Nothing may be asked for a repo without one.
pub fn known_flaky(server: &str, repo: &RepoName, fps: &[String]) -> BTreeSet<String> {
    state_dir()
        .map(|state| known_flaky_in(&state, server, repo, fps))
        .unwrap_or_default()
}

/// [`known_flaky`] with the files in `state` instead of the user's own folder.
pub fn known_flaky_in(
    state: &Path,
    server: &str,
    repo: &RepoName,
    fps: &[String],
) -> BTreeSet<String> {
    let Ok(server) = server_url(server) else {
        return BTreeSet::new();
    };
    let path = file_of(state, &server);
    let repo = repo.to_string();
    let saved = read(&path, &server);
    let stale = !saved.known.get(&repo).is_some_and(Known::is_recent);
    if stale || !saved.queue.is_empty() {
        let (done, finished) = mpsc::channel();
        let (state, server, repo) = (state.to_path_buf(), server.clone(), repo.clone());
        // On a thread, because a client's own limits are longer than a run should wait.
        std::thread::spawn(move || {
            sync(&state, &server, stale.then_some(repo.as_str()));
            let _ = done.send(());
        });
        let _ = finished.recv_timeout(WAIT);
    }
    let mut saved = read(&path, &server);
    let Some(known) = saved.known.remove(&repo).filter(Known::is_recent) else {
        return BTreeSet::new();
    };
    fps.iter()
        .filter(|fp| known.fingerprints.contains(*fp))
        .cloned()
        .collect()
}

/// Sends the queue, then fetches the list of `repo` if one is named.
fn sync(state: &Path, server: &str, repo: Option<&str>) {
    let Ok(client) = Client::for_server_in(state, server) else {
        return;
    };
    let path = file_of(state, server);
    loop {
        let queue = read(&path, server).queue;
        let Some(first) = queue.first() else { break };
        let batch: Vec<&Queued> = queue
            .iter()
            .filter(|q| q.repo == first.repo)
            .take(BATCH)
            .collect();
        let seen: Vec<&Seen> = batch
            .iter()
            .map(|q| &q.seen)
            .filter(|s| s.is_hashes_only())
            .collect();
        let body = json!({"repo": first.repo, "seen": seen});
        match client.call(Method::POST, "/api/v1/fingerprints", Some(&body)) {
            Ok(_) => {}
            // It will never be taken, so it must not block the rest.
            Err(ClientError::Refused(m)) if m.error == "bad_request" => {}
            Err(_) => break,
        }
        change(state, server, |file| {
            file.queue.retain(|q| !batch.contains(&q));
        });
        if read(&path, server).queue.len() >= queue.len() {
            break; // The file can't be written.
        }
    }

    let Some(repo) = repo else { return };
    #[derive(Deserialize)]
    struct Flaky {
        fingerprints: BTreeSet<String>,
    }
    let name: String = url::form_urlencoded::byte_serialize(repo.as_bytes()).collect();
    let path = format!("/api/v1/fingerprints?repo={name}");
    let Ok(answer) = client.call(Method::GET, &path, None) else {
        return;
    };
    let Ok(Flaky { fingerprints }) = answer.json() else {
        return;
    };
    change(state, server, |file| {
        let known = Known {
            fetched_at: now(),
            fingerprints,
        };
        file.known.insert(repo.to_string(), known);
    });
}

/// Remember results for the next call to the server, which [`known_flaky`] makes.
pub fn queue(server: &str, repo: &RepoName, seen: &[Seen]) {
    if let Some(state) = state_dir() {
        queue_in(&state, server, repo, seen);
    }
}

/// [`queue`] with the files in `state` instead of the user's own folder.
pub fn queue_in(state: &Path, server: &str, repo: &RepoName, seen: &[Seen]) {
    let Ok(server) = server_url(server) else {
        return;
    };
    let repo = repo.to_string();
    change(state, &server, |file| {
        for seen in seen.iter().filter(|s| s.is_hashes_only()) {
            let queued = Queued {
                repo: repo.clone(),
                seen: seen.clone(),
            };
            if !file.queue.contains(&queued) {
                file.queue.push(queued);
            }
        }
        let over = file.queue.len().saturating_sub(MAX_QUEUE);
        file.queue.drain(..over);
    });
}
