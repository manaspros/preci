use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use preci_core::report::Novelty;
use rusqlite::{Connection, params};

/// Outcome history per failure fingerprint, stored in the `history` table of
/// `index.db`. The table is created idempotently so whichever crate opens the
/// database first can set it up.
pub struct History {
    conn: Connection,
}

/// What [`History::summary`] knows about one fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub passes: u32,
    pub failures: u32,
    pub flaky: bool,
}

impl History {
    pub fn open(conn_path: &Path) -> Result<History> {
        let conn = Connection::open(conn_path)
            .with_context(|| format!("could not open {}", conn_path.display()))?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS history (
                fingerprint TEXT NOT NULL,
                input_hash  TEXT NOT NULL,
                \"commit\"    TEXT NOT NULL,
                outcome     INTEGER NOT NULL,
                at          INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS history_fp ON history (fingerprint, input_hash);",
        )?;
        Ok(History { conn })
    }

    /// Delete all outcomes, and the table with them. The runs in the same file stay.
    pub fn delete(self) -> Result<()> {
        self.conn.execute_batch("DROP TABLE history")?;
        Ok(())
    }

    /// Record one outcome. `passed` is true when the test passed on this input.
    pub fn record(&self, fp: &str, input_hash: &str, commit: &str, passed: bool) -> Result<()> {
        let at = time::OffsetDateTime::now_utc().unix_timestamp();
        self.conn.execute(
            "INSERT INTO history (fingerprint, input_hash, \"commit\", outcome, at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![fp, input_hash, commit, i64::from(passed), at],
        )?;
        Ok(())
    }

    /// True when any outcome (pass or fail) is recorded for `fp` at `commit`. The run pipeline
    /// uses this to decide whether a base probe is still needed.
    pub fn has_result_at(&self, fp: &str, commit: &str) -> Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM history WHERE fingerprint = ?1 AND \"commit\" = ?2",
            params![fp, commit],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// How often `fp` passed and failed, and whether any single input saw both outcomes.
    pub fn summary(&self, fp: &str) -> Result<Summary> {
        let count = |outcome: i64| -> Result<u32> {
            Ok(self.conn.query_row(
                "SELECT COUNT(*) FROM history WHERE fingerprint = ?1 AND outcome = ?2",
                params![fp, outcome],
                |r| r.get(0),
            )?)
        };
        let flaky: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM (SELECT input_hash FROM history WHERE fingerprint = ?1
             GROUP BY input_hash HAVING COUNT(DISTINCT outcome) = 2)",
            params![fp],
            |r| r.get(0),
        )?;
        Ok(Summary {
            passes: count(1)?,
            failures: count(0)?,
            flaky: flaky > 0,
        })
    }

    /// How often `fp` passed and failed with exactly this input.
    pub fn at_input(&self, fp: &str, input_hash: &str) -> Result<Summary> {
        let (passes, failures): (u32, u32) = self.conn.query_row(
            "SELECT COALESCE(SUM(outcome = 1), 0), COALESCE(SUM(outcome = 0), 0)
             FROM history WHERE fingerprint = ?1 AND input_hash = ?2",
            params![fp, input_hash],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Summary {
            passes,
            failures,
            flaky: passes > 0 && failures > 0,
        })
    }

    /// Flaky if the same input hash has both outcomes; BaseFailing if the fingerprint failed at
    /// `base_commit`; New if it is only known to have passed there, or if there is no base to
    /// compare with; Unknown if nobody asked the base.
    pub fn classify(
        &self,
        fp: &str,
        input_hash: &str,
        base_commit: Option<&str>,
    ) -> Result<Novelty> {
        let outcomes: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT outcome) FROM history WHERE fingerprint = ?1 AND input_hash = ?2",
            params![fp, input_hash],
            |r| r.get(0),
        )?;
        if outcomes >= 2 {
            return Ok(Novelty::Flaky);
        }
        if let Some(base) = base_commit {
            let failed: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM history WHERE fingerprint = ?1 AND \"commit\" = ?2 AND outcome = 0",
                params![fp, base],
                |r| r.get(0),
            )?;
            if failed > 0 {
                return Ok(Novelty::BaseFailing);
            }
            if !self.has_result_at(fp, base)? {
                return Ok(Novelty::Unknown);
            }
        }
        Ok(Novelty::New)
    }
}
