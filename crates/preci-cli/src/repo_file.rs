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

/// `text` with the check `name`, whose lines are `block`, as the first one below `checks:` and in
/// place of an entry with that name.
pub(crate) fn with_check(text: &str, name: &str, block: &str) -> String {
    let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let block = block.replace('\n', end);
    let mut out = String::new();
    let mut there = false;
    for line in without(text, Some("checks"), name).split_inclusive('\n') {
        out.push_str(line);
        if !there && line.trim_end() == "checks:" && line.ends_with('\n') {
            out.push_str(&block);
            there = true;
        }
    }
    if !there {
        if !out.ends_with('\n') {
            out.push_str(end);
        }
        out.push_str(&format!("checks:{end}{block}"));
    }
    out
}

fn depth(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Whether an entry with this key starts in the line. The key may be in quotes.
fn is(line: &str, key: &str) -> bool {
    let line = line.trim_start_matches(' ');
    let quoted = [key.to_string(), format!("\"{key}\""), format!("'{key}'")];
    quoted.iter().any(|key| {
        let rest = line.strip_prefix(key.as_str());
        rest.is_some_and(|rest| rest.trim_start().starts_with(':'))
    })
}

/// `text` without the line `field` of the check `name`. All other lines stay, with their comments.
pub(crate) fn without_field(text: &str, name: &str, field: &str) -> String {
    let mut out = String::new();
    // The depths of the names of the checks, of the entry and of its fields.
    let (mut inside, mut child, mut entry, mut fields) = (false, None, false, None);
    for line in text.split_inclusive('\n') {
        let bare = line.trim();
        if !bare.is_empty() && !bare.starts_with('#') {
            let at = depth(line);
            if at == 0 {
                (inside, child, entry) = (is(line, "checks"), None, false);
            } else if inside && at <= *child.get_or_insert(at) {
                (entry, fields) = (is(line, name), None);
            } else if entry && at == *fields.get_or_insert(at) && is(line, field) {
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

/// `text` without the entry `key`, at the top level or right below the entry `within`. An entry
/// ends where the next one starts, and comments above it stay.
pub(crate) fn without(text: &str, within: Option<&str>, key: &str) -> String {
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

/// `text` with `value` as the field `field` of the entry `name` below `within`, or without that field.
/// `value` is a YAML flow value. All else stays, comments too. `None` for a layout that this can't
/// edit, or when there is no such entry. A new field goes below `run`.
pub(crate) fn with_field(
    text: &str,
    within: &str,
    name: &str,
    field: &str,
    value: Option<&str>,
) -> Option<String> {
    let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let depth = |line: &str| line.len() - line.trim_start_matches(' ').len();
    let bare = |line: &str| line.trim().is_empty() || line.trim_start().starts_with('#');
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let top = lines
        .iter()
        .position(|line| line.starts_with(&format!("{within}:")))?;
    // From the first line of the entry to the one before the next entry.
    let inside = |from: usize, above: usize| {
        let rest = lines[from..].iter();
        rest.take_while(|line| bare(line) || depth(line) > above)
            .count()
            + from
    };
    let last = inside(top + 1, 0);
    let first = (top + 1..last).find(|n| !bare(lines[*n]))?;
    let at = depth(lines[first]);
    let entry = (first..last).find(|n| {
        !bare(lines[*n]) && depth(lines[*n]) == at && after_key(lines[*n], name).is_some()
    })?;
    let start: usize = lines[..entry].iter().map(|line| line.len()).sum();
    let rest = after_key(lines[entry], name)?;
    let opens = start + lines[entry].len() - rest.trim_start().len();
    if rest.trim_start().starts_with('{') {
        return in_braces(text, opens, field, value);
    }
    if !rest.trim().is_empty() && !rest.trim_start().starts_with('#') {
        return None;
    }
    let last = inside(entry + 1, at);
    let below = depth(lines[(entry + 1..last).find(|n| !bare(lines[*n]))?]);
    // The lines of a field: its value can go on below it, and a list at the same depth.
    let span = |field: &str| {
        let is = |n: &usize| {
            !bare(lines[*n]) && depth(lines[*n]) == below && after_key(lines[*n], field).is_some()
        };
        let from = (entry + 1..last).find(is)?;
        let goes_on = |line: &str| {
            depth(line) > below || (depth(line) == below && line.trim_start().starts_with("- "))
        };
        let literal = after_key(lines[from], field)?
            .trim_start()
            .starts_with(['|', '>']);
        let mut to = from + 1;
        for (n, line) in lines.iter().enumerate().take(last).skip(from + 1) {
            let empty = line.trim().is_empty();
            // In a literal text, `#` starts no comment.
            let comment = !literal && line.trim_start().starts_with('#');
            if empty || comment {
                continue;
            }
            if !goes_on(line) {
                break;
            }
            to = n + 1;
        }
        Some((from, to, literal))
    };
    let indent = " ".repeat(below);
    let (from, to, line) = match (span(field), value) {
        (Some((from, to, literal)), Some(value)) => {
            let old = after_key(lines[from], field)?;
            let comment = match literal {
                true => None,
                false => comment_in(old),
            };
            let comment = comment.map_or(String::new(), |c| format!(" {}", c.trim_end()));
            (from, to, format!("{indent}{field}: {value}{comment}{end}"))
        }
        (Some((from, to, _)), None) => (from, to, String::new()),
        (None, Some(value)) => {
            let (_, to, _) = span("run")?;
            (to, to, format!("{indent}{field}: {value}{end}"))
        }
        (None, None) => return Some(text.to_string()),
    };
    let mut before = lines[..from].concat();
    if !line.is_empty() && !before.ends_with('\n') {
        before.push_str(end);
    }
    Some(before + &line + &lines[to..].concat())
}

/// What follows `key:` in a line that starts with it.
fn after_key<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let line = line.trim_start_matches(' ');
    let keys = [
        format!("{key}:"),
        format!("\"{key}\":"),
        format!("'{key}':"),
    ];
    let rest = keys
        .iter()
        .find_map(|key| line.strip_prefix(key.as_str()))?;
    rest.starts_with([' ', '\r', '\n', '{', '[', '"', '\''])
        .then_some(rest)
        .or(rest.is_empty().then_some(rest))
}

/// The places in `text` from `start` on that are in no quotes, with their depth in brackets.
fn unquoted(text: &str, start: usize) -> impl Iterator<Item = (usize, char, usize)> {
    let (mut quote, mut escaped, mut depth, mut last) = (None, false, 0_usize, ' ');
    let mut comment = false;
    text[start..].char_indices().filter_map(move |(at, c)| {
        let before = std::mem::replace(&mut last, c);
        if comment {
            comment = c != '\n';
            return None;
        }
        if let Some(open) = quote {
            match c {
                _ if escaped => escaped = false,
                '\\' if open == '"' => escaped = true,
                _ if c == open => quote = None,
                _ => {}
            }
            return None;
        }
        // A quote within a word is a letter like any other.
        if matches!(c, '"' | '\'') && matches!(before, ' ' | '[' | '{' | ',' | ':' | '\n') {
            quote = Some(c);
            return None;
        }
        if c == '#' && before.is_whitespace() {
            comment = true;
        }
        match c {
            '{' | '[' => depth += 1,
            '}' | ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        Some((start + at, c, depth))
    })
}

fn comment_in(value: &str) -> Option<&str> {
    // The line starts after `key:`, so there is a space before a comment.
    let at =
        unquoted(value, 0).find(|(at, c, _)| *c == '#' && value[..*at].ends_with([' ', '\t']))?;
    Some(&value[at.0..])
}

/// [`with_field`] for an entry written as `{ run: ..., timeout: 5m }`. `opens` is where it starts.
fn in_braces(text: &str, opens: usize, field: &str, value: Option<&str>) -> Option<String> {
    let mut starts = vec![opens + 1];
    let mut closes = None;
    for (at, c, depth) in unquoted(text, opens) {
        if c == ',' && depth == 1 {
            starts.push(at + 1);
        } else if c == '}' && depth == 0 {
            closes = Some(at);
            break;
        }
    }
    let closes = closes?;
    // Each part from after its comma to the next one.
    let ends = starts[1..].iter().map(|at| at - 1).chain([closes]);
    let parts: Vec<(usize, usize)> = starts.iter().copied().zip(ends).collect();
    let find = |field: &str| {
        parts.iter().position(|(from, to)| {
            let part = text[*from..*to].trim_start();
            after_key(part, field).is_some()
        })
    };
    let (from, to, new) = match (find(field), value) {
        (Some(n), Some(value)) => {
            let (from, to) = parts[n];
            let part = &text[from..to];
            let lead = part.len() - part.trim_start().len();
            let tail = part.trim_end().len();
            (from + lead, from + tail, format!("{field}: {value}"))
        }
        // With the comma before it, or the one after it.
        (Some(0), None) => (
            parts[0].0,
            parts.get(1).map_or(closes, |next| next.0),
            String::new(),
        ),
        (Some(n), None) => (parts[n].0 - 1, parts[n].1, String::new()),
        (None, Some(value)) => {
            let (from, to) = parts[find("run")?];
            let at = from + text[from..to].trim_end().len();
            (at, at, format!(", {field}: {value}"))
        }
        (None, None) => return Some(text.to_string()),
    };
    Some(format!("{}{new}{}", &text[..from], &text[to..]))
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
    fn one_field_changes_and_all_else_stays() {
        let set = |text: &str, field: &str, value: Option<&str>| {
            with_field(text, "checks", "a/b", field, value)
        };
        // Each: before, and with another command.
        for (before, after) in [
            (
                "checks:\n  # Why\n  \"a/b\":\n    run: \"x # y\" # fast\n    timeout: 5m # slow\n\n  # Next\n  c: { run: [c] }\n",
                "checks:\n  # Why\n  \"a/b\":\n    run: [n] # fast\n    timeout: 5m # slow\n\n  # Next\n  c: { run: [c] }\n",
            ),
            (
                "checks:\n  a/b:\n    paths: [x]\n    run: |\n      one\n      # two\n\n      three\n    # Below\n    required: false\n",
                "checks:\n  a/b:\n    paths: [x]\n    run: [n]\n    # Below\n    required: false\n",
            ),
            (
                "checks:\n  a/b:\n    run:\n    - x\n    - y\n  c:\n    run: [c]\n",
                "checks:\n  a/b:\n    run: [n]\n  c:\n    run: [c]\n",
            ),
            (
                "checks:\r\n  'a/b': { timeout: 5m, run: [x, \"}, run: y\"], paths: [p] } # flow\r\nmode: warn\r\n",
                "checks:\r\n  'a/b': { timeout: 5m, run: [n], paths: [p] } # flow\r\nmode: warn\r\n",
            ),
            (
                "checks:\n  a/b: { run: don't }\n",
                "checks:\n  a/b: { run: [n] }\n",
            ),
            (
                "checks:\n  a/b:\n    run: x",
                "checks:\n  a/b:\n    run: [n]\n",
            ),
        ] {
            assert_eq!(set(before, "run", Some("[n]")).unwrap(), after);
        }
        let block = "checks:\n  a/b:\n    run: x\n    timeout: 5m\n";
        let more = "checks:\n  a/b:\n    run: x\n    cwd: web\n    timeout: 5m\n";
        assert_eq!(set(block, "cwd", Some("web")).unwrap(), more);
        assert_eq!(set(more, "cwd", None).unwrap(), block);
        assert_eq!(set(block, "cwd", None).unwrap(), block);
        let flow = "checks: \n  a/b: { run: [x], timeout: 5m }\n";
        let more = "checks: \n  a/b: { run: [x], cwd: web, timeout: 5m }\n";
        assert_eq!(set(flow, "cwd", Some("web")).unwrap(), more);
        assert_eq!(set(more, "cwd", None).unwrap(), flow);
        for odd in [
            "checks: { a/b: { run: x } }\n",
            "checks:\n  a/b: *other\n",
            "mode: warn\n",
        ] {
            assert_eq!(set(odd, "run", Some("[n]")), None, "{odd}");
        }
    }

    #[test]
    fn a_check_is_added_and_the_rest_stays() {
        let block = "  unit:\n    run: [u]\n";
        let more = with_check(FILE, "unit", block);
        assert_eq!(
            more,
            FILE.replace("checks:\n", &format!("checks:\n{block}"))
        );
        let other = with_check(FILE, "score", "  score:\n    run: [s]\n");
        assert!(!other.contains("run: [b]") && other.contains("run: [s]"));
        assert!(other.contains("  # Quick\n  lint:"), "{other}");
        assert_eq!(
            with_check("version: 1", "unit", block),
            format!("version: 1\nchecks:\n{block}")
        );
        let windows = with_check("version: 1\r\nchecks:\r\n", "unit", block);
        assert!(!windows.replace("\r\n", "").contains('\n'), "{windows:?}");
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
