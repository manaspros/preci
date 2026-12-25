//! Fallback extraction for checks nothing else can parse.
//!
//! Takes windows around the last few error lines (3 lines before, 8 after) plus the tail of the
//! log. This was the best single-shot method in the LogDx-CI study. The log is read from the end
//! in chunks, so a multi-gigabyte log is never held in memory.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::LazyLock;

use preci_core::config::CheckKind;
use preci_core::hash::canonical_hash;
use preci_core::report::{Failure, Novelty};
use regex::bytes::Regex;

use crate::budget::clip;

const MAX_ERROR_LINES: usize = 5;
const LINES_BEFORE: u64 = 3;
const LINES_AFTER: u64 = 8;
const TAIL_LINES: u64 = 20;
const CHUNK: u64 = 1 << 20;
/// How far from an error line we look for its neighbours; longer lines are cut off.
const WINDOW_BYTES: u64 = 64 * 1024;
const MAX_LINE_CHARS: usize = 300;

pub(crate) static ERROR_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("(?i)error|fail|panic|exception|assert|✗").expect("error pattern is valid")
});
/// Where the lines that look like errors are. A word inside a name with underscores, such as
/// `FAILURE` in the setting `CACHE_ON_FAILURE`, is no error. Underscores around a word don't
/// make it a name.
fn error_words(text: &[u8]) -> impl Iterator<Item = usize> + '_ {
    let of_name = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    ERROR_LINE.find_iter(text).filter_map(move |m| {
        let from = text[..m.start()].iter().rposition(|b| !of_name(b));
        let to = text[m.end()..].iter().position(|b| !of_name(b));
        let name = &text[from.map_or(0, |p| p + 1)..to.map_or(text.len(), |p| m.end() + p)];
        let parts = name.split(|&b| b == b'_').filter(|part| !part.is_empty());
        (parts.count() < 2).then_some(m.start())
    })
}

/// Whether `line` looks like an error.
pub(crate) fn says_error(line: &str) -> bool {
    error_words(line.as_bytes()).next().is_some()
}

/// CSI sequences (colors, cursor moves), OSC sequences (titles, hyperlinks) and two-byte escapes. Also
/// in the `#x1B` spelling that pytest's JUnit writer leaves, because XML can't hold the character.
pub(crate) static ANSI: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"(?:\x1b|#x1B)\[[0-?]*[ -/]*[@-~]",
        r"|(?:\x1b|#x1B)\][^\x07\x1b\n]*?(?:\x07|#x07|\x1b\\|#x1B\\)",
        r"|\x1b[@-Z\\-_]"
    ))
    .expect("ansi pattern")
});

/// `text` without colors and other codes for a terminal.
pub fn without_colors(text: &str) -> std::borrow::Cow<'_, str> {
    ANSI.replace_all(text, "")
}

static FILE_LINE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?:^|[\s(\[])([\w./\\-]+\.[A-Za-z]{1,5}):(\d+)").expect("file:line pattern")
});

/// One line of the log: where it starts, and its 1-based line number.
struct Hit {
    offset: u64,
    number: u64,
}

/// The first line of the detail of a failure from here: preci knows where words of an error are, but
/// not what failed.
const UNREAD: &str = "preci can't read this output. The lines around an error:";

/// The same line for [`beside`].
const BESIDE: &str = "preci read only warnings. What else the check printed:";

/// Whether `f` is only a piece of a log, around a word such as `error` or beside warnings.
pub(crate) fn is_unread(f: &Failure) -> bool {
    let is = |d: &str| d.starts_with(UNREAD) || d.starts_with(BESIDE);
    f.detail.as_deref().is_some_and(is)
}

/// The lines of the log that such a failure has, with their numbers.
pub(crate) fn window_of(f: &Failure) -> impl Iterator<Item = (u64, &str)> {
    let detail = f.detail.as_deref().unwrap_or("");
    let lines = detail
        .strip_prefix(UNREAD)
        .unwrap_or("")
        .trim_start_matches('\n');
    let (from, to) = f.log_lines.unwrap_or((1, 0));
    (from..=to).zip(lines.split('\n'))
}

pub fn fallback_failures(check: &str, kind: CheckKind, log: &Path) -> Vec<Failure> {
    extract(check, kind, log).unwrap_or_default()
}

