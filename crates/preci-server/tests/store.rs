//! The store behaves the same on SQLite and Postgres.
//!
//! The Postgres half runs when `PRECI_TEST_POSTGRES_URL` is set (CI's Linux job sets it).

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use preci_server::clock::{Clock, ManualClock};
use preci_server::jobs::{Job, Jobs, RetryAt};
use preci_server::settings::{DatabaseUrl, Urls};
use preci_server::store::{
    HasNul, Row, ServerLock, Store, Val, lock_postgres, lock_sqlite, open_postgres, open_sqlite,
};
use preci_server::{App, vals};

const NOW: i64 = 1_800_000_000;

/// A Postgres schema of its own for one test, dropped at the end.
struct PgSchema {
    admin: Arc<dyn Store>,
    name: String,
    url: DatabaseUrl,
}

impl PgSchema {
    fn create() -> Option<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::var("PRECI_TEST_POSTGRES_URL")
            .ok()
            .filter(|url| !url.is_empty())?;
        let admin = open_postgres(&DatabaseUrl::new(&base)).expect("connect to the test Postgres");
        let name = format!(
            "preci_test_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        admin
            .exec(&format!("DROP SCHEMA IF EXISTS {name} CASCADE"), &[])
            .unwrap();
        admin.exec(&format!("CREATE SCHEMA {name}"), &[]).unwrap();
        let joiner = if base.contains('?') { '&' } else { '?' };
        let url = DatabaseUrl::new(&format!("{base}{joiner}options=-c%20search_path%3D{name}"));
        Some(Self { admin, name, url })
    }

    fn open(&self) -> Arc<dyn Store> {
        open_postgres(&self.url).unwrap()
    }
}

impl Drop for PgSchema {
    fn drop(&mut self) {
        let _ = self
            .admin
            .exec(&format!("DROP SCHEMA {} CASCADE", self.name), &[]);
    }
}

/// Runs `body` with a function that opens (and reopens) one database, for each database we have.
fn on_each_database(body: fn(&dyn Fn() -> Arc<dyn Store>)) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preci.db");
    body(&|| open_sqlite(&path).unwrap());
    match PgSchema::create() {
        Some(schema) => body(&|| schema.open()),
        None => eprintln!("PRECI_TEST_POSTGRES_URL is not set: SQLite only"),
    }
}

fn count(store: &dyn Store, sql: &str) -> i64 {
    store.query(sql, &[]).unwrap()[0].int("n").unwrap()
}

