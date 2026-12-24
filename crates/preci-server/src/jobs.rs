//! Background work that survives a restart.
//!
//! A job runs at least once: a job that was running when the server stopped runs again.

use std::collections::HashSet;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::App;
use crate::clock::Clock;
use crate::github::GithubError;
use crate::store::{Row, Store};
use crate::vals;

const WORKERS: usize = 4;
/// How long an idle worker waits before it looks again.
const POLL: Duration = Duration::from_millis(500);
/// Open heads are looked at again this often, because GitHub doesn't resend failed webhooks.
const SWEEP_SECONDS: i64 = 300;
/// Seconds to wait after the first, second, … failed try. One more failure and the job stops.
const BACKOFF: [i64; 4] = [10, 60, 300, 1800];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Job {
    /// Handle a stored webhook delivery.
    Webhook { delivery: String },
    /// Decide what `preci/verified` says for one commit.
    Evaluate { repo: String, sha: String },
    /// Evaluate every open head again.
    Sweep,
}

/// Returned by a job that can't work until a known time, such as a rate limit's reset.
/// It runs again then, and this doesn't count as a failed try.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryAt {
    pub at: i64,
    pub why: String,
}

impl fmt::Display for RetryAt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (trying again at {})", self.why, self.at)
    }
}

impl std::error::Error for RetryAt {}

/// A job that used up its tries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedJob {
    /// The stored text, when this version doesn't know the job.
    pub job: Result<Job, String>,
    pub attempts: i64,
    pub error: String,
    pub failed_at: i64,
}

type Handler = dyn Fn(&App, &Job) -> Result<()> + Send + Sync;

/// The job queue. Its rows are in the `jobs` table.
#[derive(Clone)]
pub struct Jobs {
    clock: Arc<dyn Clock>,
    handler: Arc<Handler>,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    /// Locked while picking a job, so that two workers never run identical jobs at once.
    picking: Mutex<Picking>,
    /// How jobs ended, until the database has it. A job whose end was lost would stay `running`, and
    /// keep identical jobs waiting, until the next restart.
    unsaved: Mutex<Vec<(Claimed, Outcome)>>,
    /// Another server may be running jobs on this database.
    paused: AtomicBool,
}

#[derive(Default)]
struct Picking {
    /// Rows this process took and hasn't settled.
    held: HashSet<i64>,
    /// A row may be `running` with nobody working on it.
    unsure: bool,
}

/// One try of a job. `attempts` and `claimed_at` tell it from a later try of the same row.
struct Claimed {
    id: i64,
    text: String,
    attempts: i64,
    claimed_at: i64,
}

impl Claimed {
    /// From a row that is `running`.
    fn from_row(row: &Row) -> Result<Self> {
        Ok(Self {
            id: row.int("id")?,
            text: row.text("job")?.to_string(),
            attempts: row.int("attempts")?,
            claimed_at: row.int("updated_at")?,
        })
    }
}

enum Outcome {
    Done,
    Again {
        attempts: i64,
        not_before: i64,
        error: String,
    },
    GivenUp {
        error: String,
    },
}

