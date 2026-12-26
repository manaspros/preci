//! Parsers that turn a check's report (or, failing that, its log) into [`Failure`]s.
//!
//! [`parse`] tries the structured report first, then the check's text parser, then every tool whose
//! output [`text`] knows by its shape. Otherwise it reports that nothing could be read
//! (`structured: false`, no failures). Failures come back with `novelty = Unknown` and an empty
//! fingerprint; the flaky/index layers fill those in.
//!
//! # Conventions every parser follows
//!
//! - `message` is the first non-empty line of the tool's message, with colour codes removed.
//!   Everything after it (stack traces, diffs, source context) goes in `detail`, capped.
//! - `file` has `/` separators and is as the tool printed it, except that absolute paths in the
//!   folder the check ran in are made relative to it. [`parse`] takes that folder from the process
//!   and [`parse_in`] as an argument. `preci_core::paths::CheckDir` then finds the file in the repo.
//! - `test_id` is the test's name for test checks (`auth › rejects expired token`,
//!   `tests/test_text.py::test_slugify`, `tests::adds`) and the rule or error code for lint and
//!   type checks (`no-unused-vars`, `TS2322`, `return-value`).
//! - `tests_run` counts tests that actually ran (skipped ones are not counted).

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock, PoisonError};

use preci_core::config::{CheckKind, ParserKind, ReportFormat, ReportSpec};
use preci_core::report::{Failure, Novelty};
use regex::Regex;

mod biome;
mod cargo;
mod eslint;
mod golangci;
mod gotest;
mod jest;
mod js_tests;
mod junit;
mod libtest;
mod lint_lines;
mod mocha;
mod mypy;
mod node_test;
mod prettier;
mod pytest;
mod ran;
mod ruff;
mod runners;
mod sarif;
mod text;
mod thrown;
mod tsc;
mod unittest;
mod vitest;

pub use ran::{RanTests, Seen, TestRun};

/// Longest `detail` kept for one failure, in characters.
const MAX_DETAIL_CHARS: usize = 16_000;

pub struct ParseInput<'a> {
    /// Name of the check the output belongs to.
    pub check: &'a str,
    pub kind: CheckKind,
    /// The check's report file, read into memory, and the format it is in.
    pub report: Option<(&'a ReportFormat, &'a [u8])>,
    /// Text parser to use when there is no readable report.
    pub parser: Option<&'a ParserKind>,
    /// The check's combined stdout/stderr log; text parsers read it.
    pub log: &'a Path,
}

pub struct Parsed {
    /// `novelty` is `Unknown` and `fingerprint` is empty on every failure.
    pub failures: Vec<Failure>,
    pub tests_run: Option<u32>,
    /// True when the failures came from a structured report rather than scraped text.
    pub structured: bool,
    /// How many tests ran, by the report or by the text of the log.
    pub counted: Option<u32>,
    /// The tests that the report or the log names as run. Not every tool names the ones that pass.
    pub tests: RanTests,
}

impl Parsed {
    fn unreadable() -> Self {
        Parsed {
            failures: Vec::new(),
            tests_run: None,
            structured: false,
            counted: None,
            tests: RanTests::default(),
        }
    }
}

/// What a structured parser hands back; `parse_in` wraps it in [`Parsed`].
#[derive(Default)]
pub(crate) struct Report {
    pub failures: Vec<Failure>,
    pub tests_run: Option<u32>,
    pub tests: Vec<TestRun>,
    /// `failures` are findings that by themselves fail no run.
    pub only_warnings: bool,
}

/// Parse a check's output, resolving absolute paths against the process's current directory.
///
/// Callers should prefer [`parse_in`] with the check's working directory: the current directory
/// is only right when the check ran from it.
pub fn parse(input: &ParseInput) -> Parsed {
    let root = std::env::current_dir().ok();
    parse_in(input, root.as_deref())
}

