//! `preci history <test-id>`: how one test has done across saved runs.

use std::collections::BTreeSet;

use clap::Args;
use preci_digest::command::quote;
use preci_flaky::History;
use serde_json::json;

use super::store::{Store, db_error, fail, print_json};

/// How many saved runs are searched.
const RUNS_SEARCHED: usize = 50;

#[derive(Args, Debug)]
pub struct HistoryArgs {
    /// The test id as `preci digest` shows it.
    pub test_id: String,
    /// Print the history as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn history(args: HistoryArgs) -> i32 {
    let store = match Store::open(args.json) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let index = match store.index() {
        Ok(i) => i,
        Err(code) => return code,
    };
    let reports = match index.recent_reports(RUNS_SEARCHED) {
        Ok(r) => r,
        Err(e) => return db_error(&e),
    };

    // Exact id first, then a case-insensitive substring.
    let wanted = args.test_id.to_lowercase();
    let all_ids: BTreeSet<&str> = reports
        .iter()
        .flat_map(|r| &r.checks)
        .flat_map(|c| &c.failures)
        .filter_map(|f| f.test_id.as_deref())
        .collect();
    let chosen: Vec<&str> = if all_ids.contains(args.test_id.as_str()) {
        vec![args.test_id.as_str()]
    } else {
        all_ids
            .iter()
            .copied()
            .filter(|id| id.to_lowercase().contains(&wanted))
            .collect()
    };
    let test_id = match chosen.as_slice() {
        [] => {
            let search = quote(&args.test_id)
                .filter(|q| !q.starts_with('-'))
                .map_or_else(
                    || "preci digest".to_string(),
                    |q| format!("preci search {q}"),
                );
            return fail(format!(
                "no failure of a test called \"{}\" is saved in the last {RUNS_SEARCHED} runs. It may be passing, or its id may differ. Run `{search}` to look further.",
                args.test_id
            ));
        }
        [one] => *one,
        many => {
            let shown: Vec<&str> = many.iter().copied().take(5).collect();
            let first = quote(shown[0]).unwrap_or_else(|| "<test id>".into());
            return fail(format!(
                "\"{}\" matches {} tests: {}. Run `preci history {first}` with the full id of one.",
                args.test_id,
                many.len(),
                shown.join("; ")
            ));
        }
    };

    let mut runs = Vec::new();
    let mut fingerprints = BTreeSet::new();
    for report in &reports {
        for check in &report.checks {
            for f in check
                .failures
                .iter()
                .filter(|f| f.test_id.as_deref() == Some(test_id))
            {
                fingerprints.insert(f.fingerprint.clone());
                runs.push(json!({
                    "run": report.id.0,
                    "commit": report.commit,
                    "check": check.name,
                    "started_at": report.started_at,
                    "novelty": f.novelty,
                    "message": f.message,
                }));
            }
        }
    }

    let mut counts: Option<(u32, u32, bool)> = None;
    let mut note: Option<String> = None;
    match History::open(&store.paths.index_db) {
        Ok(h) => {
            let (mut passes, mut failures, mut flaky) = (0u32, 0u32, false);
            for fp in &fingerprints {
                match h.summary(fp) {
                    Ok(s) => {
                        passes += s.passes;
                        failures += s.failures;
                        flaky |= s.flaky;
                    }
                    Err(e) => {
                        note = Some(format!(
                            "could not read the flaky history: {e:#}. Run `preci doctor`."
                        ));
                        break;
                    }
                }
            }
            if note.is_none() {
                counts = Some((passes, failures, flaky));
            }
        }
        Err(e) => {
            note = Some(format!(
                "could not open the flaky history: {e:#}. Run `preci doctor`."
            ));
        }
    }

    if args.json {
        return print_json(&json!({
            "test_id": test_id,
            "passes": counts.map(|c| c.0),
            "failures": counts.map(|c| c.1),
            "flaky": counts.map(|c| c.2),
            "note": note,
            "runs": runs,
        }));
    }

    println!("{test_id}");
    println!(
        "  failed in {} of the last {} saved runs.",
        runs.len(),
        reports.len()
    );
    match (counts, &note) {
        (Some((passes, failures, flaky)), _) => {
            println!("  recorded {passes} passes and {failures} failures.");
            if flaky {
                println!(
                    "  Flaky: it has both passed and failed on identical code, so preci reports it as FLAKY, not as a new failure."
                );
            } else if passes == 0 {
                println!("  It has not passed since preci started recording it.");
            }
        }
        (None, Some(n)) => println!("  pass/fail counts unavailable: {n}"),
        (None, None) => {}
    }
    for r in &runs {
        println!(
            "  {} {} ({}) {}",
            r["run"].as_str().unwrap_or(""),
            r["check"].as_str().unwrap_or(""),
            r["novelty"].as_str().unwrap_or("unknown"),
            r["message"].as_str().unwrap_or("")
        );
    }
    println!("Next: `preci digest {}`", reports[0].id.0);
    0
}
