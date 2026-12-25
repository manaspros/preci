//! What the `if:` of a job or step means for a run in which nothing has failed.

use std::collections::BTreeMap;

use serde_norway::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Runs {
    Yes,
    /// Only after a failure, or never.
    No,
    /// It depends on something that only GitHub knows.
    Maybe,
}

/// What is known about the run that a condition or a value is read for.
#[derive(Debug, Clone, Default)]
pub(crate) struct Facts {
    /// The values of one leg of the matrix. `None`: the job has no matrix, or one that only GitHub
    /// can work out.
    pub matrix: Option<BTreeMap<String, String>>,
    /// What a workflow or an action of the repo is called with. `None` outside of one.
    pub inputs: Option<BTreeMap<String, String>>,
}

impl Facts {
    /// The value of `matrix.x` or `inputs.x`. Empty, as on GitHub, when there is no such one.
    /// Of `matrix.x || 'y'` it is the first that is not empty. `None` for anything longer.
    pub fn value(&self, path: &str) -> Option<String> {
        if let Some((first, rest)) = path.split_once("||") {
            let first = self.value(first.trim())?;
            let rest = rest.trim();
            return match ["", "false", "0"].contains(&&*first) {
                true => literal(rest).or_else(|| self.value(rest)),
                false => Some(first),
            };
        }
        if path.contains(|c: char| !c.is_ascii_alphanumeric() && !"._-".contains(c)) {
            return None;
        }
        let (from, name) = match path.split_once('.')? {
            ("matrix", name) => (self.matrix.as_ref()?, name),
            ("inputs", name) => (self.inputs.as_ref()?, name),
            _ => return None,
        };
        let value = from.get(name).cloned().unwrap_or_default();
        (!value.contains("${{")).then_some(value)
    }
}

/// `always()`, `success()` and `!cancelled()` hold in a normal run and `failure()` doesn't. So does
/// what is true for every push or pull request with changes in the files that the job is about. They
/// can be combined with `&&`, `||`, `!` and parentheses. Anything else is a `Maybe`.
pub(crate) fn runs(condition: Option<&Value>, facts: &Facts) -> Runs {
    match condition {
        None | Some(Value::Null) => Runs::Yes,
        Some(Value::Bool(true)) => Runs::Yes,
        Some(Value::Bool(false)) => Runs::No,
        Some(Value::String(text)) => {
            let text = text.trim();
            let inner = text
                .strip_prefix("${{")
                .and_then(|t| t.strip_suffix("}}"))
                .unwrap_or(text);
            let mut rest = inner;
            match either(&mut rest, facts) {
                Some(answer) if rest.trim().is_empty() => answer,
                _ => Runs::Maybe,
            }
        }
        Some(_) => Runs::Maybe,
    }
}

/// `a || b`
fn either(rest: &mut &str, facts: &Facts) -> Option<Runs> {
    let mut answer = both(rest, facts)?;
    while eat(rest, "||") {
        answer = match (answer, both(rest, facts)?) {
            (Runs::Yes, _) | (_, Runs::Yes) => Runs::Yes,
            (Runs::No, Runs::No) => Runs::No,
            _ => Runs::Maybe,
        };
    }
    Some(answer)
}

/// `a && b`
fn both(rest: &mut &str, facts: &Facts) -> Option<Runs> {
    let mut answer = one(rest, facts)?;
    while eat(rest, "&&") {
        answer = match (answer, one(rest, facts)?) {
            (Runs::No, _) | (_, Runs::No) => Runs::No,
            (Runs::Yes, Runs::Yes) => Runs::Yes,
            _ => Runs::Maybe,
        };
    }
    Some(answer)
}

fn one(rest: &mut &str, facts: &Facts) -> Option<Runs> {
    if eat(rest, "!") {
        let group = rest.trim_start().starts_with(['(', '!']);
        if !group {
            let text = atom(rest)?;
            // In `!a == b` the `!` belongs to `a` only.
            return Some(match compared(text) {
                Some(_) => Runs::Maybe,
                None if rarely(text) => Runs::Yes,
                None => not(simple(text, facts)?),
            });
        }
        return Some(not(one(rest, facts)?));
    }
    if eat(rest, "(") {
        let answer = either(rest, facts)?;
        return eat(rest, ")").then_some(answer);
    }
    simple(atom(rest)?, facts)
}

fn not(answer: Runs) -> Runs {
    match answer {
        Runs::Yes => Runs::No,
        Runs::No => Runs::Yes,
        Runs::Maybe => Runs::Maybe,
    }
}