#[test]
fn store_contract() {
    on_each_database(|open| {
        let store = open();
        let store = store.as_ref();

        // Null, i64 and text come back as they went in.
        let text = "naïve ✓ 'quoted' $1 \"x\"\n";
        store
            .exec(
                "INSERT INTO users (issuer, subject, email, name, created_at) VALUES ($1, $2, $3, $4, $5)",
                &vals!["https://id.test", "sub-1", text, Val::Null, i64::MAX],
            )
            .unwrap();
        let rows = store
            .query(
                "SELECT id, email, name, created_at FROM users WHERE subject = $1",
                &vals!["sub-1"],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text("email").unwrap(), text);
        assert_eq!(rows[0].opt_text("name").unwrap(), None);
        assert_eq!(rows[0].int("created_at").unwrap(), i64::MAX);
        assert!(rows[0].int("id").unwrap() > 0);
        assert!(rows[0].int("email").is_err(), "wrong type is an error");
        assert!(rows[0].text("name").is_err(), "null is not a text");
        assert!(rows[0].text("nope").is_err(), "unknown column is an error");

        // Parameters bind by number, not by where they appear, and can repeat.
        let rows = store
            .query(
                "SELECT subject FROM users WHERE email = $2 AND subject = $1 AND subject = $1",
                &vals!["sub-1", text],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            store
                .query("SELECT id FROM users WHERE subject = $1", &vals!["a", "b"])
                .is_err(),
            "a wrong number of parameters is an error"
        );

        // RETURNING gives the new id, and numbers rise.
        let mut ids = Vec::new();
        for subject in ["sub-2", "sub-3"] {
            let rows = store
                .query(
                    "INSERT INTO users (issuer, subject, email, created_at) VALUES ($1, $2, $3, $4) RETURNING id",
                    &vals!["https://id.test", subject, "a@b.test", NOW],
                )
                .unwrap();
            ids.push(rows[0].int("id").unwrap());
        }
        assert!(ids[1] > ids[0]);

        // Counts and comparisons decode as integers.
        assert_eq!(count(store, "SELECT COUNT(*) AS n FROM users"), 3);
        assert_eq!(count(store, "SELECT EXISTS (SELECT 1 FROM users) AS n"), 1);

        // ON CONFLICT DO NOTHING changes no row the second time.
        let insert = "INSERT INTO settings (key, value) VALUES ($1, $2) ON CONFLICT DO NOTHING";
        assert_eq!(store.exec(insert, &vals!["color", "red"]).unwrap(), 1);
        assert_eq!(store.exec(insert, &vals!["color", "blue"]).unwrap(), 0);

        // A one-use row can be used once.
        store
            .exec(
                "INSERT INTO enroll_tokens (token_hash, created_by, created_at, expires_at) VALUES ($1, $2, $3, $4)",
                &vals!["h", ids[0], NOW, NOW + 60],
            )
            .unwrap();
        let consume =
            "UPDATE enroll_tokens SET used_at = $1 WHERE token_hash = $2 AND used_at IS NULL";
        assert_eq!(store.exec(consume, &vals![NOW, "h"]).unwrap(), 1);
        assert_eq!(store.exec(consume, &vals![NOW, "h"]).unwrap(), 0);

        // A row that points nowhere is refused.
        assert!(
            store
                .exec(
                    "INSERT INTO web_sessions (token_hash, user_id, created_at, expires_at) VALUES ($1, $2, $3, $4)",
                    &vals!["h", 999_999, NOW, NOW],
                )
                .is_err()
        );

        // A failed transaction leaves nothing.
        let put = "INSERT INTO settings (key, value) VALUES ($1, $2)";
        let failed = store.tx(&mut |tx| {
            tx.exec(put, &vals!["in-tx", "1"])?;
            assert_eq!(
                tx.query("SELECT value FROM settings WHERE key = $1", &vals!["in-tx"])?
                    .len(),
                1
            );
            anyhow::bail!("changed my mind")
        });
        assert_eq!(failed.unwrap_err().to_string(), "changed my mind");
        assert_eq!(
            count(
                store,
                "SELECT COUNT(*) AS n FROM settings WHERE key = 'in-tx'"
            ),
            0
        );

        // A statement error that the caller swallows still fails the transaction, on both databases.
        // (Postgres would otherwise answer COMMIT by rolling back, without an error.)
        let swallowed = store.tx(&mut |tx| {
            tx.exec(put, &vals!["in-tx", "1"])?;
            let _ = tx.exec(put, &vals!["color", "duplicate key"]);
            Ok(())
        });
        assert!(swallowed.is_err());
        assert_eq!(
            count(
                store,
                "SELECT COUNT(*) AS n FROM settings WHERE key = 'in-tx'"
            ),
            0
        );

        // So does a panic, and the store still works afterwards.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.tx(&mut |tx| {
                tx.exec(put, &vals!["in-tx", "1"])?;
                panic!("bug in the caller")
            })
        }));
        assert!(panicked.is_err());
        assert_eq!(
            count(
                store,
                "SELECT COUNT(*) AS n FROM settings WHERE key = 'in-tx'"
            ),
            0
        );

        // Using the outer store inside a transaction would deadlock on SQLite, so it is an error.
        let outer = store.tx(&mut |_| store.exec(put, &vals!["outer", "1"]).map(drop));
        assert!(outer.unwrap_err().to_string().contains("transaction"));

        // A good transaction stays.
        store
            .tx(&mut |tx| tx.exec(put, &vals!["in-tx", "2"]).map(drop))
            .unwrap();
        assert_eq!(
            count(
                store,
                "SELECT COUNT(*) AS n FROM settings WHERE key = 'in-tx'"
            ),
            1
        );
    });
}

