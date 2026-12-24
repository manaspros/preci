//! One adapter per eval tool, and what they share.

mod cases;
mod claude_plugin;
mod deepeval;
mod inspect;
mod promptfoo;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use preci_core::config::{EvalSpec, EvalTool};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{CaseScore, Trial};

#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    #[error(
        "`{flag}` in this eval's command is a flag that preci sets itself. Remove `{flag}`, or set `eval.output` to the file or folder the tool writes."
    )]
    FlagClash { flag: String },
    #[error(
        "preci can't add {tool}'s output flags to `{command}`, because that command doesn't call {tool} directly. Set `eval.output` to the file or folder the tool writes, or make `run` call {tool} itself."
    )]
    NeedsOutput { tool: &'static str, command: String },
    #[error(
        "the eval finished, but there is no result at {path}. Check that the command writes one there."
    )]
    NoResult { path: PathBuf },
    #[error("the eval result {path} can't be read: {why}")]
    Unreadable { path: PathBuf, why: String },
}

/// The command to run and the variables to set for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// Tell the tool to write its result where [`read_trial`] looks.
///
/// `out` must be an empty folder for each trial. `spec.output` may be relative to `out`; a path
/// that is relative to the check's folder has to be made absolute by the caller, who also
/// deletes what an earlier trial left there.
///
/// Flags are added only when the tool is called directly. Behind a wrapper (`npm run eval`),
/// `eval.output` has to say where the result is. DeepEval and preci's own format need no flags,
/// since environment variables pass through wrappers.
pub fn prepare(spec: &EvalSpec, argv: &[String], out: &Path) -> Result<Prepared, EvalError> {
    let target = slashed(&target(spec, out));
    let env = |vars: &[(&str, &str)]| {
        vars.iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    };
    let (env, flags): (BTreeMap<_, _>, Vec<Flag<'_>>) = match spec.tool {
        EvalTool::Promptfoo => (
            // A cached answer would make every trial the same. The variable reaches the tool
            // behind a wrapper, where the flag can't be added.
            env(&[("PROMPTFOO_CACHE_ENABLED", "false")]),
            vec![
                Flag::output(&["--output", "-o"], &target),
                Flag::new("--no-cache", None),
            ],
        ),
        EvalTool::Deepeval => {
            // A path to one file can't be DeepEval's folder; then the command writes it itself.
            let folder = if target.ends_with(".json") {
                slashed(out)
            } else {
                target.clone()
            };
            (
                env(&[
                    ("DEEPEVAL_RESULTS_FOLDER", &folder),
                    ("DEEPEVAL_LOCAL_STORE", "json"),
                ]),
                vec![],
            )
        }
        EvalTool::Inspect => (
            BTreeMap::new(),
            vec![
                Flag::output(&["--log-dir"], &target),
                Flag::new("--log-format", Some("json")),
            ],
        ),
        EvalTool::ClaudePlugin => (
            BTreeMap::new(),
            vec![
                Flag::output(&["--json"], &target),
                Flag::new("--runs", Some("1")),
                Flag::new("--ablation", Some("none")),
            ],
        ),
        EvalTool::Cases => (env(&[("PRECI_EVAL_OUT", &target)]), vec![]),
    };
    let mut argv = argv.to_vec();
    if !flags.is_empty() {
        match direct_call(spec.tool, &argv) {
            Some(start) => add_flags(&mut argv, start, &flags, spec.output.is_some())?,
            None if spec.output.is_some() => {}
            None => {
                return Err(EvalError::NeedsOutput {
                    tool: name(spec.tool),
                    command: argv.join(" "),
                });
            }
        }
    }
    Ok(Prepared { argv, env })
}

