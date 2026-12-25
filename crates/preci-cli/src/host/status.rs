//! What a host knows about itself, for `preci host status`.
//!
//! The running host writes it to a file; whether it still runs shows in the lock it holds.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result};
use preci_client::state::{Saved, read_json};
use preci_core::lock::LockFile;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostStatus {
    pub server: String,
    pub started_at: i64,
    /// When the server last answered.
    pub heard_at: Option<i64>,
    pub running: Vec<JobNote>,
    pub last_job: Option<JobNote>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobNote {
    pub id: i64,
    pub repo: String,
    pub commit: String,
    pub checks: Vec<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    /// `passed`, `failed`, `refused: ...`.
    pub how: String,
    /// The folder with the logs, if checks were started.
    pub logs: Option<String>,
}

pub(super) fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

fn file(folder: &Path) -> PathBuf {
    folder.join("status.json")
}

fn lock_file(folder: &Path) -> std::io::Result<LockFile> {
    std::fs::create_dir_all(folder)?;
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(folder.join("host.lock"))
        .map(LockFile::new)
}

/// Keeps the status file of the one host that may run for this server here.
pub(super) struct Board {
    folder: PathBuf,
    now: Mutex<HostStatus>,
    _lock: LockFile,
}

impl Board {
    /// `None` when another host already runs for this server here.
    pub fn open(folder: &Path, server: &str) -> Result<Option<Board>> {
        let lock = lock_file(folder)
            .with_context(|| format!("could not write to {}", folder.display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let last_job = read(folder).and_then(|s| s.last_job);
        let board = Board {
            folder: folder.to_path_buf(),
            now: Mutex::new(HostStatus {
                server: server.to_string(),
                started_at: now(),
                last_job,
                ..HostStatus::default()
            }),
            _lock: lock,
        };
        board.change(|_| {});
        Ok(Some(board))
    }

    /// Best effort: a full disk must not stop the host.
    pub fn change(&self, how: impl FnOnce(&mut HostStatus)) {
        let mut status = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        how(&mut status);
        if let Ok(text) = serde_json::to_vec_pretty(&*status) {
            let _ = preci_core::atomic::write(&file(&self.folder), text);
        }
    }

    pub fn started(&self, job: &JobNote) {
        self.change(|s| s.running.push(job.clone()));
    }

    pub fn ended(&self, job: JobNote) {
        self.change(|s| {
            s.running.retain(|j| j.id != job.id);
            s.last_job = Some(job);
        });
    }
}

fn read(folder: &Path) -> Option<HostStatus> {
    match read_json(&file(folder)) {
        Saved::Found(status) => Some(status),
        Saved::Missing | Saved::Damaged => None,
    }
}

/// The status of the host for the server with this folder, and whether it runs now.
pub(super) fn look(folder: &Path) -> (Option<HostStatus>, bool) {
    let runs = folder.is_dir()
        && lock_file(folder)
            .is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
    (read(folder), runs)
}