#[test]
fn one_use_row_is_used_once_by_many_threads() {
    on_each_database(|open| {
        let store = open();
        store
            .exec(
                "INSERT INTO settings (key, value) VALUES ($1, $2)",
                &vals!["ticket", "new"],
            )
            .unwrap();
        let used: u64 = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        store
                            .exec(
                                "UPDATE settings SET value = $1 WHERE key = $2 AND value = $3",
                                &vals!["used", "ticket", "new"],
                            )
                            .unwrap()
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert_eq!(used, 1);
    });
}

#[test]
fn migrations_run_twice() {
    on_each_database(|open| {
        let store = open();
        store
            .exec(
                "INSERT INTO settings (key, value) VALUES ($1, $2)",
                &vals!["kept", "yes"],
            )
            .unwrap();
        let before = store
            .query("SELECT key, value FROM settings ORDER BY key", &[])
            .unwrap();
        drop(store);
        let store = open();
        let after = store
            .query("SELECT key, value FROM settings ORDER BY key", &[])
            .unwrap();
        assert_eq!(before, after);
    });
}

#[test]
fn database_from_a_newer_server_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preci.db");
    let store = open_sqlite(&path).unwrap();
    store
        .exec(
            "UPDATE settings SET value = '999' WHERE key = 'schema_version'",
            &[],
        )
        .unwrap();
    drop(store);
    let error = open_sqlite(&path).err().expect("refused").to_string();
    assert!(error.contains("newer"), "{error}");
}

/// An app whose jobs are recorded in `log`, and fail while `fail` says so.
fn app_on(
    store: Arc<dyn Store>,
    clock: &Arc<ManualClock>,
    handler: impl Fn(&App, &Job) -> anyhow::Result<()> + Send + Sync + 'static,
) -> App {
    let mut app = App::new(
        store,
        clock.clone(),
        Urls::new("http://127.0.0.1:8787").unwrap(),
    )
    .expect("start the app");
    app.jobs = Jobs::with_handler(clock.clone(), handler);
    app
}

fn evaluate(sha: &str) -> Job {
    Job::Evaluate {
        repo: "github.com/acme/app".into(),
        sha: sha.into(),
    }
}

#[test]
fn jobs_survive_restart() {
    on_each_database(|open| {
        let clock = Arc::new(ManualClock::new(NOW));
        let app = app_on(open(), &clock, |_, _| {
            panic!("must not run before the restart")
        });
        app.jobs
            .push(app.store.as_ref(), evaluate("aaa"), NOW)
            .unwrap();
        // This one was running when the server died.
        app.jobs
            .push(app.store.as_ref(), evaluate("bbb"), NOW)
            .unwrap();
        app.store
            .exec(
                "UPDATE jobs SET state = 'running', attempts = 1 WHERE job LIKE '%bbb%'",
                &[],
            )
            .unwrap();
        drop(app);

        let ran = Arc::new(Mutex::new(Vec::new()));
        let log = ran.clone();
        let app = app_on(open(), &clock, move |_, job| {
            log.lock().unwrap().push(job.clone());
            Ok(())
        });
        assert_eq!(app.jobs.run_due(&app).unwrap(), 2);
        assert_eq!(app.jobs.run_due(&app).unwrap(), 0);
        assert_eq!(*ran.lock().unwrap(), [evaluate("aaa"), evaluate("bbb")]);
        assert_eq!(
            count(app.store.as_ref(), "SELECT COUNT(*) AS n FROM jobs"),
            0
        );
    });
}

