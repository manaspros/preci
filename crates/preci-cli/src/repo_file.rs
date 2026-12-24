//! Small edits of a `.preci.yml` that leave the rest of the file as a person wrote it.

use preci_core::config::{Config, parse_config};

/// `text` with `shared: <name>`, in place of the one it has or after `version`.
pub(crate) fn with_shared(text: &str, name: &str) -> String {
    let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let line = format!("shared: {name}{end}");
    let text = without(text, None, "shared");
    let at = text
        .split_inclusive('\n')
        .scan(0, |at, l| {
            *at += l.len();
            Some((*at, l))
        })
        .find(|(_, l)| l.starts_with("version:"))
        .map(|(at, _)| at);
    match at {
        Some(at) if text[..at].ends_with('\n') => format!("{}{line}{}", &text[..at], &text[at..]),
        Some(_) => format!("{text}{end}{line}"),
        None => format!("{line}{text}"),
    }
}

/// `text` without the entry `key`, at the top level or right below the entry `within`. An entry
/// ends where the next one starts, and comments above it stay.
pub(crate) fn without(text: &str, within: Option<&str>, key: &str) -> String {
    let depth = |line: &str| line.len() - line.trim_start_matches(' ').len();
    let is = |line: &str, key: &str| {
        let line = line.trim_start_matches(' ');
        let quoted = [
            format!("{key}:"),
            format!("\"{key}\":"),
            format!("'{key}':"),
        ];
        quoted.iter().any(|start| line.starts_with(start.as_str()))
    };
    let mut kept = String::new();
    // The depth of the entry that is left out now, and whether we are in `within`.
    let mut skipping: Option<usize> = None;
    let mut inside = within.is_none();
    let mut child: Option<usize> = within.is_none().then_some(0);
    // Blank lines and comments belong to what comes after them.
    let mut waiting = String::new();
    for line in text.split_inclusive('\n') {
        let bare = line.trim();
        if bare.is_empty() || bare.starts_with('#') {
            waiting.push_str(line);
            continue;
        }
        let at = depth(line);
        // A list may start at the depth of its key.
        if skipping.is_some_and(|d| at > d || (at == d && bare.starts_with('-'))) {
            waiting.clear();
            continue;
        }
        skipping = None;
        if let Some(within) = within {
            if at == 0 {
                inside = is(line, within);
                child = None;
            } else if inside {
                child.get_or_insert(at);
            }
        }
        if inside && child == Some(at) && is(line, key) {
            skipping = Some(at);
            kept.push_str(&std::mem::take(&mut waiting));
            continue;
        }
        kept.push_str(&std::mem::take(&mut waiting));
        kept.push_str(line);
    }
    kept + &waiting
}

/// `text` with `entries` at the end of the top-level entry `key`. They are indented by two spaces, and
/// get the indent that the others have. Comments below the last entry stay below the new ones.
pub(crate) fn with_entries(text: &str, key: &str, entries: &str) -> String {
    let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let head = format!("{key}:");
    let bare = |line: &str| line.trim().is_empty() || line.trim_start().starts_with('#');
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let start = lines.iter().position(|line| line.starts_with(&head));
    let depth = |line: &str| line.len() - line.trim_start_matches(' ').len();
    let below = start.map_or(0, |at| at + 1);
    let inside = lines[below..]
        .iter()
        .take_while(|line| start.is_some() && (bare(line) || depth(line) > 0));
    let last = inside
        .enumerate()
        .filter(|(_, line)| !bare(line))
        .last()
        .map(|(n, _)| below + n + 1);
    let first = lines[below..].iter().find(|line| !bare(line));
    let indent = match last.and(first) {
        Some(line) => depth(line),
        None => 2,
    };
    let added: String = entries
        .lines()
        .map(|line| {
            let rest = line.strip_prefix("  ").unwrap_or(line);
            format!("{}{rest}{end}", " ".repeat(indent))
        })
        .collect();
    let mut out = String::new();
    match (start, last) {
        (_, Some(last)) => {
            out.push_str(&lines[..last].concat());
            if !out.ends_with('\n') {
                out.push_str(end);
            }
            out.push_str(&added);
            out.push_str(&lines[last..].concat());
        }
        // `checks:` or `checks: {}` without an entry.
        (Some(at), None) => {
            out.push_str(&lines[..at].concat());
            out.push_str(&format!("{head}{end}{added}"));
            out.push_str(&lines[at + 1..].concat());
        }
        (None, None) => {
            out.push_str(text);
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(end);
            }
            out.push_str(&format!("{head}{end}{added}"));
        }
    }
    out
}