/// Like [`parse`], with the folder the check ran in given.
pub fn parse_in(input: &ParseInput, root: Option<&Path>) -> Parsed {
    let cx = Cx::new(input.check, input.kind, root);
    if let Some((format, body)) = input.report
        && let Some(mut r) = parse_report(&cx, *format, body)
    {
        if *format == ReportFormat::Junit
            && let Some(log) = log_text(input.log)
        {
            beside_report(&mut r, vitest::unhandled(&cx, &log));
        }
        return Parsed {
            failures: r.failures,
            tests_run: r.tests_run,
            structured: true,
            counted: r.tests_run,
            tests: RanTests::new(r.tests),
        };
    }
    if let Some(kind) = input.parser
        && let Some(mut r) = parse_text(&cx, *kind, input.log)
    {
        if let Some(log) = log_text(input.log) {
            r.failures.splice(0..0, vitest::unhandled(&cx, &log));
        }
        return Parsed {
            failures: r.failures,
            tests_run: r.tests_run,
            structured: false,
            counted: r.tests_run,
            tests: RanTests::new(r.tests),
        };
    }
    if let Some(log) = log_text(input.log) {
        let mut r = text::parse(&cx, &log);
        if r.only_warnings {
            let beside = crate::fallback::beside(input.check, input.kind, &log, &r.failures);
            r.failures.splice(0..0, beside);
        }
        r.failures.splice(0..0, vitest::unhandled(&cx, &log));
        return Parsed {
            failures: r.failures,
            tests_run: None,
            structured: false,
            counted: r.tests_run,
            tests: RanTests::new(r.tests),
        };
    }
    Parsed::unreadable()
}

/// Puts `unhandled` first: it is the reason when no test failed. What a report says about the same
/// errors goes.
fn beside_report(report: &mut Report, unhandled: Vec<Failure>) {
    if unhandled.is_empty() {
        return;
    }
    let same = |id: &str| id.starts_with(vitest::SUITE);
    report
        .failures
        .retain(|f| !f.test_id.as_deref().is_some_and(same));
    let all = report.tests.len();
    report.tests.retain(|t| t.suite != vitest::SUITE);
    let gone = u32::try_from(all - report.tests.len()).unwrap_or(u32::MAX);
    report.tests_run = report.tests_run.map(|n| n.saturating_sub(gone));
    report.failures.splice(0..0, unhandled);
}

/// The end of a log as the text parsers read it: without colours, and of a line that a progress
/// bar wrote again and again only the last state. Lines keep their numbers unless the log is cut.
fn log_text(log: &Path) -> Option<String> {
    let bytes = read_tail(log, MAX_TEXT_LOG_BYTES).ok()?;
    Some(crate::output::clean(&bytes))
}

fn parse_report(cx: &Cx, format: ReportFormat, body: &[u8]) -> Option<Report> {
    match format {
        ReportFormat::Junit => junit::parse(cx, body),
        ReportFormat::GoTestJson => gotest::parse(cx, body),
        ReportFormat::JestJson | ReportFormat::VitestJson => jest::parse(cx, body),
        ReportFormat::CargoLibtestJson => libtest::parse(cx, body),
        ReportFormat::EslintJson => eslint::parse(cx, body),
        ReportFormat::RuffJson => ruff::parse(cx, body),
        ReportFormat::Sarif => sarif::parse(cx, body),
    }
}

/// The text parsers read at most this much of a log: its last 8 MiB, starting at a line start.
/// Errors are at the end of a log, and a build log can be gigabytes.
const MAX_TEXT_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// The last `max` bytes of the file, cut forward to the next line start when the file is longer
/// (so a half line is never parsed). The whole file when it fits.
fn read_tail(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len <= max {
        let mut all = Vec::with_capacity(len as usize);
        file.read_to_end(&mut all)?;
        return Ok(all);
    }
    file.seek(SeekFrom::Start(len - max))?;
    let mut tail = Vec::with_capacity(max as usize);
    file.read_to_end(&mut tail)?;
    // `len - max` may land mid-line; the byte before it tells us whether it is a line start.
    file.seek(SeekFrom::Start(len - max - 1))?;
    let mut prev = [0u8; 1];
    file.read_exact(&mut prev)?;
    if prev[0] != b'\n'
        && let Some(nl) = tail.iter().position(|b| *b == b'\n')
    {
        tail.drain(..=nl);
    }
    Ok(tail)
}

fn parse_text(cx: &Cx, kind: ParserKind, log: &Path) -> Option<Report> {
    // `Generic` is handled by the fallback in the digest builder, not here.
    if kind == ParserKind::Generic {
        return None;
    }
    let bytes = read_tail(log, MAX_TEXT_LOG_BYTES).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(match kind {
        ParserKind::Tsc => tsc::parse(cx, &text),
        ParserKind::Pytest => pytest::parse(cx, &text),
        ParserKind::Mypy => mypy::parse(cx, &text),
        ParserKind::GolangciLint => golangci::parse(cx, &text),
        ParserKind::Generic => return None,
    })
}