#[test]
fn identical_pending_jobs_are_one_and_the_earliest_time_wins() {
    on_each_database(|open| {
        let clock = Arc::new(ManualClock::new(NOW));
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = runs.clone();
        let app = app_on(open(), &clock, move |app, job| {
            // An event that arrives while the job runs is not lost.
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                app.jobs.push(app.store.as_ref(), job.clone(), NOW + 900)?;
            }
            Ok(())
        });
        let push = |at| {
            app.jobs
                .push(app.store.as_ref(), evaluate("aaa"), at)
                .unwrap()
        };
        push(NOW + 900);
        push(NOW);
        push(NOW + 300);
        app.jobs
            .push(app.store.as_ref(), evaluate("later"), NOW + 60)
            .unwrap();
        assert_eq!(app.jobs.run_due(&app).unwrap(), 1);
        assert_eq!(app.jobs.run_due(&app).unwrap(), 0);
        clock.advance(900);
        assert_eq!(app.jobs.run_due(&app).unwrap(), 2);
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    });
}

#[test]
fn failing_job_retries_then_stops() {
    on_each_database(|open| {
        let clock = Arc::new(ManualClock::new(NOW));
        let tries = Arc::new(Mutex::new(Vec::new()));
        let log = tries.clone();
        let app = app_on(open(), &clock, move |app, _| {
            let tries = {
                let mut log = log.lock().unwrap();
                log.push(app.clock.now());
                log.len()
            };
            // A panic is one more way to fail.
            assert!(tries != 2, "try 2 panics");
            anyhow::bail!("GitHub said 502")
        });
        app.jobs.push(app.store.as_ref(), Job::Sweep, NOW).unwrap();
        for _ in 0..24 * 60 {
            app.jobs.run_due(&app).unwrap();
            clock.advance(60);
        }
        let tries = tries.lock().unwrap();
        assert_eq!(tries.len(), 5);
        let gaps: Vec<i64> = tries.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.windows(2).all(|g| g[0] <= g[1]), "backoff: {gaps:?}");
        assert!(gaps[3] > gaps[0], "backoff: {gaps:?}");

        let failed = app.jobs.failed(app.store.as_ref()).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].job, Ok(Job::Sweep));
        assert_eq!(failed[0].attempts, 5);
        assert!(failed[0].error.contains("GitHub said 502"));
    });
}

#[test]
fn retry_at_waits_until_then_and_is_not_a_failed_try() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(NOW));
    let runs = Arc::new(AtomicUsize::new(0));
    let counter = runs.clone();
    let app = app_on(
        open_sqlite(&dir.path().join("preci.db")).unwrap(),
        &clock,
        move |app, _| {
            if counter.fetch_add(1, Ordering::SeqCst) < 8 {
                let error = anyhow::Error::new(RetryAt {
                    at: app.clock.now() + 3600,
                    why: "rate limited".into(),
                });
                return Err(error.context("read the PR"));
            }
            Ok(())
        },
    );
    app.jobs.push(app.store.as_ref(), Job::Sweep, NOW).unwrap();
    for hour in 1..=9 {
        assert_eq!(app.jobs.run_due(&app).unwrap(), 1);
        assert_eq!(runs.load(Ordering::SeqCst), hour);
        clock.advance(3599);
        assert_eq!(app.jobs.run_due(&app).unwrap(), 0);
        clock.advance(1);
    }
    assert!(app.jobs.failed(app.store.as_ref()).unwrap().is_empty());
}

#[test]
fn background_workers_run_jobs_and_stop() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(NOW));
    let (sender, receiver) = std::sync::mpsc::channel();
    let app = app_on(
        open_sqlite(&dir.path().join("preci.db")).unwrap(),
        &clock,
        move |_, job| {
            sender.send(job.clone())?;
            Ok(())
        },
    );
    let workers = app.jobs.start(&app);
    app.jobs
        .push(app.store.as_ref(), evaluate("aaa"), NOW)
        .unwrap();
    let job = receiver
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap();
    assert_eq!(job, evaluate("aaa"));
    workers.stop();
    // The workers keep one sweep waiting, five minutes out.
    let rows = app
        .store
        .query("SELECT job, not_before FROM jobs", &[])
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].text("job").unwrap().contains("sweep"));
    assert_eq!(rows[0].int("not_before").unwrap(), NOW + 300);
}

