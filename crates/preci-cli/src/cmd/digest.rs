//! `preci digest [<run>]`: the digest of a finished run (the latest by default).

use clap::Args;

use super::store::{Store, print_json};
use crate::output::{current_mode, render, use_color};

#[derive(Args, Debug)]
pub struct DigestArgs {
    /// The run to show. Defaults to the latest run.
    pub run: Option<String>,
    /// Print the short digest meant for coding agents.
    #[arg(long)]
    pub agent: bool,
    /// Print the whole report as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn digest(args: DigestArgs) -> i32 {
    let store = match Store::open(args.json) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let report = match store.report(args.run.as_deref()) {
        Ok(r) => r,
        Err(code) => return code,
    };
    if args.json {
        return match serde_json::to_value(&report) {
            Ok(v) => print_json(&v),
            Err(e) => super::store::fail(format!("could not print the report: {e}")),
        };
    }
    let notes = store.notes(&report.id.0);
    print!(
        "{}",
        render(&report, current_mode(args.agent), &notes, use_color())
    );
    0
}