/// Postgres can't store a NUL, and then the outcome could never be saved.
fn error_text(error: &anyhow::Error) -> String {
    format!("{error:#}").replace('\0', "\u{fffd}")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Jobs {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self::with_handler(clock, run)
    }

    /// Jobs handled by `handler` instead of the server's own modules, for tests.
    pub fn with_handler(
        clock: Arc<dyn Clock>,
        handler: impl Fn(&App, &Job) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            clock,
            handler: Arc::new(handler),
            shared: Arc::default(),
        }
    }

    /// Queues a job to run at `not_before` or later. Pass a transaction's store to queue it only if
    /// the transaction is kept.
    ///
    /// Identical waiting jobs are one row, and the earliest time wins. So a job that also wants a
    /// later run must push that again each time it runs. A push while the job runs is kept. A push
    /// doesn't forgive failed tries, or a job that is pushed often would fail forever unnoticed.
    pub fn push(&self, store: &dyn Store, job: Job, not_before: i64) -> Result<()> {
        self.insert(
            store,
            &job,
            not_before,
            "DO UPDATE SET not_before = excluded.not_before, updated_at = excluded.updated_at \
             WHERE excluded.not_before < jobs.not_before",
        )
    }

    fn insert(&self, store: &dyn Store, job: &Job, not_before: i64, clash: &str) -> Result<()> {
        let now = self.clock.now();
        store.exec(
            &format!(
                "INSERT INTO jobs (job, state, not_before, created_at, updated_at) \
                 VALUES ($1, 'pending', $2, $3, $3) \
                 ON CONFLICT (job) WHERE state = 'pending' {clash}"
            ),
            &vals![serde_json::to_string(job)?, not_before, now],
        )?;
        Ok(())
    }

    /// Queues again what was running when the server stopped. Call it once, before any worker starts
    /// and only while no other server uses the database.
    pub(crate) fn recover(&self, store: &dyn Store) -> Result<()> {
        for job in running(store)? {
            let error = "the server stopped while this ran".to_string();
            // The try counts, so a job that crashes the server doesn't do so forever.
            let outcome = if job.attempts > BACKOFF.len() as i64 {
                Outcome::GivenUp { error }
            } else {
                Outcome::Again {
                    attempts: job.attempts,
                    not_before: self.clock.now(),
                    error,
                }
            };
            self.save(store, &job, &outcome)?;
        }
        Ok(())
    }

    /// Takes no new job until [`Jobs::resume`]. Running ones finish.
    pub fn pause(&self) {
        // Inside the lock, so no worker is halfway through taking one when this returns.
        let _picking = lock(&self.shared.picking);
        self.shared.paused.store(true, Ordering::SeqCst);
    }

    /// Ends [`Jobs::pause`]. Rows that another server left `running` meanwhile are queued again.
    pub fn resume(&self) {
        let mut picking = lock(&self.shared.picking);
        picking.unsure = true;
        self.shared.paused.store(false, Ordering::SeqCst);
    }

    /// Runs every job that is due and returns how many ran. Tests call this instead of `start`.
    pub fn run_due(&self, app: &App) -> Result<usize> {
        let mut ran = 0;
        while self.run_next(app)? {
            ran += 1;
        }
        Ok(ran)
    }

    fn run_next(&self, app: &App) -> Result<bool> {
        let store = app.store.as_ref();
        let saved = self.save_outcomes(store);
        let Some(claimed) = self.claim(store)? else {
            return saved.map(|()| false);
        };
        let result = match serde_json::from_str::<Job>(&claimed.text) {
            Ok(job) => catch_unwind(AssertUnwindSafe(|| (self.handler)(app, &job)))
                .unwrap_or_else(|_| Err(anyhow!("the job panicked"))),
            Err(error) => Err(error).context("a job this version doesn't know"),
        };
        let outcome = match result {
            Ok(()) => Outcome::Done,
            Err(error) => self.failed_try(&claimed, &error),
        };
        lock(&self.shared.unsaved).push((claimed, outcome));
        self.save_outcomes(store)?;
        Ok(true)
    }

    fn claim(&self, store: &dyn Store) -> Result<Option<Claimed>> {
        let mut picking = lock(&self.shared.picking);
        if self.shared.paused.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if picking.unsure {
            self.requeue_lost(store, &picking.held)?;
        }
        // If the connection breaks now, Postgres may have marked a row that we never hear of.
        picking.unsure = true;
        let now = self.clock.now();
        // The outer `state` matters when two servers overlap: Postgres checks it again after it has
        // waited for the other one's change of the same row.
        let rows = store.query(
            "UPDATE jobs SET state = 'running', attempts = attempts + 1, updated_at = $1 \
             WHERE state = 'pending' AND id = (SELECT due.id FROM jobs due WHERE due.state = 'pending' AND due.not_before <= $1 \
                 AND NOT EXISTS (SELECT 1 FROM jobs busy WHERE busy.state = 'running' AND busy.job = due.job) \
                 ORDER BY due.not_before, due.id LIMIT 1) \
             RETURNING id, job, attempts, updated_at",
            &vals![now],
        )?;
        let claimed = rows.first().map(Claimed::from_row).transpose()?;
        picking.held.extend(claimed.as_ref().map(|job| job.id));
        picking.unsure = false;
        Ok(claimed)
    }

    /// Queues `running` rows again that no worker of this process has. They never started, so the
    /// try doesn't count.
    fn requeue_lost(&self, store: &dyn Store, held: &HashSet<i64>) -> Result<()> {
        for job in running(store)? {
            if held.contains(&job.id) {
                continue;
            }
            tracing::warn!(job = job.text, "queued again: no worker has this job");
            let outcome = Outcome::Again {
                attempts: job.attempts - 1,
                not_before: self.clock.now(),
                error: "the connection to the database broke when this was about to run".into(),
            };
            self.save(store, &job, &outcome)?;
        }
        Ok(())
    }

    fn failed_try(&self, job: &Claimed, error: &anyhow::Error) -> Outcome {
        let retry_at = match error.downcast_ref::<GithubError>() {
            Some(GithubError::RateLimited { until }) => Some(*until),
            _ => error.downcast_ref::<RetryAt>().map(|retry| retry.at),
        };
        if let Some(at) = retry_at {
            tracing::info!(job = job.text, "job postponed: {error:#}");
            return Outcome::Again {
                attempts: job.attempts - 1,
                not_before: at,
                error: error_text(error),
            };
        }
        tracing::warn!(
            job = job.text,
            attempt = job.attempts,
            "job failed: {error:#}"
        );
        let wait = usize::try_from(job.attempts - 1)
            .ok()
            .and_then(|index| BACKOFF.get(index));
        match wait {
            Some(wait) => Outcome::Again {
                attempts: job.attempts,
                not_before: self.clock.now() + wait,
                error: error_text(error),
            },
            None => Outcome::GivenUp {
                error: error_text(error),
            },
        }
    }

    /// Saves how jobs ended. What can't be saved is kept, and each worker tries again before it
    /// takes its next job.
    fn save_outcomes(&self, store: &dyn Store) -> Result<()> {
        let mut unsaved = lock(&self.shared.unsaved);
        while let Some((job, outcome)) = unsaved.first() {
            if let Err(error) = self.save(store, job, outcome) {
                // Another one goes first next time, in case only this one can't be saved.
                unsaved.rotate_left(1);
                return Err(error.context("could not save how a job ended"));
            }
            lock(&self.shared.picking).held.remove(&job.id);
            unsaved.remove(0);
        }
        Ok(())
    }

    fn save(&self, store: &dyn Store, job: &Claimed, outcome: &Outcome) -> Result<()> {
        let now = self.clock.now();
        store.tx(&mut |tx| {
            // While we couldn't reach the database, another server may have taken the job over.
            let still_ours = tx.exec(
                "UPDATE jobs SET updated_at = updated_at \
                 WHERE id = $1 AND state = 'running' AND attempts = $2 AND updated_at = $3",
                &vals![job.id, job.attempts, job.claimed_at],
            )?;
            if still_ours == 0 {
                return Ok(());
            }
            match outcome {
                // An earlier failure of the same job is settled too.
                Outcome::Done => tx.exec(
                    "DELETE FROM jobs WHERE id = $1 OR (job = $2 AND state = 'failed')",
                    &vals![job.id, &job.text],
                )?,
                Outcome::Again {
                    attempts,
                    not_before,
                    error,
                } => put_back(tx, job, *attempts, *not_before, error, now)?,
                Outcome::GivenUp { error } => {
                    tracing::error!(job = job.text, "job stopped after {} tries", job.attempts);
                    // Only the latest failure of a job is worth keeping.
                    tx.exec(
                        "DELETE FROM jobs WHERE job = $1 AND state = 'failed'",
                        &vals![&job.text],
                    )?;
                    tx.exec(
                        "UPDATE jobs SET state = 'failed', last_error = $1, updated_at = $2 WHERE id = $3",
                        &vals![error, now, job.id],
                    )?
                }
            };
            Ok(())
        })
    }

    /// Jobs that used up their tries, newest first. One goes away when the same job later succeeds.
    pub fn failed(&self, store: &dyn Store) -> Result<Vec<FailedJob>> {
        store
            .query(
                "SELECT job, attempts, last_error, updated_at FROM jobs WHERE state = 'failed' \
                 ORDER BY updated_at DESC, id DESC",
                &[],
            )?
            .iter()
            .map(|row| {
                Ok(FailedJob {
                    job: serde_json::from_str(row.text("job")?)
                        .map_err(|_| row.text("job").unwrap_or_default().to_string()),
                    attempts: row.int("attempts")?,
                    error: row.opt_text("last_error")?.unwrap_or_default().to_string(),
                    failed_at: row.int("updated_at")?,
                })
            })
            .collect()
    }

    /// Starts the background workers. A sweep is queued before this returns, so stopping at once
    /// still leaves one waiting. It blocks on the database: don't call it from async code.
    pub fn start(&self, app: &App) -> Workers {
        // A failure isn't fatal: the first worker tries again on every pass.
        if let Err(error) = app.jobs.keep_sweep_waiting(app) {
            tracing::error!("the job queue can't use the database: {error:#}");
        }
        let stopping = Arc::new((Mutex::new(false), Condvar::new()));
        let threads = (0..WORKERS)
            .map(|number| {
                let (app, stopping) = (app.clone(), stopping.clone());
                std::thread::spawn(move || work(&app, &stopping, number == 0))
            })
            .collect();
        Workers { stopping, threads }
    }
}

