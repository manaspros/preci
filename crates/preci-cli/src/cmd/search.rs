//! `preci search <text>`: find lines in the logs of past runs.

use clap::Args;
use preci_index::SearchQuery;
use serde_json::json;

use super::store::{Store, db_error, print_json};

#[derive(Args, Debug)]
pub struct SearchArgs {
    /// Words or a phrase to look for.
    pub text: String,
    /// Only look in this run.
    #[arg(long)]
    pub run: Option<String>,
    /// Only look in this check.
    #[arg(long)]
    pub check: Option<String>,
    /// Most hits to show (default 5, at most 20).
    #[arg(long)]
    pub limit: Option<usize>,
    /// Print the hits as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn search(args: SearchArgs) -> i32 {
    let store = match Store::open(args.json) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let index = match store.index() {
        Ok(i) => i,
        Err(code) => return code,
    };
    let mut query = SearchQuery {
        text: args.text.clone(),
        run: args.run,
        check: args.check,
        ..SearchQuery::default()
    };
    if let Some(limit) = args.limit {
        query.limit = limit;
    }
    let hits = match index.search(&query) {
        Ok(h) => h,
        Err(e) => return db_error(&e),
    };
    if args.json {
        let items: Vec<_> = hits
            .iter()
            .map(|h| {
                json!({
                    "run": h.run,
                    "check": h.check,
                    "from": h.from,
                    "to": h.to,
                    "snippet": h.snippet,
                })
            })
            .collect();
        return print_json(&serde_json::Value::Array(items));
    }
    if hits.is_empty() {
        println!(
            "preci: no matches for \"{}\" in the saved logs. Run `preci digest` to see what the latest run reported.",
            args.text
        );
        return 0;
    }
    for h in &hits {
        let snippet = h.snippet.split_whitespace().collect::<Vec<_>>().join(" ");
        println!("{} {} lines {}-{}: {snippet}", h.run, h.check, h.from, h.to);
    }
    0
}
