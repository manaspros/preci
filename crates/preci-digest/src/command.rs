//! The `preci` commands suggested to people and agents. Every one must work when it is pasted
//! into bash or PowerShell as printed, whatever the check or test is called.

use preci_core::report::InputChanges;

/// `word` as one shell argument. `None` when no quoting means the same in every shell: then
/// suggest a command that does not need it.
pub fn quote(word: &str) -> Option<String> {
    let plain = |c: char| c.is_alphanumeric() || "_-./:+›".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        return Some(word.to_string());
    }
    if word.chars().any(char::is_control) {
        return None;
    }
    if !word.contains('\'') {
        return Some(format!("'{word}'"));
    }
    (!word.contains(['"', '$', '`', '\\', '!'])).then(|| format!("\"{word}\""))
}

/// `preci log <run> <check> [--lines a-b]`.
pub fn log(run: &str, check: &str, lines: Option<(u64, u64)>) -> String {
    let Some(name) = quote(check) else {
        return digest(run);
    };
    let lines = lines.map_or_else(String::new, |(a, b)| format!(" --lines {a}-{b}"));
    if check.starts_with('-') {
        return format!("preci log{lines} {run} -- {name}");
    }
    format!("preci log {run} {name}{lines}")
}

/// Runs the checks again. `clean`: on a clean copy, as in [`preci_core::report::RunReport::clean`].
pub fn again(clean: bool) -> &'static str {
    match clean {
        true => "preci run --clean",
        false => "preci run",
    }
}

/// Runs one check again.
pub fn rerun(check: &str) -> String {
    rerun_in(false, check)
}

/// [`rerun`], and `clean` as in [`again`].
pub fn rerun_in(clean: bool, check: &str) -> String {
    let again = again(clean);
    match quote(check) {
        // `--only` takes a list split at commas.
        Some(name) if !check.contains(',') => {
            let sep = if check.starts_with('-') { "=" } else { " " };
            format!("{again} --only{sep}{name}")
        }
        _ => again.to_string(),
    }
}

/// Repairs what `check` found.
pub fn fix(check: &str) -> String {
    match quote(check) {
        Some(name) if check.starts_with('-') => format!("preci fix -- {name}"),
        Some(name) => format!("preci fix {name}"),
        None => "preci fix".to_string(),
    }
}

/// Leaves `check` to hosted CI.
pub fn ci_only(check: &str) -> String {
    match quote(check) {
        Some(name) if check.starts_with('-') => format!("preci ci-only -- {name}"),
        Some(name) => format!("preci ci-only {name}"),
        None => "preci ci-only --help".to_string(),
    }
}

pub fn explain(run: &str) -> String {
    format!("preci explain {run}")
}

pub fn digest(run: &str) -> String {
    format!("preci digest {run}")
}

/// Longest [`make_executable`], so that a digest stays short.
const MAX_CHMOD_CHARS: usize = 200;

/// Records in git that `files` may be run, on every system. `None` when it would be too long, or
/// can't be written for every shell.
pub fn make_executable(files: &[String]) -> Option<String> {
    let names: Option<Vec<String>> = files.iter().map(|f| quote(f)).collect();
    // A name can start with a dash.
    let sep = match files.iter().any(|f| f.starts_with('-')) {
        true => " --",
        false => "",
    };
    let command = format!("git add --chmod=+x{sep} {}", names?.join(" "));
    (!files.is_empty() && command.chars().count() <= MAX_CHMOD_CHARS).then_some(command)
}

/// What to do after a run during which the code changed. `clean` as in [`again`].
pub fn after_changes(changes: &InputChanges, clean: bool) -> String {
    let files = &changes.tracked;
    let fix = (changes.head.is_none() && changes.only_executable(files))
        .then(|| make_executable(files))
        .flatten();
    fix.unwrap_or_else(|| again(clean).to_string())
}

/// Words for `preci search "<words>"`: what a shell would expand becomes a space, and leading
/// dashes go, which would read as an option. Can be empty.
pub(crate) fn search_words(text: &str) -> String {
    let safe = text.replace(['"', '$', '`', '\\', '!'], " ");
    let words: Vec<&str> = safe.split_whitespace().collect();
    words.join(" ").trim_start_matches(['-', ' ']).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_names_stay_plain_and_odd_ones_are_quoted() {
        assert_eq!(quote("test:unit").as_deref(), Some("test:unit"));
        assert_eq!(quote("a b").as_deref(), Some("'a b'"));
        assert_eq!(quote("it's").as_deref(), Some("\"it's\""));
        assert_eq!(quote("").as_deref(), Some("''"));
        assert_eq!(quote("it's $x"), None);
        assert_eq!(quote("a\nb"), None);
    }

    #[test]
    fn commands() {
        assert_eq!(log("r_1", "t", Some((1, 2))), "preci log r_1 t --lines 1-2");
        assert_eq!(log("r_1", "-t", None), "preci log r_1 -- -t");
        assert_eq!(log("r_1", "it's $x", None), "preci digest r_1");
        assert_eq!(rerun("a b"), "preci run --only 'a b'");
        assert_eq!(rerun("a,b"), "preci run");
        assert_eq!(rerun_in(true, "a b"), "preci run --clean --only 'a b'");
        assert_eq!(rerun_in(true, "a,b"), "preci run --clean");
        let files = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(
            make_executable(&files(&["a.js", "b c"])).as_deref(),
            Some("git add --chmod=+x a.js 'b c'")
        );
        assert_eq!(
            make_executable(&files(&["-a"])).as_deref(),
            Some("git add --chmod=+x -- -a")
        );
        assert_eq!(make_executable(&files(&[&"a".repeat(300)])), None);
        assert_eq!(make_executable(&[]), None);
    }
}