type Stopping = (Mutex<bool>, Condvar);

pub struct Workers {
    stopping: Arc<Stopping>,
    threads: Vec<JoinHandle<()>>,
}

impl Workers {
    /// From now on no new job starts.
    pub fn ask_to_stop(&self) {
        *lock(&self.stopping.0) = true;
        self.stopping.1.notify_all();
    }

    /// Lets the running jobs finish, then returns.
    pub fn stop(self) {
        self.ask_to_stop();
        for thread in self.threads {
            let _ = thread.join();
        }
    }
}

/// One worker's loop. `sweeps` is true for the one that keeps a sweep queued.
fn work(app: &App, (stopping, wake): &Stopping, sweeps: bool) {
    let is_stopping = || *lock(stopping);
    // An outage is one line in the log, not two a second.
    let mut failing = false;
    while !is_stopping() {
        let queued = if sweeps {
            app.jobs.keep_sweep_waiting(app)
        } else {
            Ok(())
        };
        let step = queued.and_then(|()| app.jobs.run_next(app));
        match step {
            Ok(ran) => {
                failing = false;
                if ran {
                    continue;
                }
            }
            Err(error) => {
                if !failing {
                    tracing::error!(
                        "the job queue can't use the database and keeps trying: {error:#}"
                    );
                }
                failing = true;
            }
        }
        let guard = lock(stopping);
        if !*guard {
            drop(wake.wait_timeout(guard, POLL));
        }
    }
    // The last chance. If it fails, the next start runs those jobs again.
    if let Err(error) = app.jobs.save_outcomes(app.store.as_ref()) {
        tracing::error!("{error:#}");
    }
}