/// What every parser needs to build a [`Failure`].
pub(crate) struct Cx<'a> {
    check: &'a str,
    kind: CheckKind,
    root: Option<&'a Path>,
    /// The root as it stands in front of the check's own files in a text.
    own: Vec<String>,
    /// Absolute paths that were asked for before. Finding out about one can take a look at the disk.
    paths: Mutex<HashMap<String, String>>,
    /// The root without links.
    real_root: OnceLock<Option<PathBuf>>,
}

/// For more absolute paths than this the disk isn't asked whether they lead into the root by a link.
const MAX_LOOKS: usize = 100;

impl<'a> Cx<'a> {
    fn new(check: &'a str, kind: CheckKind, root: Option<&'a Path>) -> Cx<'a> {
        Cx {
            check,
            kind,
            root,
            own: root.map(own_prefixes).unwrap_or_default(),
            paths: Mutex::default(),
            real_root: OnceLock::new(),
        }
    }
}

impl Cx<'_> {
    /// Build a failure from a raw (possibly multi-line) message.
    pub(crate) fn failure(
        &self,
        test_id: Option<String>,
        file: Option<String>,
        line: Option<u32>,
        raw_message: &str,
        extra_detail: Option<&str>,
        log_lines: Option<(u64, u64)>,
    ) -> Failure {
        // The one place where control codes are taken out, of the message and of all under it.
        let (message, rest) = split_message(&uncoded(raw_message));
        let extra_detail = extra_detail.map(uncoded);
        let extra_detail = extra_detail.as_deref().map(|d| own_paths(d, &self.own));
        let extra_detail = extra_detail.as_deref();
        let rest = rest.map(|r| own_paths(&r, &self.own).into_owned());
        let detail = match (rest, extra_detail) {
            (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(clean(b)),
            (None, None) => None,
        }
        .map(|d| cap(&d))
        .filter(|d| !d.is_empty());
        Failure {
            check: self.check.to_string(),
            kind: self.kind,
            test_id,
            file,
            line,
            message,
            detail,
            log_lines,
            novelty: Novelty::Unknown,
            fingerprint: String::new(),
        }
    }

    pub(crate) fn root(&self) -> Option<&Path> {
        self.root
    }

    /// `/`-separated form of a path (or `file://` URI) a tool printed, relative to the check's
    /// folder when it is in it.
    pub(crate) fn path(&self, raw: &str) -> String {
        let raw = tidy_path(raw);
        let absolute = raw.starts_with('/') || raw.as_bytes().get(1) == Some(&b':');
        let Some(root) = self.root.filter(|_| absolute) else {
            return raw;
        };
        if let Some(own) = preci_core::paths::strip_root_as_written(&raw, root) {
            return own;
        }
        let real = self.real_root.get_or_init(|| root.canonicalize().ok());
        let own = real
            .as_deref()
            .and_then(|real| preci_core::paths::strip_root_as_written(&raw, real));
        if let Some(own) = own {
            return own;
        }
        let mut paths = self.paths.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = paths.get(&raw) {
            return known.clone();
        }
        if paths.len() >= MAX_LOOKS {
            return raw;
        }
        let path = preci_core::paths::strip_root(&raw, root).unwrap_or_else(|| raw.clone());
        paths.insert(raw, path.clone());
        path
    }
}

/// `s` without colour codes and other control sequences.
fn uncoded(s: &str) -> Cow<'_, str> {
    match s.contains('\x1b') || s.contains("#x1B") {
        true => crate::fallback::ANSI.replace_all(s, ""),
        false => Cow::Borrowed(s),
    }
}

/// Trim trailing whitespace on every line, and blank lines at both ends.
fn clean(s: &str) -> String {
    s.lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim_matches('\n')
        .to_string()
}

/// Keeps both ends of a long text: the error is at the start, the place in one's own code often at
/// the end.
fn cap(s: &str) -> String {
    crate::budget::clip_middle(s, MAX_DETAIL_CHARS)
}

/// `text` with the paths of the check's own files as seen from its folder.
fn own_paths<'t>(text: &'t str, prefixes: &[String]) -> Cow<'t, str> {
    let mut text = Cow::Borrowed(text);
    for prefix in prefixes {
        if text.contains(prefix.as_str()) {
            text = Cow::Owned(text.replace(prefix.as_str(), ""));
        }
    }
    text
}

