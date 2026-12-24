//! An eval tool that asks a model one question per case and scores 1 for the answer `right`.
//!
//! `stub-eval --prompt <file> --cases <n> [--format promptfoo|cases] [--output <file>]
//! [--no-cache] [--ignore-base-url <url>] [--crash-after <n>]`
//!
//! The results go to `--output`, else to `PRECI_EVAL_OUT`. Any answer but 200 ends the run
//! with exit 1 and no file; `--crash-after` ends it with exit 3 after that many calls.

use std::path::PathBuf;
use std::process::ExitCode;

use serde_json::{Value, json};

struct Args {
    prompt: PathBuf,
    cases: u64,
    promptfoo: bool,
    output: Option<PathBuf>,
    base_url: Option<String>,
    crash_after: Option<u64>,
}

fn parse() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let (mut prompt, mut cases, mut output, mut base_url) = (None, None, None, None);
    let (mut promptfoo, mut crash_after) = (false, None);
    while let Some(flag) = args.next() {
        if flag == "--no-cache" {
            continue;
        }
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        let number = || value.parse::<u64>().map_err(|e| format!("{flag}: {e}"));
        match flag.as_str() {
            "--prompt" => prompt = Some(PathBuf::from(value)),
            "--cases" => cases = Some(number()?),
            "--crash-after" => crash_after = Some(number()?),
            "--output" => output = Some(PathBuf::from(value)),
            "--ignore-base-url" => base_url = Some(value),
            "--format" if value == "promptfoo" || value == "cases" => {
                promptfoo = value == "promptfoo";
            }
            _ => return Err(format!("unknown argument: {flag} {value}")),
        }
    }
    Ok(Args {
        prompt: prompt.ok_or("--prompt is required")?,
        cases: cases.ok_or("--cases is required")?,
        promptfoo,
        output,
        base_url,
        crash_after,
    })
}

fn run(args: Args) -> Result<ExitCode, String> {
    let output = args
        .output
        .or_else(|| std::env::var_os("PRECI_EVAL_OUT").map(PathBuf::from))
        .ok_or("neither --output nor PRECI_EVAL_OUT says where the results go")?;
    let base_url = args
        .base_url
        .or_else(|| std::env::var("ANTHROPIC_BASE_URL").ok())
        .ok_or("ANTHROPIC_BASE_URL is not set")?;
    let key = std::env::var("ANTHROPIC_API_KEY").unwrap_or_else(|_| "stub-key".into());
    let prompt = std::fs::read_to_string(&args.prompt)
        .map_err(|e| format!("{}: {e}", args.prompt.display()))?;
    let url = format!("{}/v1/messages", base_url.trim_end_matches('/'));
    // The address is a local one, which a proxy from the environment couldn't reach.
    let agent: ureq::Agent = ureq::Agent::config_builder().proxy(None).build().into();

    let crash = args.crash_after;
    let mut rows = Vec::new();
    for i in 0..args.cases {
        if crash == Some(i) {
            return Ok(ExitCode::from(3));
        }
        let input = format!("{}\ncase {i}", prompt.trim_end());
        let answer: Value = agent
            .post(&url)
            .header("x-api-key", &key)
            .header("anthropic-version", "2023-06-01")
            .send_json(json!({"model": "stub-model", "max_tokens": 50,
                "messages": [{"role": "user", "content": input}]}))
            .and_then(|mut r| r.body_mut().read_json())
            .map_err(|e| format!("case {i}: {e}"))?;
        let right = answer["content"][0]["text"].as_str().map(str::trim) == Some("right");
        let score = u64::from(right);
        rows.push(if args.promptfoo {
            let used = |field: &str| answer["usage"][field].as_u64().unwrap_or(0);
            let (prompt_tokens, completion) = (used("input_tokens"), used("output_tokens"));
            json!({"promptIdx": 0, "testIdx": i, "vars": {"case": i},
                "provider": {"id": "stub-model"}, "success": right, "score": score,
                "tokenUsage": {"prompt": prompt_tokens, "completion": completion,
                    "total": prompt_tokens + completion}})
        } else {
            // The input leaves the prompt out: a case is the same case on both sides.
            json!({"id": format!("case {i}"), "input": format!("case {i}"), "score": score})
        });
    }
    if crash == Some(args.cases) {
        return Ok(ExitCode::from(3));
    }

    let results = if args.promptfoo {
        json!({"results": {"version": 3, "results": rows}})
    } else {
        Value::Array(rows)
    };
    if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&output, results.to_string())
        .map_err(|e| format!("{}: {e}", output.display()))?;
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    parse().and_then(run).unwrap_or_else(|e| {
        eprintln!("stub-eval: {e}");
        ExitCode::FAILURE
    })
}
