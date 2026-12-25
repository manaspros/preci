//! The plain output of a check, as its tool wrote it, for a check whose output preci can't read and
//! for one that says it shorter than preci would.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::LazyLock;

use preci_core::report::Failure;
use regex::Regex;

use crate::facts::short_stacks;
use crate::fallback::{clean_line, count_lines};

/// The first line of what [`keep`] adds to a log.
const ADDED: &str = "=== preci: the failures, from the report that the tool wrote ===";
/// How much of the end of a log is read. More than fits into any answer.
const TAIL_BYTES: u64 = 64 * 1024;
/// A line longer than this is a file or a blob.
const MAX_LINE_CHARS: usize = 600;

/// The end of a check's output, without what says nothing: colours, blank lines in a row, and the
/// words of the package manager around the tool's own.
pub struct Output {
    /// Each line with its number in the log.
    pub lines: Vec<(u64, String)>,
    /// These are all lines of the log that say something.
    pub whole: bool,
    /// How many failures the tool itself counts.
    pub counted: Option<usize>,
}

impl Output {
    pub fn text(&self) -> String {
        let lines: Vec<&str> = self.lines.iter().map(|(_, l)| l.as_str()).collect();
        lines.join("\n")
    }
}

/// Colours and overwritten progress removed. Each line stays the line it was.
pub(crate) fn clean(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if !text.contains(['\r', '\x1b']) && !text.contains("#x1B") {
        return text.into_owned();
    }
    let lines: Vec<String> = bytes.split(|b| *b == b'\n').map(clean_line).collect();
    lines.join("\n")
}

fn pattern(p: &str) -> Regex {
    Regex::new(p).expect("pattern is valid")
}

/// Around the output of a script: `> app@1.0.0 test`, `> vitest run`, and that it failed.
static WRAPPER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^(?:npm (?:error|ERR!) (?:Lifecycle script|code |errno |path |workspace |location |command |Test failed|A complete log|\s*\S*_logs)|npm (?:error|ERR!)\s*$|\s*(?:\[ELIFECYCLE\]|ELIFECYCLE)|info Visit https://yarnpkg|error Command failed with exit code)",
    )
});

/// A test program of cargo that was still running when its log ends.
pub(crate) struct Running {
    /// The line of the log that says it starts.
    pub line: u64,
    pub program: String,
    /// How many programs before it have passed.
    pub passed: usize,
}

/// So much of the end of a log is read for the programs that cargo ran.
const PROGRAMS_BYTES: u64 = 8 * 1024 * 1024;

/// The program in cargo's own line before it runs one: `Running tests/a.rs
/// (target/debug/deps/a-0123456789abcdef)` or `Doc-tests a`. Other tools print `Running` as well.
fn test_program(line: &str) -> Option<String> {
    static RUNS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^Running (.+?) \((?:[^()]*[/\\])?target[/\\](?:[^()]*[/\\])?deps[/\\]",
            r"[^/\\()]+-[0-9a-f]{16}(?:\.exe)?\)$|^(Doc-tests [\w-]+)$"
        ))
        .expect("cargo pattern")
    });
    let found = RUNS.captures(line)?;
    let program = found.get(1).or_else(|| found.get(2))?.as_str();
    Some(program.replace('\\', "/"))
}

/// Which test program cargo was running at the end of `log`, when it said no result for it.
pub(crate) fn still_running(log: &Path) -> Option<Running> {
    let mut file = File::open(log).ok()?;
    let size = file.metadata().ok()?.len();
    let (total, _) = count_lines(&mut file).ok()?;
    file.seek(SeekFrom::Start(size.saturating_sub(PROGRAMS_BYTES)))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let mut lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let first = (total + 1).saturating_sub(lines.len() as u64);
    let mut now: Option<Running> = None;
    let mut passed = 0;
    // The last result line since the program started, and whether only empty lines and preci's own
    // came after it. A test can start its program again, which prints a result of its own.
    let (mut ok, mut ended) = (false, false);
    for (at, raw) in lines.into_iter().enumerate() {
        let line = clean_line(raw);
        let line = line.trim();
        let program = test_program(line);
        if let Some(program) = program {
            passed += usize::from(ok);
            (ok, ended) = (false, false);
            now = Some(Running {
                line: first + at as u64,
                program,
                passed,
            });
        } else if line.starts_with("test result: ") {
            (ok, ended) = (line.starts_with("test result: ok."), true);
        } else if !line.is_empty() && !line.starts_with("preci: ") {
            ended = false;
        }
    }
    now.filter(|_| !ended)
}