fn extract(check: &str, kind: CheckKind, log: &Path) -> std::io::Result<Vec<Failure>> {
    let mut file = File::open(log)?;
    let size = file.metadata()?.len();
    if size == 0 {
        return Ok(Vec::new());
    }
    let (total_lines, partial_last) = count_lines(&mut file)?;
    let hits = last_error_lines(&mut file, size, total_lines, partial_last)?;

    // Collect every line we will show, keyed by line number, then merge touching windows.
    let mut lines: BTreeMap<u64, String> = BTreeMap::new();
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for hit in &hits {
        let window = read_window(&mut file, size, hit)?;
        let start = hit.number - window.before.len() as u64;
        let end = hit.number + window.after.len() as u64;
        for (i, text) in window.before.into_iter().enumerate() {
            lines.insert(start + i as u64, text);
        }
        lines.insert(hit.number, window.line);
        for (i, text) in window.after.into_iter().enumerate() {
            lines.insert(hit.number + 1 + i as u64, text);
        }
        ranges.push((start, end));
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (s, e) in ranges {
        match merged.last_mut() {
            Some(last) if s <= last.1 + 1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }

    let tail = read_tail(&mut file, size, total_lines)?;
    let tail_start = total_lines + 1 - tail.len() as u64;

    if merged.is_empty() {
        // No error lines at all: the tail is the best we have.
        let message = tail
            .iter()
            .rev()
            .find(|l| !l.trim().is_empty())
            .map_or_else(|| "(no output)".to_string(), |l| l.trim().to_string());
        let detail = tail.join("\n");
        return Ok(vec![build(
            check,
            kind,
            &message,
            Some(detail),
            Some((tail_start, total_lines)),
        )]);
    }

    let mut seen: Vec<String> = Vec::new();
    let mut failures: Vec<Failure> = Vec::new();
    for (s, e) in &merged {
        let text: Vec<&str> = (*s..=*e)
            .filter_map(|n| lines.get(&n))
            .map(String::as_str)
            .collect();
        let joined = text.join("\n");
        // Identical windows (a repeated error block) are reported once, keeping the later one.
        if let Some(pos) = seen.iter().position(|w| *w == joined) {
            seen.remove(pos);
            failures.remove(pos);
        }
        let message = text
            .iter()
            .find(|l| error_words(l.as_bytes()).next().is_some())
            .unwrap_or(&"")
            .trim()
            .to_string();
        seen.push(joined.clone());
        failures.push(build(check, kind, &message, Some(joined), Some((*s, *e))));
    }

    // The tail rides on the last failure unless a window already covers it.
    let last_end = merged.last().map_or(0, |m| m.1);
    if tail_start > last_end + 1
        && let Some(last) = failures.last_mut()
    {
        let extra = format!(
            "… tail of log (lines {tail_start}-{total_lines}):\n{}",
            tail.join("\n")
        );
        last.detail = Some(match last.detail.take() {
            Some(d) => format!("{d}\n{extra}"),
            None => extra,
        });
    }
    Ok(failures)
}

/// What a linter or a package manager says about warnings, or around the run.
static ABOUT_WARNINGS: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"^\s*(?:\S )?\d+ problems? \(0 errors,|potentially fixable|^Checked \d+ files?",
        r"|^Found \d+ (?:warnings?|infos?)|ELIFECYCLE|^> "
    ))
    .expect("warnings pattern")
});
static NPM_SAYS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^npm (?:error|ERR!)").expect("npm pattern"));

