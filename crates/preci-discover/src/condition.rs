//! What the `if:` of a job or step means for a run in which nothing has failed.

use serde_norway::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Runs {
    Yes,
    /// Only after a failure, or never.
    No,
    /// It depends on something that only GitHub knows.
    Maybe,
}

/// `always()`, `success()` and `!cancelled()` hold in a normal run and `failure()` doesn't. They
/// can be combined with `&&`, `||`, `!` and parentheses. Anything else is a `Maybe`.
pub(crate) fn runs(condition: Option<&Value>) -> Runs {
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
            match either(&mut rest) {
                Some(answer) if rest.trim().is_empty() => answer,
                _ => Runs::Maybe,
            }
        }
        Some(_) => Runs::Maybe,
    }
}

/// `a || b`
fn either(rest: &mut &str) -> Option<Runs> {
    let mut answer = both(rest)?;
    while eat(rest, "||") {
        answer = match (answer, both(rest)?) {
            (Runs::Yes, _) | (_, Runs::Yes) => Runs::Yes,
            (Runs::No, Runs::No) => Runs::No,
            _ => Runs::Maybe,
        };
    }
    Some(answer)
}

/// `a && b`
fn both(rest: &mut &str) -> Option<Runs> {
    let mut answer = one(rest)?;
    while eat(rest, "&&") {
        answer = match (answer, one(rest)?) {
            (Runs::No, _) | (_, Runs::No) => Runs::No,
            (Runs::Yes, Runs::Yes) => Runs::Yes,
            _ => Runs::Maybe,
        };
    }
    Some(answer)
}

fn one(rest: &mut &str) -> Option<Runs> {
    if eat(rest, "!") {
        // In `!a == b` the `!` belongs to `a` only, but then both are a `Maybe`.
        return Some(match one(rest)? {
            Runs::Yes => Runs::No,
            Runs::No => Runs::Yes,
            Runs::Maybe => Runs::Maybe,
        });
    }
    if eat(rest, "(") {
        let answer = either(rest)?;
        return eat(rest, ")").then_some(answer);
    }
    let word = atom(rest)?.to_ascii_lowercase();
    Some(match word.replace(' ', "").as_str() {
        "" => return None,
        "always()" | "success()" | "true" => Runs::Yes,
        "failure()" | "cancelled()" | "false" => Runs::No,
        _ => Runs::Maybe,
    })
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
            ("always() && github.event_name == 'push'", Runs::Maybe),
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
            assert_eq!(runs(Some(&Value::String(text.into()))), want, "{text}");
        }
        assert_eq!(runs(None), Runs::Yes);
        assert_eq!(runs(Some(&Value::Bool(false))), Runs::No);
    }
}
