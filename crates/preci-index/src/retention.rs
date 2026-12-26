//! Keeping the index and the run logs bounded: drop the oldest runs past a count or a size budget.

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::Result;
use preci_core::report::RunReport;
use rusqlite::{Connection, params};

use crate::ingest;

struct RunInfo {
    id: String,
    /// Stored report and indexed log text, plus the log files on disk.
    size: u64,
    dir: Option<PathBuf>,
}

/// The directory that holds a run's logs, but only when it is `.../runs/<run id>`.
/// Anything else is left alone.
fn run_dir(report: &RunReport) -> Option<PathBuf> {
    let id = &report.id.0;
    let mut dir: Option<PathBuf> = None;
    for c in &report.checks {
        let parent = c.log_path.parent()?;
        if parent.file_name()?.to_str()? != id || parent.parent()?.file_name()?.to_str()? != "runs"
        {
            return None;
        }
        match &dir {
            Some(d) if d != parent => return None,
            _ => dir = Some(parent.to_path_buf()),
        }
    }
    dir
}

fn log_bytes(report: &RunReport) -> u64 {
    let mut seen = HashSet::new();
    report
        .checks
        .iter()
        .filter(|c| seen.insert(c.log_path.clone()))
        .filter_map(|c| std::fs::metadata(&c.log_path).ok())
        .map(|m| m.len())
        .sum()
}

/// Walks runs newest to oldest and keeps them while both budgets hold. The first run that does
/// not fit ends the walk, so every older run goes too, but not one that `spare` names; the newest run is
/// always kept.
/// Returns the log directories of the pruned runs; the caller deletes them after the commit.
pub(crate) fn prune(
    conn: &Connection,
    keep_runs: usize,
    max_bytes: u64,
    spare: &dyn Fn(&[RunReport], usize) -> HashSet<String>,
) -> Result<Vec<PathBuf>> {
    let mut reports = Vec::new();
    let runs: Vec<RunInfo> = {
        let mut stmt = conn.prepare(
            "SELECT r.id, r.report_json,
                    length(r.report_json)
                      + COALESCE((SELECT sum(length(c.body)) FROM chunks c WHERE c.run = r.id), 0)
             FROM runs r ORDER BY r.created_at DESC, r.rowid DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? as u64,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, json, indexed) = row?;
            let report: Option<RunReport> = serde_json::from_str(&json).ok();
            out.push(RunInfo {
                size: indexed + report.as_ref().map_or(0, log_bytes),
                dir: report.as_ref().and_then(run_dir),
                id,
            });
            // One that this version can't read is not kept for what it says.
            reports.extend(report);
        }
        out
    };
    let mut kept = 0usize;
    let mut bytes = 0u64;
    for run in &runs {
        let fits = kept < keep_runs && bytes.saturating_add(run.size) <= max_bytes;
        if kept > 0 && !fits {
            break;
        }
        kept += 1;
        bytes = bytes.saturating_add(run.size);
    }
    if kept == runs.len() {
        return Ok(Vec::new());
    }
    let ids: HashSet<&str> = runs[..kept].iter().map(|run| run.id.as_str()).collect();
    let readable = reports.iter().take_while(|r| ids.contains(&*r.id.0));
    let spared = spare(&reports, readable.count());
    let mut dirs = Vec::new();
    for run in runs.into_iter().skip(kept) {
        if spared.contains(&run.id) {
            continue;
        }
        ingest::clear_run(conn, &run.id)?;
        conn.execute("DELETE FROM runs WHERE id = ?1", params![run.id])?;
        dirs.extend(run.dir);
    }
    Ok(dirs)
}
