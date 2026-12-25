//! One server per database.
//!
//! A server queues again whatever an earlier one left running, and keeps two workers off the same
//! job with a lock inside the process. Both are right only while no other server runs jobs on this
//! database. A second one, as in a rolling deploy, waits for the first to stop.

use std::fs::{OpenOptions, TryLockError};
use std::path::Path;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use postgres::Client;

use super::postgres::Connector;
use crate::jobs::Jobs;
use crate::settings::{Advised, DatabaseUrl};
use preci_core::lock::LockFile;

/// How long a starting server waits for the other one: longer than `docker stop` gives it.
pub const WAIT: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_millis(250);
/// How often the connection that holds the Postgres lock is checked.
const CHECK: Duration = Duration::from_secs(2);
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// Any number works, as long as every preci-server uses the same one. The schema is the second half
/// of the key, so servers in different schemas don't meet.
const KEY: i32 = 0x7072_6563;

/// Proof that no other server uses the database. Dropping it lets the next one start.
pub struct ServerLock(Holder);

enum Holder {
    /// The system lets go when the file is closed, also when the process is killed.
    File {
        _file: LockFile,
    },
    Postgres(Box<PostgresLock>),
    Watched {
        _watcher: Watcher,
    },
}

/// The thread that holds a Postgres lock and checks it.
struct Watcher {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

/// Takes the lock of an SQLite database: a file next to it.
pub fn lock_sqlite(database: &Path, wait: Duration) -> Result<ServerLock> {
    let path = database.with_extension("lock");
    let what = || format!("could not lock {}", path.display());
    let file = OpenOptions::new()
        .create(true)
        // Windows locks only a file that is open for reading or writing, not one for appending.
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(what)?;
    let file = LockFile::new(file);
    wait_for(wait, || match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error).with_context(what),
    })?;
    Ok(ServerLock(Holder::File { _file: file }))
}

/// Takes the lock of a Postgres database: an advisory lock that lasts as long as its connection.
pub fn lock_postgres(url: &DatabaseUrl, wait: Duration) -> Result<ServerLock> {
    let mut lock = PostgresLock {
        connector: Connector::new(url)?,
        client: None,
    };
    wait_for(wait, || lock.take())?;
    Ok(ServerLock(Holder::Postgres(Box::new(lock))))
}

fn wait_for(wait: Duration, mut take: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + wait;
    let mut told = false;
    while !take()? {
        if Instant::now() >= deadline {
            return Err(Advised(
                "another preci-server is using this database, and only one can. Stop the other one, then start this one again. To run a second server, give it its own PRECI_DATA folder or PRECI_DATABASE_URL"
                    .into(),
            )
            .into());
        }
        if !told {
            tracing::info!(
                "another preci-server is using this database; waiting up to {} seconds for it to stop",
                wait.as_secs()
            );
            told = true;
        }
        std::thread::sleep(RETRY);
    }
    Ok(())
}

impl ServerLock {
    /// Watches the lock from now on. When it is lost, `jobs` takes no new job until it is held
    /// again. A file lock can't be lost.
    #[must_use]
    pub fn watch(self, jobs: &Jobs) -> Self {
        let lock = match self.0 {
            Holder::Postgres(lock) => *lock,
            other => return Self(other),
        };
        let (stop, stopped) = channel();
        let jobs = jobs.clone();
        let thread = std::thread::spawn(move || {
            let mut watch = Watch {
                lock,
                jobs,
                held: true,
                told: false,
            };
            while stopped.recv_timeout(CHECK) == Err(RecvTimeoutError::Timeout) {
                watch.check();
            }
        });
        Self(Holder::Watched {
            _watcher: Watcher {
                stop: Some(stop),
                thread: Some(thread),
            },
        })
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct PostgresLock {
    connector: Connector,
    client: Option<Client>,
}

impl PostgresLock {
    /// Tries once. `false`: another server has it. Don't call it while the lock is held, because
    /// Postgres counts how often a connection takes a lock.
    fn take(&mut self) -> Result<bool> {
        let client = match &mut self.client {
            Some(client) if !client.is_closed() => client,
            client => client.insert(self.connector.connect()?),
        };
        let row = client.query_one(
            "SELECT pg_try_advisory_lock($1, hashtext(COALESCE(current_schema(), '')))",
            &[&KEY],
        )?;
        Ok(row.try_get(0)?)
    }

    /// The lock lives as long as its connection.
    fn is_held(&mut self) -> bool {
        self.client
            .as_mut()
            .is_some_and(|client| client.is_valid(CHECK_TIMEOUT).is_ok())
    }
}

struct Watch {
    lock: PostgresLock,
    jobs: Jobs,
    held: bool,
    /// Whether the log says why the lock can't be taken back.
    told: bool,
}

impl Watch {
    fn check(&mut self) {
        if self.held {
            if self.lock.is_held() {
                return;
            }
            self.jobs.pause();
            self.held = false;
            self.told = false;
            self.lock.client = None;
            tracing::error!(
                "lost the database connection that keeps other servers out; no new jobs run until it is back"
            );
        }
        let why = match self.lock.take() {
            Ok(true) => {
                self.held = true;
                self.jobs.resume();
                tracing::info!("this server has the database to itself again; jobs run");
                return;
            }
            Ok(false) => "another preci-server uses this database now. Stop one of the two".into(),
            Err(error) => format!("{error:#}"),
        };
        if !self.told {
            tracing::error!("no jobs run: {why}");
            self.told = true;
        }
    }
}