/// The end of `log`. `None` when there is no log or nothing in it.
pub fn read(log: &Path) -> Option<Output> {
    let mut file = File::open(log).ok()?;
    let size = file.metadata().ok()?.len();
    let (total, _) = count_lines(&mut file).ok()?;
    let start = size.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let mut all: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    if all.last().is_some_and(|l| l.is_empty()) {
        all.pop();
    }
    let first = (total + 1).saturating_sub(all.len() as u64);
    let mut lines: Vec<(u64, String)> = Vec::new();
    for (i, raw) in all.iter().enumerate() {
        // Half a line.
        if start > 0 && i == 0 {
            continue;
        }
        let text = clean_line(raw);
        if text == ADDED {
            break;
        }
        let text = crate::budget::clip_middle(text.trim_end(), MAX_LINE_CHARS);
        lines.push((first + i as u64, text));
    }
    if lines
        .iter()
        .filter(|(_, l)| l.starts_with("{\"Time\":"))
        .count()
        * 2
        > lines.len()
    {
        lines = go_events(&lines);
    }
    let own = |l: &str| !WRAPPER.is_match(l);
    if lines
        .iter()
        .any(|(_, l)| !l.is_empty() && own(l) && !l.starts_with("> "))
    {
        lines.retain(|(_, l)| own(l));
        // npm says what it runs, before anything else.
        let said = lines
            .iter()
            .take_while(|(_, l)| l.is_empty() || l.starts_with("> "))
            .count();
        if start == 0 {
            lines.drain(..said);
        }
    }
    lines.dedup_by(|b, a| a.1.is_empty() && b.1.is_empty());
    while lines.last().is_some_and(|(_, l)| l.is_empty()) {
        lines.pop();
    }
    if lines.first().is_some_and(|(_, l)| l.is_empty()) {
        lines.remove(0);
    }
    let counted = counted(&lines);
    (!lines.is_empty()).then_some(Output {
        lines,
        whole: start == 0,
        counted,
    })
}

/// What `go test` prints without the `-json` that preci adds.
fn go_events(lines: &[(u64, String)]) -> Vec<(u64, String)> {
    let mut out: Vec<(u64, String, Option<String>)> = Vec::new();
    for (n, line) in lines {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            out.push((*n, line.clone(), None));
            continue;
        };
        let text = |key: &str| event.get(key).and_then(|v| v.as_str());
        let test = text("Test").map(|t| format!("{} {t}", text("Package").unwrap_or("")));
        match text("Action") {
            Some("output" | "build-output") => {
                let said = text("Output").unwrap_or("").trim_end();
                if said.starts_with("=== ") {
                    continue;
                }
                // With `-json` the result of a test is behind what the test said, by itself above.
                let above = said.trim_start().starts_with("--- ").then_some(());
                let above = above.and_then(|()| out.iter().position(|(_, _, of)| *of == test));
                match above.filter(|_| test.is_some()) {
                    Some(at) => out.insert(at, (*n, said.to_string(), test)),
                    None => out.push((*n, said.to_string(), test)),
                }
            }
            // It prints nothing for these.
            Some("pass" | "skip") if test.is_some() => out.retain(|(_, _, of)| *of != test),
            _ => {}
        }
    }
    out.into_iter().map(|(n, said, _)| (n, said)).collect()
}

