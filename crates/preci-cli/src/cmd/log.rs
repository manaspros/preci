//! `preci log <run> <check> [--lines a-b]`: a bounded slice of one check's log.

use clap::Args;
use preci_digest::command;
use preci_index::MAX_RANGE_LINES;
use serde_json::json;

use super::store::{Store, db_error, fail, print_json};

#[derive(Args, Debug)]
pub struct LogArgs {
    /// The run id, such as r_1a2b3c4d.
    pub run: String,
    /// The check name.
    pub check: String,
    /// Lines to show, such as `10-40` (default `1-200`; at most 200 lines).
    #[arg(long, value_name = "A-B")]
    pub lines: Option<String>,
    /// Print the slice as JSON.
    #[arg(long)]
    pub json: bool,
}

/// `"a-b"` or `"a"`, both ends 1-based and inclusive.
fn parse_range(text: &str) -> Option<(u64, u64)> {
    let (from, to) = match text.split_once('-') {
        Some((a, b)) => (a.trim().parse().ok()?, b.trim().parse().ok()?),
        None => {
            let n: u64 = text.trim().parse().ok()?;
            (n, n)
        }
    };
    (from >= 1 && to >= from).then_some((from, to))
}

pub fn log(args: LogArgs) -> i32 {
    let (from, to) = match args.lines.as_deref() {
        None => (1, MAX_RANGE_LINES),
        Some(text) => match parse_range(text) {
            Some(r) => r,
            None => {
                return fail(format!(
                    "--lines wants a range like 10-40, smaller number first, starting at 1 (you gave \"{text}\"). Run `{}`.",
                    command::log(&args.run, &args.check, Some((1, 50)))
                ));
            }
        },
    };
    let to = to.min(from.saturating_add(MAX_RANGE_LINES - 1));

    let store = match Store::open(args.json) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let report = match store.report(Some(&args.run)) {
        Ok(r) => r,
        Err(code) => return code,
    };
    if !report.checks.iter().any(|c| c.name == args.check) {
        let names: Vec<&str> = report.checks.iter().map(|c| c.name.as_str()).collect();
        return fail(format!(
            "run {} has no check called {}. Its checks are: {}. Run `preci digest {}` to see how each one went.",
            args.run,
            args.check,
            names.join(", "),
            args.run
        ));
    }
    let log_path = report
        .checks
        .iter()
        .find(|c| c.name == args.check)
        .map(|c| c.log_path.clone());
    if let Some(p) = log_path.filter(|p| !p.is_file()) {
        return fail(format!(
            "the log for {} in run {} is no longer on disk ({}). Run `preci run` to make a fresh one.",
            args.check,
            args.run,
            preci_core::paths::shown(&p)
        ));
    }
    let index = match store.index() {
        Ok(i) => i,
        Err(code) => return code,
    };
    let text = match index.log_range(&args.run, &args.check, from, to) {
        Ok(t) => t,
        Err(e) => return db_error(&e),
    };
    if args.json {
        return print_json(&json!({
            "run": args.run,
            "check": args.check,
            "from": from,
            "to": to,
            "text": text,
        }));
    }
    if text.is_empty() {
        println!(
            "preci: that log has no lines {from}-{to}. Run `{}` to see it from the start.",
            command::log(&args.run, &args.check, None)
        );
    } else {
        println!("{text}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::parse_range;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("2-4"), Some((2, 4)));
        assert_eq!(parse_range(" 5 "), Some((5, 5)));
        assert_eq!(parse_range("4-2"), None);
        assert_eq!(parse_range("0-3"), None);
        assert_eq!(parse_range("a-b"), None);
        assert_eq!(parse_range(""), None);
    }
}
