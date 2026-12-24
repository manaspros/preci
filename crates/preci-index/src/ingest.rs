//! Reading a log file into chunks and writing them to the index.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::Result;
use preci_core::report::{CheckResult, CheckStatus};
use rusqlite::{Connection, params};

/// Lines per generic window chunk.
pub(crate) const WINDOW: u64 = 32;
/// A single failure chunk never holds more than this many lines.
pub(crate) const MAX_FAILURE_LINES: u64 = 200;
/// Longer lines are cut so one minified line cannot bloat the index.
const MAX_LINE_CHARS: usize = 2000;

pub(crate) struct Chunk {
    pub from: u64,
    pub to: u64,
    pub body: String,
}

/// Failed and timed-out checks, and any check that carries failures, are indexed right away.
pub(crate) fn is_failing(c: &CheckResult) -> bool {
    matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut) || !c.failures.is_empty()
}

fn push_line(buf: &mut String, line: &str) {
    if !buf.is_empty() {
        buf.push('\n');
    }
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((i, _)) => buf.push_str(&line[..i]),
        None => buf.push_str(line),
    }
}

/// Streams the log once and returns the failure chunks (first) and the 32-line windows.
pub(crate) fn chunk_log(path: &Path, failure_ranges: &[(u64, u64)]) -> Result<Vec<Chunk>> {
    let mut reader = BufReader::new(File::open(path)?);
    let ranges: Vec<(u64, u64)> = failure_ranges
        .iter()
        .filter(|(f, t)| *f >= 1 && t >= f)
        .map(|&(f, t)| (f, t.min(f + MAX_FAILURE_LINES - 1)))
        .collect();
    let mut failure_bufs: Vec<String> = vec![String::new(); ranges.len()];
    let mut failure_seen = vec![0u64; ranges.len()];
    let mut windows: Vec<Chunk> = Vec::new();
    let mut win = String::new();
    let mut win_from = 1u64;
    let mut n = 0u64;
    let mut raw = Vec::new();
    loop {
        raw.clear();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        n += 1;
        let text = String::from_utf8_lossy(&raw);
        let line = text.trim_end_matches(['\n', '\r']);
        for (i, (f, t)) in ranges.iter().enumerate() {
            if n >= *f && n <= *t {
                push_line(&mut failure_bufs[i], line);
                failure_seen[i] += 1;
            }
        }
        push_line(&mut win, line);
        if n - win_from + 1 == WINDOW {
            windows.push(Chunk {
                from: win_from,
                to: n,
                body: std::mem::take(&mut win),
            });
            win_from = n + 1;
        }
    }
    if n >= win_from {
        windows.push(Chunk {
            from: win_from,
            to: n,
            body: win,
        });
    }
    let mut out = Vec::new();
    for (i, (f, t)) in ranges.iter().enumerate() {
        if failure_seen[i] > 0 {
            out.push(Chunk {
                from: *f,
                to: (*t).min(f + failure_seen[i] - 1),
                body: std::mem::take(&mut failure_bufs[i]),
            });
        }
    }
    out.extend(windows);
    Ok(out)
}

/// Replaces the chunks of one check. A failure chunk and a window may start on the same line and
/// both are kept; only an identical range collapses into one row.
pub(crate) fn index_log(
    conn: &Connection,
    run: &str,
    check: &str,
    log_path: &Path,
    ranges: &[(u64, u64)],
) -> Result<()> {
    clear_check(conn, run, check)?;
    let chunks = match chunk_log(log_path, ranges) {
        Ok(c) => c,
        // A log that was removed or never written has nothing to index.
        Err(e) if is_missing(&e) => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut stmt = conn.prepare_cached(
        "INSERT OR IGNORE INTO chunks (run, check_name, from_line, to_line, body)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for c in chunks {
        stmt.execute(params![run, check, c.from as i64, c.to as i64, c.body])?;
    }
    Ok(())
}

fn is_missing(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
}

pub(crate) fn clear_check(conn: &Connection, run: &str, check: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM chunks WHERE run = ?1 AND check_name = ?2",
        params![run, check],
    )?;
    conn.execute(
        "DELETE FROM lazy_checks WHERE run = ?1 AND check_name = ?2",
        params![run, check],
    )?;
    Ok(())
}

pub(crate) fn clear_run(conn: &Connection, run: &str) -> Result<()> {
    conn.execute("DELETE FROM chunks WHERE run = ?1", params![run])?;
    conn.execute("DELETE FROM lazy_checks WHERE run = ?1", params![run])?;
    Ok(())
}