/// The tool's own count of failures, in the words of the tools whose text preci reads.
fn counted(lines: &[(u64, String)]) -> Option<usize> {
    static COUNT: LazyLock<Regex> = LazyLock::new(|| {
        pattern(concat!(
            // turbo, pnpm, nx and lerna put the package in front.
            r"^(?:[^\s:#]+[:#]\S+?: |\S+ [^\s:$]\S*?[:$] |[@\w][\w@./-]*: )?(?:",
            r"test result: FAILED\. \d+ passed; (\d+) failed;",
            r"|Found (\d+) errors?\b",
            r"|\s+(\d+) failing$",
            r"|(?:#|ℹ) fail (\d+)$",
            r"|\s*Tests:?\s+(\d+) failed\b)",
        ))
    });
    // pytest counts a test that can't start as an error.
    static PYTEST: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?:^| )=+ (?:.*\D)?\d+ (?:failed|errors?)\b.* in [\d.]+s"));
    static PART: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b(\d+) (?:failed|errors?)\b"));
    let mut sum = None;
    for (_, line) in lines {
        if let Some(c) = COUNT.captures(line) {
            let n = c.iter().skip(1).flatten().next()?.as_str().parse::<usize>();
            sum = Some(sum.unwrap_or(0) + n.unwrap_or(0));
        } else if PYTEST.is_match(line) {
            let n = PART
                .captures_iter(line)
                .filter_map(|c| c[1].parse::<usize>().ok());
            sum = Some(sum.unwrap_or(0) + n.sum::<usize>());
        }
    }
    sum
}

/// For a check whose tool wrote its findings to a report: adds their text to the end of `log`, so
/// that `preci log` and the search find them there. Sets the lines of each failure that has none.
pub fn keep(log: &Path, failures: &mut [Failure]) -> std::io::Result<()> {
    if failures.iter().all(|f| f.log_lines.is_some()) {
        return Ok(());
    }
    let mut file = File::options().read(true).append(true).open(log)?;
    let (last, unfinished) = count_lines(&mut file)?;
    if unfinished {
        file.write_all(b"\n")?;
    }
    let text = with_failures(failures, last);
    file.write_all(text.as_bytes())
}

/// The text for a log of `last` lines.
fn with_failures(failures: &mut [Failure], last: u64) -> String {
    let mut out = format!("\n{ADDED}\n");
    let mut at = last + 2;
    for f in failures.iter_mut().filter(|f| f.log_lines.is_none()) {
        let mut text = String::from("\n✗");
        for part in [f.test_id.as_deref(), place(f).as_deref()]
            .into_iter()
            .flatten()
        {
            text.push_str(&format!(" {part} "));
        }
        let text_len = text.trim_end().len();
        text.truncate(text_len);
        text.push('\n');
        let detail = f.detail.as_deref().map(short_stacks).unwrap_or_default();
        if !detail.contains(f.message.as_str()) {
            text.push_str(&f.message);
            text.push('\n');
        }
        if !detail.is_empty() {
            text.push_str(&detail);
            text.push('\n');
        }
        let lines = text.matches('\n').count() as u64;
        // Without the blank line in front.
        f.log_lines = Some((at + 2, at + lines));
        at += lines;
        out.push_str(&text);
    }
    out
}

fn place(f: &Failure) -> Option<String> {
    let file = f.file.as_ref()?;
    Some(match f.line {
        Some(line) => format!("{file}:{line}"),
        None => file.clone(),
    })
}

/// An error at the end of the output that is in none of `failures`, which were read from the text: a
/// second command of the check, of a tool that preci doesn't know.
pub(crate) fn unread_error<'a>(printed: &'a Output, failures: &[Failure]) -> Option<&'a str> {
    static ERROR: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"^(?i:error|fatal|panic)(?:\[\w+\])?: \S|^(?:\w+\.)*\w*(?:Error|Exception): \S")
    });
    static SAID_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"^error: (?:test failed, to rerun|could not compile|\d+ targets? failed|aborting due)",
        )
    });
    let first = printed.lines.first()?.0;
    let end = failures.iter().map(|f| f.log_lines.map(|(_, to)| to));
    let end = end.collect::<Option<Vec<u64>>>()?.into_iter().max()?;
    // Then the failures are from a report, and their lines are below what is quoted here.
    if end < first || printed.lines.last().is_some_and(|(n, _)| *n < end) {
        return None;
    }
    let after = printed.lines.iter().filter(|(n, _)| *n > end);
    after
        .map(|(_, l)| l.as_str())
        .find(|l| ERROR.is_match(l) && !SAID_BEFORE.is_match(l))
}