/// The ways to write `root` in front of a file in it.
fn own_prefixes(root: &Path) -> Vec<String> {
    let root = root.to_string_lossy().replace('\\', "/");
    let root = root.trim_end_matches('/');
    if root.len() < 4 {
        return Vec::new();
    }
    let slash = if root.starts_with('/') { "" } else { "/" };
    vec![
        format!("file://{slash}{root}/"),
        format!("{root}/"),
        format!("{}\\", root.replace('/', "\\")),
    ]
}

/// First non-empty line, and the remaining text if there is any.
fn split_message(raw: &str) -> (String, Option<String>) {
    if !raw.contains('\n') {
        return (raw.trim().to_string(), None);
    }
    let cleaned = clean(raw);
    let mut lines = cleaned.lines().skip_while(|l| l.trim().is_empty());
    let first = lines.next().unwrap_or("").trim().to_string();
    let rest = lines.collect::<Vec<_>>().join("\n");
    let rest = rest.trim_matches('\n');
    (first, (!rest.trim().is_empty()).then(|| rest.to_string()))
}

/// Strip a leading `SomeError: ` / `Error: ` class name from a JS error message.
fn strip_error_prefix(msg: &str) -> &str {
    static PREFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z]*Error: ").expect("valid regex"));
    match PREFIX.find(msg) {
        Some(m) => &msg[m.end()..],
        None => msg,
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A path or `file://` URI with `/` and without `./` in front.
fn tidy_path(raw: &str) -> String {
    let mut p = raw.trim().to_string();
    if let Some(rest) = p.strip_prefix("file://") {
        p = percent_decode(rest);
        // `file:///C:/x` carries a slash before the drive letter.
        let b = p.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[2] == b':' && b[1].is_ascii_alphabetic() {
            p.remove(0);
        }
    }
    p = p.replace('\\', "/");
    while let Some(rest) = p.strip_prefix("./") {
        p = rest.to_string();
    }
    p
}

pub(crate) fn to_u32(n: u64) -> Option<u32> {
    u32::try_from(n).ok()
}

// ---- reporter injection --------------------------------------------------------------------

/// Directory (relative to the check's working directory) where injected reporters write.
const OUT_DIR: &str = ".preci/out";

/// Add machine-readable reporter flags when `argv` runs a known test or lint tool directly.
///
/// Returns the new argv and where the report will be. Wrappers (`npm test`, `make ci`,
/// `sh -c ...`) are left alone, as are commands that already pick their own reporter or output
/// format: for those, preci reads the report file the check declares.
///
/// `go test -json` writes to stdout rather than a file, so for [`ReportFormat::GoTestJson`] the
/// returned path is where the runner should save stdout.
///
/// `cargo test` and `tsc` return `None`. libtest's JSON output is unstable and needs
/// `RUSTC_BOOTSTRAP=1` in the environment, which an argv cannot carry; `tsc` has no structured
/// format, and its plain output is read by the text parser.
pub fn inject_reporter(argv: &[String]) -> Option<(Vec<String>, ReportSpec)> {
    let start = tool_index(argv)?;
    let tool = tool_name(&argv[start]);
    let rest = &argv[start + 1..];
    let has = |pred: &dyn Fn(&str) -> bool| rest.iter().any(|a| pred(a));
    let out = |name: &str| PathBuf::from(format!("{OUT_DIR}/{name}"));

    let (extra, format, path, after): (Vec<String>, ReportFormat, PathBuf, Insert) = match tool {
        "vitest" => {
            if has(&|a| a.starts_with("--reporter") || a.starts_with("--outputFile")) {
                return None;
            }
            let path = out("vitest-junit.xml");
            (
                vec![
                    // Named too, or junit takes the place of what vitest itself says: it is the
                    // only place for some errors. By name, so no `agent` reporter is picked.
                    "--reporter=default".into(),
                    "--reporter=junit".into(),
                    format!("--outputFile={}", slashed(&path)),
                ],
                ReportFormat::Junit,
                path,
                Insert::BeforeDashDash,
            )
        }
        "jest" => {
            if has(&|a| {
                a == "--json" || a.starts_with("--outputFile") || a.starts_with("--reporters")
            }) {
                return None;
            }
            let path = out("jest.json");
            (
                vec!["--json".into(), format!("--outputFile={}", slashed(&path))],
                ReportFormat::JestJson,
                path,
                Insert::BeforeDashDash,
            )
        }
        "go" => {
            if rest.first().map(String::as_str) != Some("test")
                || has(&|a| a == "-json" || a == "-exec" || a.starts_with("-exec="))
            {
                return None;
            }
            (
                vec!["-json".into()],
                ReportFormat::GoTestJson,
                out("go-test.json"),
                Insert::AfterFirst,
            )
        }
        "eslint" => {
            if has(&|a| {
                a == "-f"
                    || a == "-o"
                    || a.starts_with("--format")
                    || a.starts_with("--output-file")
                    || a.starts_with("-f=")
            }) {
                return None;
            }
            let path = out("eslint.json");
            (
                vec![
                    "--format=json".into(),
                    format!("--output-file={}", slashed(&path)),
                ],
                ReportFormat::EslintJson,
                path,
                Insert::BeforeDashDash,
            )
        }
        "ruff" => {
            if !rest
                .first()
                .is_none_or(|s| s == "check" || s.starts_with('-'))
            {
                return None;
            }
            if has(&|a| a.starts_with("--output-format") || a.starts_with("--output-file")) {
                return None;
            }
            let path = out("ruff.json");
            (
                vec![
                    "--output-format=json".into(),
                    format!("--output-file={}", slashed(&path)),
                ],
                ReportFormat::RuffJson,
                path,
                Insert::BeforeDashDash,
            )
        }
        "pytest" => {
            if has(&|a| a.starts_with("--junitxml") || a.starts_with("--junit-xml")) {
                return None;
            }
            let path = out("pytest-junit.xml");
            (
                vec![format!("--junitxml={}", slashed(&path))],
                ReportFormat::Junit,
                path,
                Insert::BeforeDashDash,
            )
        }
        _ => return None,
    };

    let mut args: Vec<String> = argv.to_vec();
    let at = match after {
        Insert::AfterFirst => start + 2,
        Insert::BeforeDashDash => argv
            .iter()
            .skip(start + 1)
            .position(|a| a == "--")
            .map_or(argv.len(), |i| start + 1 + i),
    };
    for (i, a) in extra.into_iter().enumerate() {
        args.insert(at + i, a);
    }
    Some((args, ReportSpec { format, path }))
}

enum Insert {
    /// Right after the first argument following the tool (`go test` -> `go test -json`).
    AfterFirst,
    /// At the end, but before a `--` that hands the rest to something else.
    BeforeDashDash,
}

fn slashed(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// File stem of a command, so `C:\bin\go.exe` and `node_modules/.bin/vitest.cmd` match.
fn tool_name(arg: &str) -> &str {
    let base = arg.rsplit(['/', '\\']).next().unwrap_or(arg);
    for ext in [".exe", ".cmd", ".bat", ".ps1"] {
        if let Some(stem) = base.strip_suffix(ext) {
            return stem;
        }
    }
    base
}

/// Index of the tool itself in `argv`: past a package-runner prefix (`npx`, `bunx`,
/// `pnpm exec`) or `python -m`. `None` when `argv` is empty.
fn tool_index(argv: &[String]) -> Option<usize> {
    let first = tool_name(argv.first()?);
    match first {
        "npx" | "bunx" => {
            let i = argv.iter().skip(1).position(|a| !a.starts_with('-'))? + 1;
            Some(i)
        }
        "pnpm" if argv.get(1).map(String::as_str) == Some("exec") => (argv.len() > 2).then_some(2),
        "python" | "python3" | "py"
            if argv.get(1).map(String::as_str) == Some("-m")
                && argv.get(2).map(String::as_str) == Some("pytest") =>
        {
            Some(2)
        }
        _ => Some(0),
    }
}

#[cfg(test)]
mod tail_tests {
    use super::read_tail;

    #[test]
    fn small_files_are_read_whole() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.log");
        std::fs::write(&p, "one\ntwo\n").unwrap();
        assert_eq!(read_tail(&p, 100).unwrap(), b"one\ntwo\n");
    }

    #[test]
    fn only_the_tail_is_read_and_it_starts_on_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("b.log");
        std::fs::write(&p, "aaaa\nbbbb\ncccc\ndddd\n").unwrap();
        // 12 bytes would start inside "bbbb": that half line is dropped.
        assert_eq!(read_tail(&p, 12).unwrap(), b"cccc\ndddd\n");
        // Exactly on a line start, nothing is dropped.
        assert_eq!(read_tail(&p, 10).unwrap(), b"cccc\ndddd\n");
    }
}