fn answer(yes: bool) -> Runs {
    if yes { Runs::Yes } else { Runs::No }
}

fn maybe(yes: bool) -> Runs {
    if yes { Runs::Yes } else { Runs::Maybe }
}

/// A condition without `&&`, `||`, `!` or parentheses around it.
fn simple(text: &str, facts: &Facts) -> Option<Runs> {
    if let Some((left, equal, right)) = compared(text) {
        return Some(comparison(left, equal, right, facts));
    }
    let word = text.to_ascii_lowercase().replace(' ', "");
    Some(match word.as_str() {
        "" => return None,
        "always()" | "success()" | "true" => Runs::Yes,
        "failure()" | "cancelled()" | "false" => Runs::No,
        _ => {
            if let Some(value) = facts.value(text) {
                return Some(answer(!["", "false", "0"].contains(&value.as_str())));
            }
            if let Some((name, first, second)) = call(text) {
                if let (Some(value), Some(part)) = (facts.value(first), literal(second)) {
                    let (value, part) = (value.to_ascii_lowercase(), part.to_ascii_lowercase());
                    match name.to_ascii_lowercase().as_str() {
                        "startswith" => return Some(answer(value.starts_with(&part))),
                        "endswith" => return Some(answer(value.ends_with(&part))),
                        "contains" => return Some(answer(value.contains(&part))),
                        _ => {}
                    }
                }
                return Some(maybe(
                    name.eq_ignore_ascii_case("contains") && filters_files(first),
                ));
            }
            maybe(filters_files(text) && !skips(text))
        }
    })
}

/// `a == b` and `a != b`. The second value is true for `==`.
fn compared(text: &str) -> Option<(&str, bool, &str)> {
    let mut quoted = false;
    let mut depth = 0;
    for (i, c) in text.char_indices() {
        match c {
            '\'' => quoted = !quoted,
            _ if quoted => {}
            '(' => depth += 1,
            ')' => depth -= 1,
            '=' | '!' if depth == 0 && text[i + 1..].starts_with('=') => {
                return Some((text[..i].trim(), c == '=', text[i + 2..].trim()));
            }
            _ => {}
        }
    }
    None
}

/// `startsWith(a, 'b')`
fn call(text: &str) -> Option<(&str, &str, &str)> {
    let (name, rest) = text.split_once('(')?;
    let (first, second) = rest.strip_suffix(')')?.split_once(',')?;
    Some((name.trim(), first.trim(), second.trim()))
}

/// The text of `'x'`, and numbers and `true` as they are.
fn literal(text: &str) -> Option<String> {
    let quoted = text.strip_prefix('\'').and_then(|t| t.strip_suffix('\''));
    let plain = || {
        let word = ["true", "false"].contains(&text) || text.parse::<f64>().is_ok();
        word.then_some(text)
    };
    quoted.or_else(plain).map(str::to_string)
}

fn comparison(left: &str, equal: bool, right: &str, facts: &Facts) -> Runs {
    // A fork may not see the secrets of the repo. This is the repo itself.
    if left.ends_with(".head.repo.full_name") && right == "github.repository" {
        return Runs::Yes;
    }
    let Some(right) = literal(right) else {
        return Runs::Maybe;
    };
    if let Some(value) = facts.value(left) {
        return answer(value.eq_ignore_ascii_case(&right) == equal);
    }
    let is = |words: &[&str]| words.contains(&right.as_str());
    let parts: Vec<&str> = left.split('.').collect();
    match parts[..] {
        // preci runs for a push and for a pull request, and for nothing else.
        ["github", "event_name"] => {
            maybe(equal == is(&["push", "pull_request", "pull_request_target"]))
        }
        ["github", "repository" | "repository_owner"] => maybe(equal),
        // Somebody who isn't a bot.
        ["github", "actor" | "triggering_actor"] => maybe(!equal),
        ["github", "event", "pull_request", "user", "login"] => maybe(!equal),
        ["github", "event", "pull_request", "draft"] => maybe(equal == is(&["false"])),
        [.., "head", "repo", "fork"] => maybe(equal == is(&["false"])),
        ["runner", "os"] => maybe(equal == is(&["Linux"])),
        ["needs", _, "result"] | ["steps", _, "outcome" | "conclusion"] => maybe(match equal {
            true => is(&["success"]),
            false => is(&["failure", "cancelled", "skipped"]),
        }),
        // Without a cache the step has something to do.
        ["steps", _, "outputs", "cache-hit"] => maybe(equal != is(&["true"])),
        _ if skips(left) => maybe(equal == is(&["false", ""])),
        _ if filters_files(left) => maybe(match equal {
            true => is(&["true"]),
            false => is(&["false", "", "[]"]),
        }),
        _ => Runs::Maybe,
    }
}