/// Read what the tool wrote. `exit` is its exit code, `None` when it was killed.
///
/// A tool that failed gives a trial with `incomplete` set, also when it left no file. A tool
/// that says it succeeded but left nothing readable is an error.
pub fn read_trial(spec: &EvalSpec, out: &Path, exit: Option<i32>) -> Result<Trial, EvalError> {
    // 100 and 1 mean "a test failed" for these tools, which is a result like any other.
    let finished = match spec.tool {
        EvalTool::Promptfoo => matches!(exit, Some(0 | 100)),
        EvalTool::Deepeval | EvalTool::ClaudePlugin => matches!(exit, Some(0 | 1)),
        EvalTool::Inspect | EvalTool::Cases => exit == Some(0),
    };
    let stopped = (!finished).then(|| match exit {
        Some(code) => format!("{} stopped with exit code {code}", name(spec.tool)),
        None => format!("{} was stopped before it finished", name(spec.tool)),
    });
    match read_files(spec, out, exit) {
        Ok(mut trial) => {
            // The file's own reason says more than an exit code.
            trial.incomplete = trial.incomplete.or(stopped);
            Ok(trial)
        }
        Err(e) => match stopped {
            Some(why) => Ok(Trial {
                incomplete: Some(why),
                ..Trial::default()
            }),
            None => Err(e),
        },
    }
}

/// What one result file says.
#[derive(Default)]
struct Doc {
    cases: Vec<CaseScore>,
    incomplete: Option<String>,
    tokens: Option<u64>,
    /// Whether a case failed. Read only for tools that exit with 1 for that.
    failed: bool,
}

fn read_files(spec: &EvalSpec, out: &Path, exit: Option<i32>) -> Result<Trial, EvalError> {
    let mut trial = Trial::default();
    let mut failed = false;
    for path in result_files(spec.tool, &target(spec, out))? {
        let unreadable = |why: String| EvalError::Unreadable {
            path: path.clone(),
            why,
        };
        let bytes = std::fs::read(&path).map_err(|e| unreadable(e.to_string()))?;
        let json = parse(&bytes).map_err(|e| unreadable(format!("it is not valid JSON ({e})")))?;
        let doc = match spec.tool {
            EvalTool::Promptfoo => promptfoo::read(&json),
            EvalTool::Deepeval => deepeval::read(&json),
            EvalTool::Inspect => inspect::read(&json),
            EvalTool::ClaudePlugin => claude_plugin::read(&json),
            EvalTool::Cases => cases::read(&json),
        }
        .map_err(unreadable)?;
        trial.cases.extend(doc.cases);
        trial.incomplete = trial.incomplete.or(doc.incomplete);
        if let Some(n) = doc.tokens {
            trial.reported_tokens = Some(trial.reported_tokens.unwrap_or(0).saturating_add(n));
        }
        failed |= doc.failed;
    }
    // Exit code 1 is fine when a case failed. Otherwise something else broke, such as a case
    // file that didn't load.
    if matches!(spec.tool, EvalTool::Deepeval | EvalTool::ClaudePlugin)
        && exit == Some(1)
        && !failed
        && trial.incomplete.is_none()
    {
        trial.incomplete = Some(format!(
            "{} stopped with exit code 1, but no case failed",
            name(spec.tool)
        ));
    }
    Ok(trial)
}

/// The file or folder a trial's result is in.
fn target(spec: &EvalSpec, out: &Path) -> PathBuf {
    match (&spec.output, spec.tool) {
        (Some(p), _) => out.join(p),
        (None, EvalTool::Deepeval | EvalTool::Inspect) => out.to_path_buf(),
        (None, _) => out.join("r.json"),
    }
}