#[test]
fn a_sweep_waits_as_soon_as_the_workers_start() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(NOW));
    let store = open_sqlite(&dir.path().join("preci.db")).unwrap();
    let app = app_on(store, &clock, |_, _| Ok(()));
    let workers = app.jobs.start(&app);
    // No worker thread has had to run yet, and a stop right now must not lose the sweep.
    workers.stop();
    let rows = app
        .store
        .query("SELECT job, not_before FROM jobs", &[])
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].text("job").unwrap().contains("sweep"));
    assert_eq!(rows[0].int("not_before").unwrap(), NOW + 300);
}

#[test]
fn postgres_that_is_not_utf8_is_refused() {
    let Some(base) = std::env::var("PRECI_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        eprintln!("PRECI_TEST_POSTGRES_URL is not set: skipped");
        return;
    };
    let admin = open_postgres(&DatabaseUrl::new(&base)).expect("connect to the test Postgres");
    for encoding in ["LATIN1", "SQL_ASCII"] {
        let name = format!(
            "preci_test_{}_{}",
            std::process::id(),
            encoding.to_lowercase()
        );
        let drop = format!("DROP DATABASE IF EXISTS {name}");
        admin.exec(&drop, &[]).unwrap();
        admin
            .exec(
                &format!(
                    "CREATE DATABASE {name} ENCODING '{encoding}' LC_COLLATE 'C' LC_CTYPE 'C' \
                     TEMPLATE template0"
                ),
                &[],
            )
            .unwrap();
        // A `dbname` parameter wins over the database named in the address.
        let joiner = if base.contains('?') { '&' } else { '?' };
        let url = DatabaseUrl::new(&format!("{base}{joiner}dbname={name}"));
        let error = open_postgres(&url).err().map(|error| format!("{error:#}"));
        admin.exec(&drop, &[]).unwrap();
        let error = error.expect("a database that isn't UTF-8 is refused");
        assert!(error.contains(encoding), "{error}");
        assert!(
            error.ends_with("createdb --encoding=UTF8 --locale=C --template=template0 preci_utf8"),
            "{error}"
        );
    }
}

// --- Jobs when the database fails ----------------------------------------------------------------

/// A store that can be made to fail, as when the database restarts.
struct Breakable {
    store: Arc<dyn Store>,
    down: Arc<AtomicBool>,
    /// The next claim is done, but its answer is lost.
    lose_claim: Arc<AtomicBool>,
}

impl Breakable {
    fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.down.load(Ordering::SeqCst), "the database is down");
        Ok(())
    }
}

impl Store for Breakable {
    fn exec(&self, sql: &str, args: &[Val]) -> anyhow::Result<u64> {
        self.check()?;
        self.store.exec(sql, args)
    }

    fn query(&self, sql: &str, args: &[Val]) -> anyhow::Result<Vec<Row>> {
        self.check()?;
        let rows = self.store.query(sql, args)?;
        if sql.starts_with("UPDATE jobs SET state = 'running'")
            && self.lose_claim.swap(false, Ordering::SeqCst)
        {
            anyhow::bail!("the connection broke");
        }
        Ok(rows)
    }

    fn tx(&self, f: &mut dyn FnMut(&dyn Store) -> anyhow::Result<()>) -> anyhow::Result<()> {
        self.check()?;
        self.store.tx(f)
    }
}