/// The result of a step or job that looks which files changed: `needs.changes.outputs.web`. Here the
/// change is the one that is pushed, and a check too many does no harm.
fn filters_files(path: &str) -> bool {
    const WORDS: [&str; 10] = [
        "files", "changes", "changed", "change", "filter", "filters", "paths", "affected", "diff",
        "modified",
    ];
    let parts: Vec<&str> = path.split('.').collect();
    let ["needs" | "steps", id, "outputs", name] = parts[..] else {
        return false;
    };
    let mut words = [id, name]
        .into_iter()
        .flat_map(|p| p.split(|c: char| !c.is_ascii_alphanumeric()));
    words.any(|w| WORDS.contains(&w.to_ascii_lowercase().as_str()))
}

/// The result of a job that looks whether this was checked before: `needs.pre.outputs.should_skip`.
fn skips(path: &str) -> bool {
    let parts: Vec<&str> = path.split('.').collect();
    let ["needs" | "steps", _, "outputs", name] = parts[..] else {
        return false;
    };
    let mut words = name.split(|c: char| !c.is_ascii_alphanumeric());
    words.any(|w| ["skip", "skipped"].contains(&w.to_ascii_lowercase().as_str()))
}

/// True for few pushes only, so its opposite holds: `contains(..., '[skip ci]')`, a draft, a job
/// that failed.
fn rarely(text: &str) -> bool {
    if skips(text) || text.ends_with(".pull_request.draft") || text.ends_with(".head.repo.fork") {
        return true;
    }
    let Some((name, first, second)) = call(text) else {
        return false;
    };
    let said = literal(second).unwrap_or_default().to_ascii_lowercase();
    // `!contains(github.event.pull_request.labels.*.name, 'no-tests')`
    let label = first.contains(".labels.");
    let message = first.starts_with("github.event.") && said.contains("skip");
    let failed = first == "needs.*.result" && ["failure", "cancelled"].contains(&said.as_str());
    name.eq_ignore_ascii_case("contains") && (label || message || failed)
}

fn eat(rest: &mut &str, token: &str) -> bool {
    match rest.trim_start().strip_prefix(token) {
        Some(after) => {
            *rest = after;
            true
        }
        None => false,
    }
}

/// The text up to the next `&&`, `||` or `)` that isn't inside quotes or parentheses.
fn atom<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let text = *rest;
    let (mut depth, mut quoted) = (0, false);
    let mut end = text.len();
    for (i, c) in text.char_indices() {
        match c {
            '\'' => quoted = !quoted,
            _ if quoted => {}
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ')' => {
                end = i;
                break;
            }
            '&' | '|' if depth == 0 && text[i + 1..].starts_with(c) => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    *rest = &text[end..];
    (!quoted).then(|| text[..end].trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions_are_read_for_a_run_without_failures() {
        let cases = [
            ("always()", Runs::Yes),
            ("${{ !cancelled() }}", Runs::Yes),
            ("${{ always() && !cancelled() }}", Runs::Yes),
            ("success() || failure()", Runs::Yes),
            ("!(failure() || cancelled())", Runs::Yes),
            ("Success()", Runs::Yes),
            ("failure()", Runs::No),
            ("${{ failure() && matrix.os == 'a && b' }}", Runs::No),
            ("cancelled()", Runs::No),
            ("false", Runs::No),
            ("github.ref == 'refs/heads/main'", Runs::Maybe),
            ("always() && github.event_name == 'push'", Runs::Yes),
            ("always() && github.event_name == 'release'", Runs::Maybe),
            ("always() || github.event_name == 'push'", Runs::Yes),
            ("contains(github.ref, 'x || y') || failure()", Runs::Maybe),
            ("failure() == true", Runs::Maybe),
            ("(always()) == false", Runs::Maybe),
            ("${{ always() }} && ${{ x }}", Runs::Maybe),
            ("always() &&", Runs::Maybe),
            ("'open", Runs::Maybe),
            ("", Runs::Maybe),
        ];
        for (text, want) in cases {
            let got = runs(Some(&Value::String(text.into())), &Facts::default());
            assert_eq!(got, want, "{text}");
        }
        assert_eq!(runs(None, &Facts::default()), Runs::Yes);
        assert_eq!(runs(Some(&Value::Bool(false)), &Facts::default()), Runs::No);
    }
}