/// What else a check printed in a run in which preci read only warnings. They may not be why it
/// failed: a second command can have said why, above them or below.
pub(crate) fn beside(check: &str, kind: CheckKind, log: &str, read: &[Failure]) -> Option<Failure> {
    const MOST: usize = 8;
    let lines: Vec<&str> = log.lines().collect();
    let mut covered = vec![false; lines.len()];
    for (from, to) in read.iter().filter_map(|f| f.log_lines) {
        let from = usize::try_from(from).unwrap_or(1).saturating_sub(1);
        let to = usize::try_from(to).unwrap_or(0).min(lines.len());
        covered
            .iter_mut()
            .take(to)
            .skip(from)
            .for_each(|c| *c = true);
    }
    // ESLint names the file on the line above its findings.
    let heads_a_file = |i: usize| {
        covered.get(i + 1) == Some(&true)
            && !lines[i].starts_with(char::is_whitespace)
            && lines[i].contains(['/', '\\'])
    };
    let rest: Vec<usize> = (0..lines.len())
        .filter(|&i| !covered[i] && !lines[i].trim().is_empty())
        .filter(|&i| !heads_a_file(i) && !ABOUT_WARNINGS.is_match(lines[i]))
        .collect();
    let looks = |i: &usize| says_error(lines[*i]);
    let (npm, rest): (Vec<usize>, Vec<usize>) =
        rest.into_iter().partition(|&i| NPM_SAYS.is_match(lines[i]));
    // Here preci read no error, so what npm says about a script that failed is never left out.
    let warned = covered.iter().position(|c| *c).unwrap_or(0);
    // npm's, those that look like errors, those above the warnings, then the last ones.
    let by_weight = (npm.iter().copied().take(MOST / 2))
        .chain(rest.iter().rev().copied().filter(looks))
        .chain(
            rest.iter()
                .rev()
                .copied()
                .filter(|&i| i < warned)
                .take(MOST / 2),
        )
        .chain(rest.iter().rev().copied());
    let mut picked: Vec<usize> = Vec::new();
    for i in by_weight {
        if picked.len() >= MOST {
            break;
        }
        if !picked.contains(&i) {
            picked.push(i);
        }
    }
    picked.sort_unstable();
    let first = *picked.first()?;
    let last = *picked.last()?;
    let said = (npm.first().copied())
        .or_else(|| picked.iter().copied().find(looks))
        .unwrap_or(first);
    let text: Vec<String> = picked
        .iter()
        .map(|&i| clip(lines[i], MAX_LINE_CHARS))
        .collect();
    let mut found = build(
        check,
        kind,
        &format!("only warnings read; also printed: {}", lines[said].trim()),
        None,
        Some((first as u64 + 1, last as u64 + 1)),
    );
    found.detail = Some(format!("{BESIDE}\n{}", text.join("\n")));
    Some(found)
}

fn build(
    check: &str,
    kind: CheckKind,
    message: &str,
    detail: Option<String>,
    log_lines: Option<(u64, u64)>,
) -> Failure {
    let message = clip(message, 200);
    let located = FILE_LINE
        .captures(&message)
        .or_else(|| detail.as_deref().and_then(|d| FILE_LINE.captures(d)));
    let (file, line) = located.map_or((None, None), |c| {
        (Some(c[1].to_string()), c[2].parse::<u32>().ok())
    });
    Failure {
        check: check.to_string(),
        kind,
        test_id: None,
        file,
        line,
        fingerprint: canonical_hash(&(check, &message)),
        message,
        detail: detail.map(|d| format!("{UNREAD}\n{d}")),
        log_lines,
        novelty: Novelty::Unknown,
    }
}

/// Number of lines in the file, counted in a streaming pass, and whether the last line lacks a
/// newline.
pub(crate) fn count_lines(file: &mut File) -> std::io::Result<(u64, bool)> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0u8; CHUNK as usize];
    let mut newlines = 0u64;
    let mut last = b'\n';
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        newlines += buf[..n].iter().filter(|&&b| b == b'\n').count() as u64;
        last = buf[n - 1];
    }
    let partial = last != b'\n';
    Ok((newlines + u64::from(partial), partial))
}