#[test]
fn a_job_that_ends_while_the_database_is_down_is_settled_later() {
    on_each_database(|open| {
        for works in [true, false] {
            let clock = Arc::new(ManualClock::new(NOW));
            let down = Arc::new(AtomicBool::new(false));
            let store = Arc::new(Breakable {
                store: open(),
                down: down.clone(),
                lose_claim: Arc::default(),
            });
            let runs = Arc::new(AtomicUsize::new(0));
            let (counter, breaks) = (runs.clone(), down.clone());
            let app = app_on(store, &clock, move |_, _| {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    breaks.store(true, Ordering::SeqCst);
                    anyhow::ensure!(works, "no database");
                }
                Ok(())
            });
            let push = || {
                app.jobs
                    .push(app.store.as_ref(), evaluate("aaa"), clock.now())
                    .unwrap();
            };
            push();
            assert!(app.jobs.run_due(&app).is_err());
            assert!(app.jobs.run_due(&app).is_err(), "still down");
            down.store(false, Ordering::SeqCst);

            // Without a restart: a job that worked is done, and one that failed waits its 10 seconds.
            assert_eq!(app.jobs.run_due(&app).unwrap(), 0);
            let left = count(app.store.as_ref(), "SELECT COUNT(*) AS n FROM jobs");
            assert_eq!(left, i64::from(!works));
            clock.advance(10);
            assert_eq!(app.jobs.run_due(&app).unwrap(), usize::from(!works));
            // Later pushes of the same job aren't blocked.
            push();
            assert_eq!(app.jobs.run_due(&app).unwrap(), 1);
            assert_eq!(
                count(app.store.as_ref(), "SELECT COUNT(*) AS n FROM jobs"),
                0
            );
        }
    });
}

#[test]
fn a_claim_whose_answer_was_lost_runs_without_a_restart() {
    on_each_database(|open| {
        let clock = Arc::new(ManualClock::new(NOW));
        let lose_claim = Arc::new(AtomicBool::new(false));
        let store = Arc::new(Breakable {
            store: open(),
            down: Arc::default(),
            lose_claim: lose_claim.clone(),
        });
        let app = app_on(store, &clock, |_, _| Ok(()));
        app.jobs
            .push(app.store.as_ref(), evaluate("aaa"), NOW)
            .unwrap();
        lose_claim.store(true, Ordering::SeqCst);
        assert!(app.jobs.run_due(&app).is_err());
        assert_eq!(app.jobs.run_due(&app).unwrap(), 1);
        assert_eq!(
            count(app.store.as_ref(), "SELECT COUNT(*) AS n FROM jobs"),
            0
        );
    });
}

/// A second server starts too early, as in a rolling deploy whose lock was lost: it queues the
/// first one's job again. What the first one then says about its own try must not count.
#[test]
fn the_end_of_a_try_that_was_taken_over_is_ignored() {
    on_each_database(|open| {
        let clock = Arc::new(ManualClock::new(NOW));
        let second = Arc::new(Mutex::new(Some(open())));
        let its_clock = clock.clone();
        let app = app_on(open(), &clock, move |_, _| {
            if let Some(store) = second.lock().unwrap().take() {
                its_clock.advance(1);
                app_on(store, &its_clock, |_, _| Ok(()));
            }
            Ok(())
        });
        app.jobs
            .push(app.store.as_ref(), evaluate("aaa"), NOW)
            .unwrap();
        // The first try, and the one the second server queued.
        assert_eq!(app.jobs.run_due(&app).unwrap(), 2);
    });
}

#[test]
fn two_servers_never_claim_the_same_job() {
    on_each_database(|open| {
        const JOBS: usize = 60;
        let clock = Arc::new(ManualClock::new(NOW));
        let runs = Arc::new(Mutex::new(Vec::new()));
        let apps: Vec<App> = (0..2)
            .map(|_| {
                let log = runs.clone();
                app_on(open(), &clock, move |_, job| {
                    log.lock().unwrap().push(job.clone());
                    Ok(())
                })
            })
            .collect();
        for number in 0..JOBS {
            let job = evaluate(&number.to_string());
            apps[0].jobs.push(apps[0].store.as_ref(), job, NOW).unwrap();
        }
        std::thread::scope(|scope| {
            for app in &apps {
                for _ in 0..3 {
                    // One that loses a race finds nothing and would stop: a worker looks again.
                    scope.spawn(|| {
                        while count(app.store.as_ref(), "SELECT COUNT(*) AS n FROM jobs") > 0 {
                            app.jobs.run_due(app).unwrap();
                        }
                    });
                }
            }
        });
        assert_eq!(runs.lock().unwrap().len(), JOBS);
    });
}

