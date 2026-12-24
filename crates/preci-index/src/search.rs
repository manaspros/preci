//! Searching chunks: BM25 over the word table merged with the trigram table.

use std::collections::HashSet;

use anyhow::Result;
use rusqlite::{Connection, params_from_iter, types::Value};

use crate::ingest;

pub const DEFAULT_LIMIT: usize = 5;
pub const MAX_LIMIT: usize = 20;
const SNIPPET_CHARS: usize = 300;
/// Reciprocal-rank-fusion constant.
const RRF_K: f64 = 60.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub run: String,
    pub check: String,
    pub from: u64,
    pub to: u64,
    /// At most 300 characters.
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    pub text: String,
    pub run: Option<String>,
    pub check: Option<String>,
    /// Defaults to 5, capped at 20.
    pub limit: usize,
}

impl Default for SearchQuery {
    fn default() -> Self {
        SearchQuery {
            text: String::new(),
            run: None,
            check: None,
            limit: DEFAULT_LIMIT,
        }
    }
}

/// Words as an FTS5 AND query. Every token is quoted so query syntax in user text is inert.
fn words_query(text: &str) -> Option<String> {
    let toks: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{t}\""))
        .collect();
    (!toks.is_empty()).then(|| toks.join(" "))
}

/// The whole text as one quoted phrase; the trigram table needs at least 3 characters.
fn trigram_query(text: &str) -> Option<String> {
    let t = text.trim();
    (t.chars().count() >= 3).then(|| format!("\"{}\"", t.replace('"', "\"\"")))
}

struct Row {
    id: i64,
    run: String,
    check: String,
    from: u64,
    to: u64,
    body: String,
}

fn run_match(
    conn: &Connection,
    table: &str,
    fts: &str,
    q: &SearchQuery,
    limit: usize,
) -> Result<Vec<Row>> {
    let mut sql = format!(
        "SELECT c.id, c.run, c.check_name, c.from_line, c.to_line, c.body
         FROM {table} JOIN chunks c ON c.id = {table}.rowid
         WHERE {table} MATCH ?1"
    );
    let mut args: Vec<Value> = vec![Value::Text(fts.to_string())];
    if let Some(run) = &q.run {
        args.push(Value::Text(run.clone()));
        sql.push_str(&format!(" AND c.run = ?{}", args.len()));
    }
    if let Some(check) = &q.check {
        args.push(Value::Text(check.clone()));
        sql.push_str(&format!(" AND c.check_name = ?{}", args.len()));
    }
    args.push(Value::Integer(limit as i64));
    sql.push_str(&format!(" ORDER BY bm25({table}) LIMIT ?{}", args.len()));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), |r| {
        Ok(Row {
            id: r.get(0)?,
            run: r.get(1)?,
            check: r.get(2)?,
            from: r.get::<_, i64>(3)? as u64,
            to: r.get::<_, i64>(4)? as u64,
            body: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Indexes passing checks that were stored lazily, limited to what the query could match.
pub(crate) fn index_pending(conn: &Connection, q: &SearchQuery) -> Result<()> {
    let mut sql = String::from("SELECT run, check_name, log_path FROM lazy_checks WHERE 1 = 1");
    let mut args: Vec<Value> = vec![];
    if let Some(run) = &q.run {
        args.push(Value::Text(run.clone()));
        sql.push_str(&format!(" AND run = ?{}", args.len()));
    }
    if let Some(check) = &q.check {
        args.push(Value::Text(check.clone()));
        sql.push_str(&format!(" AND check_name = ?{}", args.len()));
    }
    let pending: Vec<(String, String, String)> = {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (run, check, log) in pending {
        ingest::index_log(conn, &run, &check, std::path::Path::new(&log), &[])?;
    }
    Ok(())
}

pub(crate) fn search(conn: &Connection, q: &SearchQuery) -> Result<Vec<Hit>> {
    let limit = match q.limit {
        0 => DEFAULT_LIMIT,
        n => n.min(MAX_LIMIT),
    };
    let word_rows = match words_query(&q.text) {
        Some(f) => run_match(conn, "chunks_words", &f, q, limit)?,
        None => vec![],
    };
    let tri_rows = match trigram_query(&q.text) {
        Some(f) => run_match(conn, "chunks_tri", &f, q, limit)?,
        None => vec![],
    };

    // Merge the two ranked lists by reciprocal rank; BM25 scores are not comparable across tables.
    let mut scored: Vec<(f64, Row)> = Vec::new();
    for rows in [word_rows, tri_rows] {
        for (rank, row) in rows.into_iter().enumerate() {
            let s = 1.0 / (RRF_K + rank as f64 + 1.0);
            match scored.iter_mut().find(|(_, r)| r.id == row.id) {
                Some((total, _)) => *total += s,
                None => scored.push((s, row)),
            }
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));

    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    for (_, r) in scored {
        if !seen.insert((r.run.clone(), r.check.clone(), r.from)) {
            continue;
        }
        hits.push(Hit {
            snippet: snippet(&r.body, &q.text),
            run: r.run,
            check: r.check,
            from: r.from,
            to: r.to,
        });
        if hits.len() == limit {
            break;
        }
    }
    Ok(hits)
}

/// The line that best matches the query (the whole phrase, else the first word found),
/// cut to 300 characters around the match.
fn snippet(body: &str, text: &str) -> String {
    let needle = text.trim().to_lowercase();
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect();
    let lines: Vec<&str> = body.lines().collect();
    let lower: Vec<String> = lines.iter().map(|l| l.to_lowercase()).collect();
    let idx = lower
        .iter()
        .position(|l| !needle.is_empty() && l.contains(&needle))
        .or_else(|| {
            lower
                .iter()
                .position(|l| words.iter().any(|w| l.contains(w)))
        })
        .unwrap_or(0);
    let line = lines.get(idx).copied().unwrap_or("").trim();
    clip_around(line, &needle, SNIPPET_CHARS)
}

fn clip_around(line: &str, needle: &str, max: usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= max {
        return line.to_string();
    }
    let lower = line.to_lowercase();
    let match_char = lower
        .find(needle)
        .filter(|_| !needle.is_empty())
        .map(|b| lower[..b].chars().count())
        .unwrap_or(0);
    let start = match_char.saturating_sub(max / 3).min(chars.len() - max);
    chars[start..start + max].iter().collect()
}
