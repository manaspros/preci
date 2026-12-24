//! `claude plugin eval --json <path>`, schema version 1.

use serde_json::Value;

use super::{Doc, array, hash, in_range, message, number, text, tokens};
use crate::CaseScore;

pub(super) fn read(doc: &Value) -> Result<Doc, String> {
    let mut out = Doc::default();
    if doc["partial"] == true {
        let why = text(doc.get("partialReason")).unwrap_or_else(|| "no reason given".into());
        out.incomplete = Some(format!("claude plugin eval stopped early: {why}"));
    }
    for case in array(doc.get("cases"), "`cases`")? {
        let id = text(case.get("name")).ok_or("a case has no `name`")?;
        let runs = case["arms"]["with"].as_array();
        for run in runs.into_iter().flatten() {
            // A run that ended on an API error scores 0 without being graded, and one without
            // its paid graders is graded on less than the others.
            let why = message(run.get("error")).or_else(|| {
                (run["skippedPaidGraders"] == true).then(|| "its graders were skipped".into())
            });
            if let Some(why) = why {
                out.incomplete = out
                    .incomplete
                    .take()
                    .or(Some(format!("case `{id}`: {why}")));
            }
        }
        let score = match number(case["aggregates"].get("score")) {
            Some(score) => score,
            None if out.incomplete.is_some() => continue,
            None => return Err(format!("case `{id}` has no `aggregates.score`")),
        };
        out.cases.push(CaseScore {
            score: in_range(&id, score)?,
            // The documented result has no field for what a case asks, so an edited case can't
            // be told from an unchanged one.
            input_hash: hash(&Value::Null),
            id,
        });
    }
    let count = |key: &str| doc["aggregates"][key].as_u64();
    out.failed = count("casesPassed") < count("casesTotal");
    out.tokens = tokens(None, number(doc.get("costUsd")));
    Ok(out)
}