#[test]
fn paused_jobs_wait_and_orphans_are_queued_again() {
    on_each_database(|open| {
        let clock = Arc::new(ManualClock::new(NOW));
        let app = app_on(open(), &clock, |_, _| Ok(()));
        app.jobs.pause();
        app.jobs
            .push(app.store.as_ref(), evaluate("aaa"), NOW)
            .unwrap();
        assert_eq!(app.jobs.run_due(&app).unwrap(), 0);
        // Another server had the database and died while running it.
        app.store
            .exec("UPDATE jobs SET state = 'running', attempts = 1", &[])
            .unwrap();
        app.jobs.resume();
        assert_eq!(app.jobs.run_due(&app).unwrap(), 1);
    });
}

#[test]
fn pushing_a_failing_job_again_does_not_hide_that_it_fails() {
    on_each_database(|open| {
        let clock = Arc::new(ManualClock::new(NOW));
        let app = app_on(open(), &clock, |_, _| anyhow::bail!("bro\0ken"));
        // As the sweep does, every five minutes.
        for _ in 0..12 {
            app.jobs
                .push(app.store.as_ref(), evaluate("aaa"), clock.now())
                .unwrap();
            app.jobs.run_due(&app).unwrap();
            clock.advance(300);
        }
        let failed = app.jobs.failed(app.store.as_ref()).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].attempts, 5);
        assert!(failed[0].error.contains("ken"), "{}", failed[0].error);
    });
}

#[test]
fn a_failed_job_of_an_unknown_kind_does_not_hide_the_others() {
    on_each_database(|open| {
        let clock = Arc::new(ManualClock::new(NOW));
        let app = app_on(open(), &clock, |_, _| anyhow::bail!("broken"));
        app.store
            .exec(
                "INSERT INTO jobs (job, state, not_before, attempts, last_error, created_at, updated_at) \
                 VALUES ('{\"kind\":\"from_the_future\"}', 'failed', 1, 5, 'unknown', 1, 2), \
                 ('{\"kind\":\"sweep\"}', 'failed', 1, 5, 'broken', 1, 1)",
                &[],
            )
            .unwrap();
        let failed = app.jobs.failed(app.store.as_ref()).unwrap();
        assert_eq!(failed.len(), 2);
        assert_eq!(
            failed[0].job,
            Err("{\"kind\":\"from_the_future\"}".to_string())
        );
        assert_eq!(failed[1].job, Ok(Job::Sweep));
    });
}

// --- One server per database ---------------------------------------------------------------------

const SHORT: Duration = Duration::from_millis(300);

fn check_lock(take: impl Fn(Duration) -> anyhow::Result<ServerLock> + Sync) {
    let first = take(SHORT).unwrap();
    let error = take(SHORT).err().expect("refused").to_string();
    assert!(error.contains("another preci-server"), "{error}");
    assert!(error.contains("Stop the other one"), "{error}");
    // One that is still waiting gets it when the first one stops.
    std::thread::scope(|scope| {
        let second = scope.spawn(|| take(Duration::from_secs(30)).map(drop));
        std::thread::sleep(SHORT);
        drop(first);
        second.join().unwrap().unwrap();
    });
    // Also from a lock that was watched.
    let clock = Arc::new(ManualClock::new(NOW));
    let watched = take(SHORT).unwrap().watch(&Jobs::new(clock));
    assert!(take(SHORT).is_err());
    drop(watched);
    take(SHORT).unwrap();
}

#[test]
fn only_one_server_uses_an_sqlite_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preci.db");
    drop(open_sqlite(&path).unwrap());
    check_lock(|wait| lock_sqlite(&path, wait));
    // Another folder is another server.
    let other = tempfile::tempdir().unwrap();
    let _first = lock_sqlite(&path, SHORT).unwrap();
    lock_sqlite(&other.path().join("preci.db"), SHORT).unwrap();
}

