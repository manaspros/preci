//! preci's own condition in the `if:` of a job: how it is written, and how it is found again.
//!
//! It is only ever trusted when it is, byte for byte, what preci would write. A condition that
//! somebody changed can ask for the mark of another job, or not see that it must run.

use serde_norway::Value;

use super::VARIABLE;

/// Lets a job run although one before it was skipped.
pub(super) const AFTER: &str = "!failure() && !cancelled()";

/// The start of each condition. When a person starts a run again, everything runs.
const START: &str = "github.run_attempt > 1 || (github.base_ref != '' && github.base_ref != '";

/// A condition that preci wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Ours {
    /// The job whose mark it asks for.
    pub file: String,
    pub job: String,
    /// The default branch. A pull request to another one always runs.
    pub default: String,
    /// The `if:` that the job had before.
    pub own: Option<String>,
    /// It also runs after a skipped job.
    pub after: bool,
}

impl Ours {
    pub fn text(&self) -> String {
        let mark = format!(
            "{START}{}') || !contains(vars[format('{VARIABLE}{{0}}', github.event.pull_request.head.sha || github.sha)], format('{{0}}:{{1}}:{}/{};', github.event_name, github.head_ref || github.ref))",
            self.default.replace('\'', "''"),
            self.file,
            self.job
        );
        let mut parts = Vec::new();
        if self.after {
            parts.push(AFTER.to_string());
        }
        if let Some(own) = &self.own {
            parts.push(format!("({own})"));
        }
        if parts.is_empty() {
            return mark;
        }
        parts.push(format!("({mark})"));
        parts.join(" && ")
    }

    /// `None`: preci didn't write it, or somebody changed it.
    pub fn read(condition: &str) -> Option<Ours> {
        let (head, mark) = match condition.starts_with(START) {
            true => ("", condition),
            false => {
                let at = condition.rfind(&format!(" && ({START}"))?;
                let mark = condition[at..].strip_prefix(" && (")?.strip_suffix(')')?;
                (&condition[..at], mark)
            }
        };
        let (default, rest) = mark.strip_prefix(START)?.split_once("') || !contains(")?;
        let target = rest.split_once("format('{0}:{1}:")?.1.split_once(";'")?.0;
        let (file, job) = target.split_once('/')?;
        let (after, own) = match head.strip_prefix(AFTER) {
            Some("") => (true, None),
            Some(rest) => (true, Some(rest.strip_prefix(" && ")?)),
            None => (false, Some(head).filter(|h| !h.is_empty())),
        };
        let own = match own {
            Some(own) => Some(inside(own)?.to_string()),
            None => None,
        };
        let ours = Ours {
            file: file.into(),
            job: job.into(),
            default: default.replace("''", "'"),
            own,
            after,
        };
        // With another mark in its own part it can be skipped for that one, too.
        let mixed = ours.own.as_deref().is_some_and(super::uses_marks);
        (!mixed && ours.text() == condition).then_some(ours)
    }

    /// Whether it is the one for `job` in `file`.
    pub fn is_for(&self, file: &str, job: &str) -> bool {
        self.file == file && self.job == job
    }
}

/// `a` of `(a)`, when these two parentheses belong together.
fn inside(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('(')?.strip_suffix(')')?;
    let (mut depth, mut quoted) = (0i32, false);
    for c in inner.chars() {
        match c {
            '\'' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return None;
        }
    }
    (depth == 0 && !quoted).then_some(inner)
}

/// The text of an `if:` without the `${{ }}` around it.
pub(super) fn expression(condition: Option<&Value>) -> Option<String> {
    let text = match condition? {
        Value::String(text) => text.trim().to_string(),
        Value::Bool(b) => b.to_string(),
        _ => return None,
    };
    let inner = text.strip_prefix("${{").and_then(|t| t.strip_suffix("}}"));
    Some(match inner.filter(|t| !t.contains("${{")) {
        Some(inner) => inner.trim().to_string(),
        None => text,
    })
}

/// `if: ${{ condition }}`, as valid YAML.
pub(super) fn line(condition: &str) -> String {
    let value = format!("${{{{ {condition} }}}}");
    match value.contains(": ") || value.contains(" #") {
        true => format!("if: '{}'", value.replace('\'', "''")),
        false => format!("if: {value}"),
    }
}

/// The condition in one line of a file, such as `    if: ${{ x }} # why`.
pub(super) fn in_line(line: &str) -> Option<String> {
    let line = line.trim();
    if !line.starts_with("if:") {
        return None;
    }
    let map: Value = serde_norway::from_str(line).ok()?;
    expression(map.get("if"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_condition_is_found_again_only_as_it_was_written() {
        for own in [None, Some("a || b"), Some("contains(x, ')') && (y)")] {
            for after in [false, true] {
                let ours = Ours {
                    file: "ci.yml".into(),
                    job: "test".into(),
                    default: "it's".into(),
                    own: own.map(String::from),
                    after,
                };
                let text = ours.text();
                assert_eq!(Ours::read(&text).as_ref(), Some(&ours), "{text}");
                assert_eq!(in_line(&line(&text)).as_deref(), Some(text.as_str()));
                for changed in [
                    text.replace("> 1", "> 2"),
                    text.replace("head.sha", "base.sha"),
                    format!("{text} || true"),
                    format!("true || {text}"),
                    format!("(a) || (b) && {text}"),
                ] {
                    assert_eq!(Ours::read(&changed), None, "{changed}");
                }
            }
        }
    }
}