/// The result files at `target`. DeepEval and Inspect write one per run or task into a folder.
fn result_files(tool: EvalTool, target: &Path) -> Result<Vec<PathBuf>, EvalError> {
    let none = || EvalError::NoResult {
        path: target.to_path_buf(),
    };
    if !target.is_dir() {
        return if target.is_file() {
            Ok(vec![target.to_path_buf()])
        } else {
            Err(none())
        };
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(target)
        .map_err(|_| none())?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| {
            let file = p.file_name().unwrap_or_default().to_string_lossy();
            file.ends_with(".json") && (tool != EvalTool::Deepeval || file.starts_with("test_run_"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(none());
    }
    Ok(files)
}

// ---- the command ---------------------------------------------------------------------------

struct Flag<'a> {
    names: Vec<&'a str>,
    value: Option<&'a str>,
    /// Says where the result goes, so the user's own is fine when `eval.output` names the place.
    is_output: bool,
}

impl<'a> Flag<'a> {
    fn new(name: &'a str, value: Option<&'a str>) -> Self {
        Flag {
            names: vec![name],
            value,
            is_output: false,
        }
    }

    fn output(names: &[&'a str], value: &'a str) -> Self {
        Flag {
            names: names.to_vec(),
            value: Some(value),
            is_output: true,
        }
    }
}

/// Where the arguments of the eval subcommand start, or `None` if `argv` doesn't call it itself.
fn direct_call(tool: EvalTool, argv: &[String]) -> Option<usize> {
    let at = tool_index(argv)?;
    let (names, sub): (&[&str], &[&str]) = match tool {
        EvalTool::Promptfoo => (&["promptfoo"], &["eval"]),
        EvalTool::Inspect => (&["inspect", "inspect_ai"], &["eval"]),
        EvalTool::ClaudePlugin => (&["claude", "claude-code"], &["plugin", "eval"]),
        EvalTool::Deepeval | EvalTool::Cases => return None,
    };
    let rest = &argv[at + 1..];
    let calls = names.contains(&tool_name(&argv[at]))
        && rest.len() >= sub.len()
        && rest.iter().zip(sub).all(|(a, s)| a == s);
    calls.then_some(at + 1 + sub.len())
}

/// Index of the tool in `argv`, past a package runner (`npx`, `pnpm exec`, `uvx`) or
/// `python -m`. An option of the runner that isn't known here just makes it a wrapper.
fn tool_index(argv: &[String]) -> Option<usize> {
    let arg = |i: usize| argv.get(i).map(String::as_str);
    let past_options = |from: usize| {
        let mut i = from;
        while let Some(a) = arg(i).filter(|a| a.starts_with('-')) {
            let takes_value = matches!(a, "-p" | "--package" | "--from" | "--with" | "--python");
            i += if takes_value { 2 } else { 1 };
        }
        (i < argv.len()).then_some(i)
    };
    match (tool_name(arg(0)?), arg(1)) {
        ("npx" | "bunx" | "uvx", _) => past_options(1),
        ("pnpm", Some("exec" | "dlx")) | ("uv", Some("run")) => past_options(2),
        ("python" | "python3" | "py", Some("-m")) => (argv.len() > 2).then_some(2),
        _ => Some(0),
    }
}

/// The bare name in `C:\bin\promptfoo.cmd`, `promptfoo@latest` or `@anthropic-ai/claude-code`.
fn tool_name(arg: &str) -> &str {
    let base = arg.rsplit(['/', '\\']).next().unwrap_or(arg);
    let base = base.split('@').next().unwrap_or(base);
    [".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .find_map(|ext| base.strip_suffix(ext))
        .unwrap_or(base)
}

/// Add each flag the command doesn't have yet, before a `--` that hands the rest to something
/// else. A flag that is there with another value is an error.
fn add_flags(
    argv: &mut Vec<String>,
    start: usize,
    flags: &[Flag<'_>],
    output_is_declared: bool,
) -> Result<(), EvalError> {
    let end = argv[start..]
        .iter()
        .position(|a| a == "--")
        .map_or(argv.len(), |i| start + i);
    let mut added = Vec::new();
    for flag in flags {
        match find_flag(&argv[start..end], &flag.names) {
            None => {
                added.push(flag.names[0].to_string());
                added.extend(flag.value.map(String::from));
            }
            Some(_) if flag.is_output && output_is_declared => {}
            Some(_) if flag.value.is_none() => {}
            Some((_, value)) if !flag.is_output && value == flag.value => {}
            Some((name, _)) => {
                return Err(EvalError::FlagClash {
                    flag: name.to_string(),
                });
            }
        }
    }
    argv.splice(end..end, added);
    Ok(())
}

/// The name used and what follows it, for `--flag value` and `--flag=value`. After a switch that
/// is just the next argument.
fn find_flag<'a>(args: &'a [String], names: &[&'a str]) -> Option<(&'a str, Option<&'a str>)> {
    args.iter().enumerate().find_map(|(i, a)| {
        let (key, joined) = match a.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (a.as_str(), None),
        };
        let name = names.iter().find(|n| **n == key)?;
        let next = args.get(i + 1).map(String::as_str);
        Some((*name, joined.or(next.filter(|n| !n.starts_with('-')))))
    })
}

fn name(tool: EvalTool) -> &'static str {
    match tool {
        EvalTool::Promptfoo => "promptfoo",
        EvalTool::Deepeval => "DeepEval",
        EvalTool::Inspect => "Inspect",
        EvalTool::ClaudePlugin => "claude plugin eval",
        EvalTool::Cases => "the eval command",
    }
}

fn slashed(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

// ---- reading JSON --------------------------------------------------------------------------

/// Parse JSON that may start with a byte order mark (PowerShell writes one) and may contain
/// bare `NaN` and `Infinity`, which Python writes and JSON doesn't have. They become `null`.
fn parse(bytes: &[u8]) -> Result<Value, serde_json::Error> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut clean = Vec::with_capacity(bytes.len());
    let (mut i, mut in_text) = (0, false);
    while i < bytes.len() {
        let rest = &bytes[i..];
        if in_text && rest[0] == b'\\' {
            clean.extend_from_slice(&rest[..rest.len().min(2)]);
            i += 2;
            continue;
        }
        if rest[0] == b'"' {
            in_text = !in_text;
        }
        let constant = [&b"NaN"[..], b"-Infinity", b"Infinity"]
            .into_iter()
            .find(|c| !in_text && rest.starts_with(c));
        if let Some(c) = constant {
            clean.extend_from_slice(b"null");
            i += c.len();
        } else {
            clean.push(rest[0]);
            i += 1;
        }
    }
    serde_json::from_slice(&clean)
}

fn array<'a>(v: Option<&'a Value>, what: &str) -> Result<&'a [Value], String> {
    v.and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| format!("{what} is not a list of results"))
}

