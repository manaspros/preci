//! SQLite FTS5 index over run logs and stored run reports.
//!
//! Failing checks are indexed when a run is ingested; passing checks are indexed the first time a
//! search could reach them. Every connection uses WAL with a 5 s busy timeout, and every write
//! runs in an immediate transaction so concurrent preci processes queue instead of failing.

mod ingest;
mod retention;
mod search;

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use preci_core::report::RunReport;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

pub use search::{Hit, SearchQuery};

/// Most lines `log_range` returns.
pub const MAX_RANGE_LINES: u64 = 200;

const SCHEMA: &str = include_str!("schema.sql");

pub struct Index {
    conn: Mutex<Connection>,
}

impl Index {
    pub fn open(path: &Path) -> Result<Index> {
        preci_core::proc::tripwire("index");
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn =
            Connection::open(path).with_context(|| format!("opening index {}", path.display()))?;
        // Set before anything else so the WAL switch and schema creation wait for other writers.
        conn.busy_timeout(Duration::from_millis(5000))?;
        enable_wal(&conn).map_err(friendly)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let idx = Index {
            conn: Mutex::new(conn),
        };
        idx.write(|tx| Ok(tx.execute_batch(SCHEMA)?))?;
        Ok(idx)
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.conn();
        let run = || -> Result<T> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        };
        run().map_err(friendly)
    }

    /// Stores the report and indexes its logs. Failing checks are always indexed now; passing
    /// checks are indexed now only when `eager`, otherwise on first search.
    pub fn ingest(&self, report: &RunReport, eager: bool) -> Result<()> {
        self.write(|tx| {
            save_report_tx(tx, report)?;
            let run = &report.id.0;
            ingest::clear_run(tx, run)?;
            for c in &report.checks {
                if eager || ingest::is_failing(c) {
                    let ranges: Vec<(u64, u64)> =
                        c.failures.iter().filter_map(|f| f.log_lines).collect();
                    ingest::index_log(tx, run, &c.name, &c.log_path, &ranges)?;
                } else {
                    tx.execute(
                        "INSERT OR REPLACE INTO lazy_checks (run, check_name, log_path)
                         VALUES (?1, ?2, ?3)",
                        params![run, c.name, c.log_path.to_string_lossy()],
                    )?;
                }
            }
            Ok(())
        })
    }

    pub fn search(&self, q: &SearchQuery) -> Result<Vec<Hit>> {
        let has_pending: bool =
            self.conn()
                .query_row("SELECT EXISTS (SELECT 1 FROM lazy_checks)", [], |r| {
                    r.get(0)
                })?;
        if has_pending {
            self.write(|tx| search::index_pending(tx, q))?;
        }
        search::search(&self.conn(), q).map_err(friendly)
    }

    /// Lines `from..=to` (1-based) of a check's log, at most 200 lines.
    pub fn log_range(&self, run: &str, check: &str, from: u64, to: u64) -> Result<String> {
        let report = self
            .report(run)?
            .ok_or_else(|| anyhow!("run {run} is not in the index"))?;
        let c = report
            .checks
            .iter()
            .find(|c| c.name == check)
            .ok_or_else(|| anyhow!("run {run} has no check named {check}"))?;
        let from = from.max(1);
        let to = to.min(from.saturating_add(MAX_RANGE_LINES - 1));
        let file = fs::File::open(&c.log_path)
            .with_context(|| format!("opening log {}", c.log_path.display()))?;
        let mut out = String::new();
        let mut reader = std::io::BufReader::new(file);
        let mut raw = Vec::new();
        let mut n = 0u64;
        loop {
            raw.clear();
            if std::io::BufRead::read_until(&mut reader, b'\n', &mut raw)? == 0 || n >= to {
                break;
            }
            n += 1;
            if n >= from {
                let text = String::from_utf8_lossy(&raw);
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text.trim_end_matches(['\n', '\r']));
            }
        }
        Ok(out)
    }

    /// Drops every saved hosted run (ids `gh_…`, see `preci ci`) and returns their ids.
    pub fn forget_hosted(&self) -> Result<Vec<String>> {
        self.write(|tx| {
            let ids: Vec<String> = tx
                .prepare("SELECT id FROM runs WHERE id LIKE 'gh~_%' ESCAPE '~'")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for id in &ids {
                ingest::clear_run(tx, id)?;
                tx.execute("DELETE FROM runs WHERE id = ?1", [id])?;
            }
            Ok(ids)
        })
    }

    pub fn save_report(&self, r: &RunReport) -> Result<()> {
        self.write(|tx| save_report_tx(tx, r))
    }

    pub fn report(&self, run: &str) -> Result<Option<RunReport>> {
        let json: Option<String> = self
            .conn()
            .query_row("SELECT report_json FROM runs WHERE id = ?1", [run], |r| {
                r.get(0)
            })
            .optional()?;
        json.map(|j| Ok(serde_json::from_str(&j)?)).transpose()
    }

    pub fn latest(&self) -> Result<Option<RunReport>> {
        let json: Option<String> = self
            .conn()
            .query_row(
                "SELECT report_json FROM runs WHERE id NOT LIKE 'gh~_%' ESCAPE '~'
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        json.map(|j| Ok(serde_json::from_str(&j)?)).transpose()
    }

    /// Hands the saved runs of exactly `commit` (a full commit id) to `look`, newest first. `clean`: see
    /// [`RunReport::clean`].
    pub fn runs_of_commit(
        &self,
        commit: &str,
        clean: bool,
        mut look: impl FnMut(RunReport),
    ) -> Result<()> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT report_json FROM runs WHERE \"commit\" = ?1 AND id NOT LIKE 'gh~_%' ESCAPE '~'
             AND COALESCE(json_extract(report_json, '$.clean'), 0) = ?2
             ORDER BY created_at DESC, rowid DESC",
        )?;
        let rows = stmt.query_map(params![commit, clean], |r| r.get::<_, String>(0))?;
        for json in rows {
            // One that this version can't read hides none of the others.
            if let Ok(report) = serde_json::from_str(&json?) {
                look(report);
            }
        }
        Ok(())
    }

    /// The newest `limit` reports, newest first.
    pub fn recent_reports(&self, limit: usize) -> Result<Vec<RunReport>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT report_json FROM runs WHERE id NOT LIKE 'gh~_%' ESCAPE '~'
             ORDER BY created_at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for json in rows {
            out.push(serde_json::from_str(&json?)?);
        }
        Ok(out)
    }

    /// Drops the oldest runs beyond `keep_runs` (default 50) or `max_bytes` (default 500 MB).
    /// The size counts the stored report, the indexed text and the run's log files, and a pruned
    /// run's log directory (`.../runs/<run id>`) is deleted with it.
    pub fn prune(&self, keep_runs: usize, max_bytes: u64) -> Result<()> {
        self.prune_except(keep_runs, max_bytes, |_, _| HashSet::new())
    }

    /// The same, but the runs that `spare` names stay as well. It gets all reports, newest first, and
    /// how many of them stay in any case. It isn't asked when nothing has to go.
    pub fn prune_except(
        &self,
        keep_runs: usize,
        max_bytes: u64,
        spare: impl Fn(&[RunReport], usize) -> HashSet<String>,
    ) -> Result<()> {
        let dirs = self.write(|tx| retention::prune(tx, keep_runs, max_bytes, &spare))?;
        for dir in dirs {
            match fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(anyhow!(
                        "could not remove old run logs at {} ({e}). The index was pruned. \
                         Delete that folder by hand, or run: preci doctor",
                        dir.display()
                    ));
                }
            }
        }
        Ok(())
    }
}

fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// Turns a "database is locked" failure into a message that says what to do next.
fn friendly(e: anyhow::Error) -> anyhow::Error {
    if e.downcast_ref::<rusqlite::Error>().is_some_and(is_busy) {
        anyhow!(
            "preci's log index is busy (another preci is writing). Try again, or run: preci doctor"
        )
    } else {
        e
    }
}

/// Switching to WAL, and even reading the journal mode, can fail with "database is locked"
/// without consulting the busy timeout while another connection is mid-write, so both steps
/// retry here until a 5 s deadline. Once the file is in WAL mode this is a no-op.
fn enable_wal(conn: &Connection) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_millis(5000);
    loop {
        let step = || -> rusqlite::Result<bool> {
            let mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
            if mode.eq_ignore_ascii_case("wal") {
                return Ok(true);
            }
            conn.pragma_update(None, "journal_mode", "WAL")?;
            Ok(true)
        };
        match step() {
            Ok(_) => return Ok(()),
            Err(e) if is_busy(&e) && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn save_report_tx(tx: &Transaction<'_>, r: &RunReport) -> Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO runs (id, \"commit\", report_json, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![r.id.0, r.commit, serde_json::to_string(r)?, r.started_at],
    )?;
    Ok(())
}
