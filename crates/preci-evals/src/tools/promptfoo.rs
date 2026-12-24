//! promptfoo's `--output x.json`: `results.results[]`, one row per test, prompt and provider.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{Doc, array, canonical, hash, in_range, message, number, short, text, tokens};
use crate::CaseScore;

/// `ResultFailureReason.ERROR`: the call or the grader broke. 1 is a failed assertion.
const FAILED_BY_ERROR: u64 = 2;

pub(super) fn read(doc: &Value) -> Result<Doc, String> {
    let summary = &doc["results"];
    let rows = array(summary.get("results"), "`results.results`")?;

    // `promptIdx` counts the prompts of all providers in one row. Counting per provider keeps a
    // provider's cases paired when another provider gets one more prompt.
    let mut prompts: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
    for row in rows {
        prompts
            .entry(provider(row)?)
            .or_default()
            .insert(prompt(row)?);
    }

    let mut out = Doc::default();
    let mut cost = 0.0;
    for row in rows {
        let (provider, prompt) = (provider(row)?, prompt(row)?);
        let nth = prompts[&provider].range(..=prompt).count();
        let mut vars = row.get("vars").cloned().unwrap_or(Value::Null);
        if let Some(v) = vars.as_object_mut() {
            // Filled by promptfoo with the model's earlier answers.
            v.remove("_conversation");
        }
        let label = message(row.get("description"))
            .or_else(|| message(row["testCase"].get("description")))
            .unwrap_or_else(|| short(&canonical(&vars)));
        // The text of the prompt stays out: editing it is what the eval measures.
        let id = format!("{label} [prompt {nth}, {provider}]");
        let score =
            number(row.get("score")).ok_or_else(|| format!("case `{id}` has no `score`"))?;
        let score = in_range(&id, score)?;
        if row["failureReason"].as_u64() == Some(FAILED_BY_ERROR) && out.incomplete.is_none() {
            let why = message(row.get("error")).unwrap_or_else(|| "no reason given".into());
            out.incomplete = Some(format!("case `{id}` ended with an error: {why}"));
        }
        cost += number(row.get("cost")).unwrap_or(0.0);
        out.cases.push(CaseScore {
            id,
            input_hash: hash(&vars),
            score,
        });
    }
    let usage = &summary["stats"]["tokenUsage"];
    let total = usage["total"].as_u64().map(|n| {
        let graders = usage["assertions"]["total"].as_u64().unwrap_or(0);
        n.saturating_add(graders)
    });
    out.tokens = tokens(total, Some(cost));
    Ok(out)
}

/// The label if the user gave one, so that a labelled provider still pairs after a model swap.
fn provider(row: &Value) -> Result<String, String> {
    let p = &row["provider"];
    text(p.get("label"))
        .or_else(|| text(p.get("id")))
        .or_else(|| text(Some(p)))
        .ok_or_else(|| "a result has no `provider`".into())
}

fn prompt(row: &Value) -> Result<u64, String> {
    row["promptIdx"]
        .as_u64()
        .ok_or_else(|| "a result has no `promptIdx`".into())
}