#[test]
fn only_one_server_uses_a_postgres_database() {
    let Some(schema) = PgSchema::create() else {
        eprintln!("PRECI_TEST_POSTGRES_URL is not set: skipped");
        return;
    };
    check_lock(|wait| lock_postgres(&schema.url, wait));
}

#[test]
fn losing_the_postgres_lock_stops_jobs_until_it_is_back() {
    let Some(schema) = PgSchema::create() else {
        eprintln!("PRECI_TEST_POSTGRES_URL is not set: skipped");
        return;
    };
    let clock = Arc::new(ManualClock::new(NOW));
    let app = app_on(schema.open(), &clock, |_, _| Ok(()));
    let _lock = lock_postgres(&schema.url, SHORT).unwrap().watch(&app.jobs);
    let key = format!("SELECT hashtext('{}') AS n", schema.name);
    let key = schema.admin.query(&key, &[]).unwrap()[0].int("n").unwrap();
    // The database ends that connection, and another server is quicker to take the lock.
    let holder = format!(
        "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND objid = {}",
        key as u32
    );
    let pid = schema.admin.query(&holder, &[]).unwrap()[0]
        .int("pid")
        .unwrap();
    schema
        .admin
        .query(&format!("SELECT pg_terminate_backend({pid}) AS n"), &[])
        .unwrap();
    let second = lock_postgres(&schema.url, Duration::from_secs(1)).unwrap();

    let runs_within = |limit: Duration| {
        app.jobs
            .push(app.store.as_ref(), evaluate("aaa"), NOW)
            .unwrap();
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if app.jobs.run_due(&app).unwrap() > 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    };
    std::thread::sleep(Duration::from_secs(4));
    assert!(!runs_within(Duration::from_secs(1)));
    drop(second);
    assert!(runs_within(Duration::from_secs(15)));
}

// --- What both databases refuse ------------------------------------------------------------------

#[test]
fn text_with_a_nul_is_refused_by_both() {
    on_each_database(|open| {
        let store = open();
        let args = vals!["a\0b"];
        let find = "SELECT key FROM settings WHERE key = $1";
        let error = store.query(find, &args).unwrap_err();
        assert!(error.is::<HasNul>(), "{error:#}");
        let remove = "DELETE FROM settings WHERE key = $1";
        assert!(store.exec(remove, &args).unwrap_err().is::<HasNul>());
        let in_tx = store.tx(&mut |tx| tx.exec(remove, &args).map(drop));
        assert!(in_tx.unwrap_err().is::<HasNul>());
    });
}

#[test]
fn a_newer_database_is_left_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preci.db");
    let check = |store: Arc<dyn Store>, reopen: &dyn Fn() -> anyhow::Result<Arc<dyn Store>>| {
        // The newer version had no use for this table.
        store.exec("DROP TABLE savings", &[]).unwrap();
        store
            .exec(
                "UPDATE settings SET value = '999' WHERE key = 'schema_version'",
                &[],
            )
            .unwrap();
        let error = format!("{:#}", reopen().err().expect("refused"));
        assert!(error.contains("newer"), "{error}");
        assert!(store.query("SELECT * FROM savings", &[]).is_err());
    };
    check(open_sqlite(&path).unwrap(), &|| open_sqlite(&path));
    match PgSchema::create() {
        Some(schema) => check(schema.open(), &|| open_postgres(&schema.url)),
        None => eprintln!("PRECI_TEST_POSTGRES_URL is not set: SQLite only"),
    }
}

#[cfg(unix)]
#[test]
fn database_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let path = dir.path().join("preci.db");
    let store = open_sqlite(&path).unwrap();
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&dir.path().join("preci.db-wal")), 0o600);
    drop(store);
    // An old file with loose permissions is tightened.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    drop(open_sqlite(&path).unwrap());
    assert_eq!(mode(&path), 0o600);
}

#[cfg(not(unix))]
#[test]
fn database_file_is_created_in_a_missing_folder() {
    let dir = tempfile::tempdir().unwrap();
    let path: &Path = &dir.path().join("new").join("preci.db");
    drop(open_sqlite(path).unwrap());
    assert!(path.exists());
}
