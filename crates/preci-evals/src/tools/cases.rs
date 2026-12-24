//! preci's own format, for anything that isn't one of the known tools:
//! `[{"id": "...", "input": ..., "score": 0.0 to 1.0}]`.

use serde_json::Value;

use super::{Doc, array, hash, in_range, number, text};
use crate::CaseScore;

pub(super) fn read(doc: &Value) -> Result<Doc, String> {
    let mut cases = Vec::new();
    for (i, row) in array(Some(doc), "the file")?.iter().enumerate() {
        let id = text(row.get("id")).ok_or_else(|| format!("entry {} has no `id`", i + 1))?;
        let score = number(row.get("score"))
            .ok_or_else(|| format!("case `{id}` has no `score` that is a number"))?;
        cases.push(CaseScore {
            score: in_range(&id, score)?,
            input_hash: hash(row.get("input").unwrap_or(&Value::Null)),
            id,
        });
    }
    Ok(Doc {
        cases,
        ..Doc::default()
    })
}