/// Whether `text` says nothing but its version. A comment is something that a person wrote.
pub(crate) fn says_nothing(text: &str) -> bool {
    let mut lines = text.lines().map(str::trim);
    lines.all(|l| l.is_empty() || l == "version: 1")
}

/// `new`, if it reads as `old` after `change`. A file that is laid out in an unusual way is for a
/// person to edit.
pub(crate) fn checked(old: &str, new: String, change: impl FnOnce(&mut Config)) -> Option<String> {
    let mut wanted = parse_config(old).ok()?;
    change(&mut wanted);
    (parse_config(&new).ok()? == wanted).then_some(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "# Ours\nversion: 1\nchecks:\n  # Quick\n  lint:\n    run: [a]\n\n  # Slow\n  score: { run: [b] }\n  test:\n    run:\n    - c\norg:\n  server: x\n  bundle_keys:\n  - k\nmode: warn\n";

    #[test]
    fn the_key_goes_after_the_version_and_is_replaced() {
        let one = with_shared(FILE, "acme/ci");
        assert!(one.starts_with("# Ours\nversion: 1\nshared: acme/ci\nchecks:\n"));
        let two = with_shared(&one, "acme/other");
        assert_eq!(two, one.replace("acme/ci", "acme/other"));
        assert_eq!(without(&one, None, "shared"), FILE);
        assert_eq!(
            with_shared("version: 1", "a/b"),
            "version: 1\nshared: a/b\n"
        );
        assert_eq!(
            with_shared("mode: warn\n", "a/b"),
            "shared: a/b\nmode: warn\n"
        );
        assert_eq!(
            with_shared("version: 1\r\nmode: warn\r\n", "a/b"),
            "version: 1\r\nshared: a/b\r\nmode: warn\r\n"
        );
    }

    #[test]
    fn an_entry_goes_with_all_that_is_below_it() {
        let gone = |within, key| without(FILE, within, key);
        assert_eq!(
            gone(None, "org"),
            FILE.replace("org:\n  server: x\n  bundle_keys:\n  - k\n", "")
        );
        assert_eq!(
            gone(Some("checks"), "score"),
            FILE.replace("  score: { run: [b] }\n", "")
        );
        assert_eq!(
            gone(Some("checks"), "test"),
            FILE.replace("  test:\n    run:\n    - c\n", "")
        );
        // Only right below, and only whole names.
        for (within, key) in [
            (None, "lint"),
            (Some("checks"), "run"),
            (Some("checks"), "tes"),
        ] {
            assert_eq!(gone(within, key), FILE);
        }
    }

    #[test]
    fn entries_go_below_the_last_one_with_its_indent() {
        let new = "  new:\n    run: [n]\n";
        assert_eq!(
            with_entries(FILE, "checks", new),
            FILE.replace("    - c\n", "    - c\n  new:\n    run: [n]\n")
        );
        assert_eq!(
            with_entries(
                "checks:\n    a:\n        run: [a]\n\n# Later\nmode: warn",
                "checks",
                new
            ),
            "checks:\n    a:\n        run: [a]\n    new:\n      run: [n]\n\n# Later\nmode: warn"
        );
        assert_eq!(
            with_entries("version: 1\r\nchecks: {}\r\nmode: warn\r\n", "checks", new),
            "version: 1\r\nchecks:\r\n  new:\r\n    run: [n]\r\nmode: warn\r\n"
        );
        assert_eq!(
            with_entries("version: 1", "checks", new),
            "version: 1\nchecks:\n  new:\n    run: [n]\n"
        );
    }

    #[test]
    fn a_file_with_nothing_in_it_is_known() {
        assert!(says_nothing("version: 1\n\n"));
        // preci writes no comment, so this one is the user's.
        assert!(!says_nothing("# x\nversion: 1\n\n"));
        assert!(!says_nothing("version: 1 # x\n"));
        assert!(!says_nothing(FILE));
    }
}