/// A name that is written as text or as a number.
fn text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn number(v: Option<&Value>) -> Option<f64> {
    v?.as_f64().filter(|n| n.is_finite())
}

/// A text that isn't empty: how these tools write an error.
fn message(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Null | Value::Bool(false) => None,
        Value::String(s) => (!s.is_empty()).then(|| short(s)),
        Value::Object(o) => Some(message(o.get("message")).unwrap_or_else(|| "an error".into())),
        other => Some(short(&other.to_string())),
    }
}

/// The first line, cut to a length that fits a message or a name.
fn short(s: &str) -> String {
    const MAX: usize = 100;
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    match line.char_indices().nth(MAX) {
        Some((at, _)) => format!("{}...", &line[..at]),
        None => line.to_string(),
    }
}

fn in_range(id: &str, score: f64) -> Result<f64, String> {
    if (0.0..=1.0).contains(&score) {
        Ok(score)
    } else {
        Err(format!(
            "case `{id}` scored {score}, but a score has to be between 0 and 1. Scale it in the eval."
        ))
    }
}

/// JSON with sorted keys, so the same input gives the same text whatever order a tool wrote.
fn canonical(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            // Collected first: whether serde_json sorts depends on a feature other crates set.
            let sorted: BTreeMap<_, _> = map.iter().collect();
            let fields: Vec<_> = sorted
                .into_iter()
                .map(|(k, v)| format!("{}:{}", Value::from(k.as_str()), canonical(v)))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(list) => {
            let items: Vec<_> = list.iter().map(canonical).collect();
            format!("[{}]", items.join(","))
        }
        other => other.to_string(),
    }
}

fn hash(input: &Value) -> String {
    hex::encode(Sha256::digest(canonical(input)))
}

/// The tokens a tool reports, or at least 1 if it reports only money.
fn tokens(tokens: Option<u64>, cost: Option<f64>) -> Option<u64> {
    match cost {
        Some(c) if c > 0.0 => Some(tokens.unwrap_or(0).max(1)),
        _ => tokens,
    }
}
