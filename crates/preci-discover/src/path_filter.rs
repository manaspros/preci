//! The `paths` of a workflow's triggers, for its checks here.
//!
//! GitHub skips the workflow when no changed file matches, so preci can skip its checks too. That is
//! certain only for a plain list that all its triggers share: with any doubt the checks get no
//! `paths` and always run.

use serde_norway::Value;

/// Triggers that a push or a pull request never starts.
const ELSEWHERE: &[&str] = &["workflow_dispatch", "schedule"];

/// Signs that mean something else to GitHub than to preci: `?` and `+` repeat what stands before
/// them there, and `!` makes an exception.
const UNLIKE: &[char] = &['!', '?', '+', '[', ']', '{', '}', '\\', '$'];

/// The globs that all triggers in `on` have in common. Empty when a check could be skipped that
/// GitHub runs.
///
/// `*` stops at a `/` for GitHub and doesn't here. So a glob can match more files here, never fewer.
pub(crate) fn of(on: Option<&Value>) -> Vec<String> {
    let Some(Value::Mapping(triggers)) = on else {
        return vec![];
    };
    let mut shared: Option<Vec<String>> = None;
    for (event, filter) in triggers {
        if event.as_str().is_some_and(|e| ELSEWHERE.contains(&e)) {
            continue;
        }
        let Some(globs) = plain_list(filter) else {
            return vec![];
        };
        let same = |other: &Vec<String>| sorted(other) == sorted(&globs);
        if !shared.as_ref().is_none_or(same) {
            return vec![];
        }
        shared.get_or_insert(globs);
    }
    shared.unwrap_or_default()
}

fn sorted(globs: &[String]) -> Vec<&String> {
    let mut globs: Vec<&String> = globs.iter().collect();
    globs.sort();
    globs
}

fn plain_list(filter: &Value) -> Option<Vec<String>> {
    if filter.get("paths-ignore").is_some() {
        return None;
    }
    let globs: Vec<String> = match filter.get("paths")? {
        Value::String(one) => vec![one.clone()],
        Value::Sequence(all) => all
            .iter()
            .map(|glob| glob.as_str().map(str::to_string))
            .collect::<Option<_>>()?,
        _ => return None,
    };
    let plain = |glob: &String| !glob.trim().is_empty() && !glob.contains(UNLIKE);
    (!globs.is_empty() && globs.iter().all(plain)).then_some(globs)
}