/// Walks the file backwards chunk by chunk and returns the last few lines that look like errors,
/// oldest first.
fn last_error_lines(
    file: &mut File,
    size: u64,
    total_lines: u64,
    partial_last: bool,
) -> std::io::Result<Vec<Hit>> {
    let mut hits: Vec<Hit> = Vec::new();
    // Bytes at the front of the previously processed data that belong to a line starting earlier.
    let mut carry: Vec<u8> = Vec::new();
    // Lines already passed at the end of the file (their newlines are all to the right).
    let mut lines_right = 0u64;
    // The region holding the end of the file also holds its unterminated last line, if any.
    let mut first_region = true;
    let mut end = size;
    while end > 0 && hits.len() < MAX_ERROR_LINES {
        let start = end.saturating_sub(CHUNK);
        let mut data = vec![0u8; (end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut data)?;
        data.extend_from_slice(&carry);
        let first_full = if start == 0 {
            0
        } else {
            match data.iter().position(|&b| b == b'\n') {
                Some(p) => p + 1,
                None => {
                    // The whole chunk is the middle of one huge line: keep reading.
                    carry = data;
                    end = start;
                    continue;
                }
            }
        };
        let region = &data[first_full..];
        // Absolute offset of `region[0]`.
        let region_offset = start + first_full as u64;

        // Matches in this region, mapped to the lines containing them (descending).
        let mut line_starts: Vec<usize> = Vec::new();
        for at in error_words(region) {
            let ls = region[..at]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |p| p + 1);
            if line_starts.last() != Some(&ls) {
                line_starts.push(ls);
            }
        }
        let unterminated = u64::from(first_region && partial_last);
        let region_lines = region.iter().filter(|&&b| b == b'\n').count() as u64 + unterminated;
        for &ls in line_starts.iter().rev() {
            if hits.len() >= MAX_ERROR_LINES {
                break;
            }
            let lines_from =
                region[ls..].iter().filter(|&&b| b == b'\n').count() as u64 + unterminated;
            let number = total_lines - (lines_right + lines_from) + 1;
            hits.push(Hit {
                offset: region_offset + ls as u64,
                number,
            });
        }
        lines_right += region_lines;
        first_region = false;
        carry = data[..first_full].to_vec();
        end = start;
    }
    hits.reverse();
    Ok(hits)
}

struct Window {
    before: Vec<String>,
    line: String,
    after: Vec<String>,
}

/// Reads the error line at `hit` and up to 3 lines before and 8 after.
fn read_window(file: &mut File, size: u64, hit: &Hit) -> std::io::Result<Window> {
    let back_start = hit.offset.saturating_sub(WINDOW_BYTES);
    file.seek(SeekFrom::Start(back_start))?;
    let mut back = vec![0u8; (hit.offset - back_start) as usize];
    file.read_exact(&mut back)?;
    let mut before: Vec<String> = split_lines(&back, back_start > 0, true);
    let cut = before.len().saturating_sub(LINES_BEFORE as usize);
    before.drain(..cut);

    let fwd_len = WINDOW_BYTES.min(size - hit.offset);
    file.seek(SeekFrom::Start(hit.offset))?;
    let mut fwd = vec![0u8; fwd_len as usize];
    file.read_exact(&mut fwd)?;
    let mut ahead = split_lines(&fwd, false, false);
    ahead.truncate(1 + LINES_AFTER as usize);
    let line = if ahead.is_empty() {
        String::new()
    } else {
        ahead.remove(0)
    };
    Ok(Window {
        before,
        line,
        after: ahead,
    })
}

fn read_tail(file: &mut File, size: u64, total_lines: u64) -> std::io::Result<Vec<String>> {
    let start = size.saturating_sub(WINDOW_BYTES * 4);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; (size - start) as usize];
    file.read_exact(&mut buf)?;
    let mut lines = split_lines(&buf, start > 0, false);
    let cut = lines.len().saturating_sub(TAIL_LINES as usize);
    lines.drain(..cut);
    debug_assert!(lines.len() as u64 <= total_lines);
    Ok(lines)
}

/// Splits bytes into lines (lossy UTF-8, long lines clipped). `drop_first` discards a leading
/// partial line; `bytes_end_at_line_start` says the buffer ends just before a line, so there is no
/// trailing partial piece.
fn split_lines(buf: &[u8], drop_first: bool, bytes_end_at_line_start: bool) -> Vec<String> {
    let mut parts: Vec<&[u8]> = buf.split(|&b| b == b'\n').collect();
    // `split` yields an empty last piece when the buffer ends with a newline (or, for a buffer
    // that stops at a line start, always).
    if parts.last().is_some_and(|p| p.is_empty()) || bytes_end_at_line_start {
        parts.pop();
    }
    if drop_first && !parts.is_empty() {
        parts.remove(0);
    }
    parts
        .into_iter()
        .map(|p| clip(&clean_line(p), MAX_LINE_CHARS))
        .collect()
}

/// Lossy UTF-8 with colors and terminal control sequences removed, and only the last
/// `\r`-overwritten segment of a progress line kept.
pub(crate) fn clean_line(raw: &[u8]) -> String {
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    let raw = raw.rsplit(|&b| b == b'\r').next().unwrap_or(raw);
    let text = String::from_utf8_lossy(raw);
    if !text.contains('\x1b') && !text.contains("#x1B") {
        return text.into_owned();
    }
    ANSI.replace_all(&text, "").into_owned()
}