/// Every row marked as running.
fn running(store: &dyn Store) -> Result<Vec<Claimed>> {
    store
        .query(
            "SELECT id, job, attempts, updated_at FROM jobs WHERE state = 'running' ORDER BY id",
            &[],
        )?
        .iter()
        .map(Claimed::from_row)
        .collect()
}

/// Makes a running job wait again. If an identical one was queued meanwhile, that one takes over.
fn put_back(
    tx: &dyn Store,
    job: &Claimed,
    attempts: i64,
    not_before: i64,
    error: &str,
    now: i64,
) -> Result<u64> {
    let taken_over = tx.exec(
        "UPDATE jobs SET attempts = $1, last_error = $2, updated_at = $3, \
         not_before = CASE WHEN not_before < $4 THEN not_before ELSE $4 END \
         WHERE job = $5 AND state = 'pending'",
        &vals![attempts, error, now, not_before, &job.text],
    )?;
    if taken_over > 0 {
        return tx.exec("DELETE FROM jobs WHERE id = $1", &vals![job.id]);
    }
    tx.exec(
        "UPDATE jobs SET state = 'pending', attempts = $1, last_error = $2, updated_at = $3, \
         not_before = $4 WHERE id = $5",
        &vals![attempts, error, now, not_before, job.id],
    )
}

impl Jobs {
    /// Unlike `push`, this never touches a sweep that already waits, so its failed tries still count.
    fn keep_sweep_waiting(&self, app: &App) -> Result<()> {
        self.insert(
            app.store.as_ref(),
            &Job::Sweep,
            self.clock.now() + SWEEP_SECONDS,
            "DO NOTHING",
        )
    }
}

fn run(app: &App, job: &Job) -> Result<()> {
    match job {
        Job::Webhook { delivery } => crate::github::handle_delivery(app, delivery),
        Job::Evaluate { repo, sha } => crate::evaluate::evaluate(app, repo, sha),
        Job::Sweep => crate::evaluate::sweep(app),
    }
}
