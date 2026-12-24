//! Inspect's log as JSON, one file per task: `status` and `samples[]`.

use serde_json::{Map, Value, json};

use super::{Doc, array, hash, in_range, message, text};
use crate::CaseScore;

pub(super) fn read(doc: &Value) -> Result<Doc, String> {
    let status = doc["status"].as_str().ok_or("it has no `status`")?;
    let mut out = Doc::default();
    if status != "success" {
        let why = message(doc.get("error")).map_or(String::new(), |w| format!(": {w}"));
        out.incomplete = Some(format!("Inspect ended with status `{status}`{why}"));
    } else if doc["invalidated"] == true {
        out.incomplete = Some("some samples in Inspect's log were marked invalid".into());
    }
    let task = text(doc["eval"].get("task")).unwrap_or_else(|| "task".into());
    let samples = match doc.get("samples") {
        None | Some(Value::Null) if out.incomplete.is_some() => &[],
        None | Some(Value::Null) => {
            return Err("it has no samples. Remove `--no-log-samples` from the command.".into());
        }
        some => array(some, "`samples`")?,
    };
    for sample in samples {
        let id = text(sample.get("id")).ok_or("a sample has no `id`")?;
        let id = format!("{task}/{id}");
        let mut broken = message(sample.get("error"));
        let mut values = Vec::new();
        for s in sample["scores"]
            .as_object()
            .into_iter()
            .flat_map(Map::values)
        {
            collect(&id, &s["value"], &mut values)?;
        }
        if values.is_empty() || values.contains(&None) {
            broken = broken.or(Some("it was not scored".into()));
        }
        if let Some(why) = broken {
            let why = format!("sample `{id}`: {why}");
            out.incomplete = out.incomplete.take().or(Some(why));
            continue;
        }
        out.cases.push(CaseScore {
            score: values.iter().flatten().sum::<f64>() / values.len() as f64,
            input_hash: hash(&json!([
                without_ids(&sample["input"]),
                sample["target"],
                sample["choices"]
            ])),
            id,
        });
    }
    if let Some(usage) = doc["stats"]["model_usage"].as_object() {
        let total = usage.values().filter_map(|u| u["total_tokens"].as_u64());
        out.tokens = Some(total.fold(0, u64::saturating_add));
    }
    Ok(out)
}

/// The numbers in one scorer's value, which may hold several. `None` is "not scored": Inspect
/// writes NaN, and `parse` has turned that into `null`.
fn collect(id: &str, value: &Value, into: &mut Vec<Option<f64>>) -> Result<(), String> {
    let n = match value {
        Value::Null => None,
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => Some(word(s).ok_or_else(|| {
            format!("sample `{id}` was scored `{s}`, which preci can't turn into a number")
        })?),
        Value::Array(list) => return list.iter().try_for_each(|v| collect(id, v, into)),
        Value::Object(map) => return map.values().try_for_each(|v| collect(id, v, into)),
    };
    into.push(n.map(|n| in_range(id, n)).transpose()?);
    Ok(())
}

/// The words Inspect itself counts as numbers: correct, partial, incorrect and no answer.
fn word(s: &str) -> Option<f64> {
    match s {
        "C" => Some(1.0),
        "P" => Some(0.5),
        "I" | "N" => Some(0.0),
        _ => match s.to_lowercase().as_str() {
            "yes" | "true" => Some(1.0),
            "no" | "false" => Some(0.0),
            number => number.parse().ok().filter(|n: &f64| n.is_finite()),
        },
    }
}

/// Chat messages carry an id that is random in every run.
fn without_ids(input: &Value) -> Value {
    let mut input = input.clone();
    for message in input.as_array_mut().into_iter().flatten() {
        if let Some(m) = message.as_object_mut() {
            m.remove("id");
        }
    }
    input
}
