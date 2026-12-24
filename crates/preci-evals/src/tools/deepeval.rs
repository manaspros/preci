//! DeepEval's `test_run_<time>.json`: `testCases[]` and `conversationalTestCases[]`.

use serde_json::{Value, json};

use super::{Doc, array, hash, in_range, message, number, short, text, tokens};
use crate::CaseScore;

pub(super) fn read(doc: &Value) -> Result<Doc, String> {
    let single = doc.get("testCases");
    let chats = doc.get("conversationalTestCases");
    if single.is_none() && chats.is_none() {
        return Err("it has no `testCases`".into());
    }
    let mut out = Doc::default();
    for list in [single, chats].into_iter().flatten() {
        for row in array(Some(list), "`testCases`")? {
            read_case(row, &mut out)?;
        }
    }
    Ok(out)
}

fn read_case(row: &Value, out: &mut Doc) -> Result<(), String> {
    let asks = message(row.get("input")).or_else(|| message(row.get("scenario")));
    let name = text(row.get("name")).ok_or("a test case has no `name`")?;
    // `test_case_3` is only a position: deleting a case would shift all later ones.
    let position = name
        .strip_prefix("conversational_")
        .unwrap_or(&name)
        .strip_prefix("test_case_")
        .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()));
    let id = match asks {
        Some(asks) if position => short(&asks),
        _ => name,
    };

    let metrics = match row.get("metricsData") {
        None | Some(Value::Null) => &[],
        some => array(some, "`metricsData`")?,
    };
    let mut scores = Vec::new();
    let mut broken = None;
    let mut used: Option<u64> = None;
    let mut cost = number(row.get("evaluationCost")).unwrap_or(0.0);
    for m in metrics {
        let metric = text(m.get("name")).unwrap_or_else(|| "a metric".into());
        for count in ["inputTokenCount", "outputTokenCount"] {
            if let Some(n) = m[count].as_u64() {
                used = Some(used.unwrap_or(0).saturating_add(n));
            }
        }
        cost += number(m.get("evaluationCost")).unwrap_or(0.0);
        match (message(m.get("error")), number(m.get("score"))) {
            (None, Some(score)) => {
                refuse_counting_down(&metric, m, score)?;
                scores.push(in_range(&id, score)?);
            }
            (why, _) => {
                let why = why.unwrap_or_else(|| "it gave no score".into());
                broken = Some(format!("{metric} failed on case `{id}`: {why}"));
            }
        }
    }
    let success = row["success"].as_bool();
    let score = if scores.is_empty() {
        success.map(|ok| f64::from(u8::from(ok)))
    } else {
        Some(scores.iter().sum::<f64>() / scores.len() as f64)
    };
    if score.is_none() && broken.is_none() {
        broken = Some(format!("case `{id}` was not scored"));
    }
    out.failed |= success == Some(false);
    out.incomplete = out.incomplete.take().or(broken);
    if let Some(n) = tokens(used, Some(cost)) {
        out.tokens = Some(out.tokens.unwrap_or(0).saturating_add(n));
    }
    let part = |key: &str| row.get(key).cloned().unwrap_or(Value::Null);
    out.cases.extend(score.map(|score| CaseScore {
        input_hash: hash(&json!([
            part("input"),
            part("expectedOutput"),
            part("scenario"),
            part("expectedOutcome"),
        ])),
        id,
        score,
    }));
    Ok(())
}

/// Every metric now passes at `score >= threshold`. In older versions a few passed at
/// `score <= threshold`, and averaging one of those would turn a drop into a gain.
fn refuse_counting_down(metric: &str, m: &Value, score: f64) -> Result<(), String> {
    let (Some(threshold), Some(success)) = (number(m.get("threshold")), m["success"].as_bool())
    else {
        return Ok(());
    };
    if score != threshold && success != (score > threshold) {
        return Err(format!(
            "the metric `{metric}` counts down (a lower score is better), so its scores can't be averaged. Upgrade deepeval."
        ));
    }
    Ok(())
}
