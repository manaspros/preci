//! JUnit XML, as written by vitest, jest-junit, pytest, gotestsum, surefire and friends.

use std::sync::LazyLock;

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use regex::Regex;

use super::{Cx, Report, TestRun, pytest, to_u32, uncoded};

/// `path/to/file.ext:LINE` anywhere in a failure body (stack frames, pytest's location line).
static LOCATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"((?:[A-Za-z]:)?[^\s:()'\x22<>|]+\.(?:tsx?|jsx?|mjs|cjs|mts|cts|py|go|rs|java|kt|scala|rb|cs|php|swift|c|cc|cpp|h)):(\d+)",
    )
    .expect("valid regex")
});

static PATH_LIKE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[/\\]|\.(?:tsx?|jsx?|mjs|cjs|mts|cts|py|go|rs|java|kt|rb|cs|php)$")
        .expect("valid regex")
});

#[derive(Default)]
struct Case {
    classname: String,
    name: String,
    file: Option<String>,
    line: Option<u32>,
    /// Skipped, disabled or left out.
    skipped: bool,
    /// `(message attribute, body text)` of the first `<failure>` or `<error>`.
    failure: Option<(String, String)>,
}

/// Parse a JUnit document.
///
/// If the XML is cut off or malformed part-way (a killed test process leaves a truncated file),
/// the failures from test cases that were completely read are kept rather than discarded; only
/// the case being read at the break is lost. A document with no `testsuite`/`testcase` element at
/// all is not JUnit and yields `None`.
pub(super) fn parse(cx: &Cx, body: &[u8]) -> Option<Report> {
    let text = std::str::from_utf8(body).ok()?;
    let mut reader = Reader::from_str(text);
    let mut failures = Vec::new();
    let mut tests_run: u32 = 0;
    let mut tests = Vec::new();
    let mut saw_root = false;

    let mut case: Option<Case> = None;
    // Inside <failure>/<error>: (message attribute, accumulated body).
    let mut fail: Option<(String, String)> = None;

    // A read error (truncated or garbled XML) ends parsing but keeps what was parsed so far.
    while let Ok(event) = reader.read_event() {
        match event {
            Event::Eof => break,
            Event::Start(e) => {
                let name = e.name();
                let tag = name.as_ref();
                match tag {
                    "testsuites" | "testsuite" => saw_root = true,
                    "testcase" => {
                        saw_root = true;
                        case = Some(read_case(&e));
                    }
                    "failure" | "error" if case.is_some() && fail.is_none() => {
                        fail = Some((attr(&e, "message").unwrap_or_default(), String::new()));
                    }
                    "skipped" => {
                        if let Some(c) = case.as_mut() {
                            c.skipped = true;
                        }
                    }
                    _ => {}
                }
            }
            Event::Empty(e) => {
                let name = e.name();
                let tag = name.as_ref();
                match tag {
                    "testsuites" | "testsuite" => saw_root = true,
                    "testcase" => {
                        saw_root = true;
                        let c = read_case(&e);
                        if !c.skipped {
                            tests_run += 1;
                            tests.push(test_run(cx, &c, None));
                        }
                    }
                    "failure" | "error" => {
                        if let Some(c) = case.as_mut()
                            && c.failure.is_none()
                        {
                            c.failure =
                                Some((attr(&e, "message").unwrap_or_default(), String::new()));
                        }
                    }
                    "skipped" => {
                        if let Some(c) = case.as_mut() {
                            c.skipped = true;
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(t) => {
                if let Some((_, b)) = fail.as_mut() {
                    b.push_str(&t.xml10_content());
                }
            }
            Event::CData(t) => {
                if let Some((_, b)) = fail.as_mut() {
                    b.push_str(&t.into_inner());
                }
            }
            Event::GeneralRef(r) => {
                if let Some((_, b)) = fail.as_mut() {
                    let _ = push_entity(b, &r);
                }
            }
            Event::End(e) => {
                let name = e.name();
                match name.as_ref() {
                    "failure" | "error" => {
                        if let (Some(f), Some(c)) = (fail.take(), case.as_mut())
                            && c.failure.is_none()
                        {
                            c.failure = Some(f);
                        }
                    }
                    "testcase" => {
                        if let Some(c) = case.take() {
                            let failure = build_failure(cx, &c);
                            if !c.skipped {
                                tests_run += 1;
                                let id = failure.as_ref().and_then(|f| f.test_id.clone());
                                tests.push(test_run(cx, &c, id));
                            }
                            failures.extend(failure);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    // An empty or unrelated document is not a JUnit report.
    saw_root.then_some(Report {
        failures,
        tests_run: Some(tests_run),
        tests,
        ..Report::default()
    })
}

/// Append the text an entity or character reference stands for.
fn push_entity(out: &mut String, r: &quick_xml::events::BytesRef<'_>) -> Option<()> {
    if let Some(ch) = r.resolve_char_ref().ok()? {
        out.push(ch);
        return Some(());
    }
    match &*r.xml10_content() {
        "lt" => out.push('<'),
        "gt" => out.push('>'),
        "amp" => out.push('&'),
        "quot" => out.push('"'),
        "apos" => out.push('\''),
        // An entity we do not know how to expand: keep it visible rather than dropping it.
        other => {
            out.push('&');
            out.push_str(other);
            out.push(';');
        }
    }
    Some(())
}

fn attr(e: &BytesStart<'_>, key: &str) -> Option<String> {
    let a = e.try_get_attribute(key).ok()??;
    Some(
        a.normalized_value(XmlVersion::Implicit1_0)
            .ok()?
            .into_owned(),
    )
}

fn read_case(e: &BytesStart<'_>) -> Case {
    Case {
        classname: uncoded(&attr(e, "classname").unwrap_or_default()).into_owned(),
        name: uncoded(&attr(e, "name").unwrap_or_default()).into_owned(),
        file: attr(e, "file")
            .map(|f| uncoded(&f).into_owned())
            .filter(|f| !f.is_empty()),
        line: attr(e, "line").and_then(|l| l.parse().ok()),
        // googletest lists a test that it left out like one that passed.
        skipped: ["status", "result"].iter().any(|key| {
            let said = attr(e, key).unwrap_or_default().to_ascii_lowercase();
            matches!(
                said.as_str(),
                "notrun" | "suppressed" | "skipped" | "disabled"
            )
        }),
        failure: None,
    }
}

fn test_run(cx: &Cx, c: &Case, failed: Option<String>) -> TestRun {
    // vitest has the file for a class.
    let class = Some(&c.classname).filter(|name| PATH_LIKE.is_match(name));
    TestRun {
        suite: match class {
            Some(_) => String::new(),
            None => c.classname.clone(),
        },
        name: c.name.clone(),
        file: c.file.as_ref().or(class).map(|f| cx.path(f)),
        failed,
        same: false,
    }
}

fn build_failure(cx: &Cx, c: &Case) -> Option<preci_core::report::Failure> {
    let (message_attr, body) = c.failure.as_ref()?;
    // A stack has colour codes in front of its files.
    let body = &*uncoded(body);

    // File and line: explicit attributes win, then the first `file:line` in the body, then a
    // path-like classname (vitest puts the file there).
    let not_loaded = message_attr == "collection failure";
    let lines: Vec<&str> = body.lines().collect();
    let own = (not_loaded.then(|| pytest::own_place(cx, &lines)))
        .flatten()
        .map(|(file, line)| (file, Some(line)));
    let located = LOCATION
        .captures_iter(body)
        .find(|m| !m[1].contains("node_modules"))
        .map(|m| (cx.path(&m[1]), m[2].parse::<u64>().ok().and_then(to_u32)));
    let located = own.or(located);
    let (file, line) = match (&c.file, located) {
        (Some(f), loc) => (
            Some(cx.path(f)),
            c.line.or_else(|| loc.as_ref().and_then(|(_, l)| *l)),
        ),
        (None, Some((f, l))) => (Some(f), c.line.or(l)),
        (None, None) if PATH_LIKE.is_match(&c.classname) => (Some(cx.path(&c.classname)), c.line),
        (None, None) => (None, c.line),
    };

    let name = c.name.replace(" > ", " › ");
    let test_id = if c.classname.is_empty() || PATH_LIKE.is_match(&c.classname) {
        name
    } else if let Some(id) = pytest_id(file.as_deref(), &c.classname, &name) {
        id
    } else {
        format!("{}.{}", c.classname, name)
    };

    // pytest writes only this for a file that it can't load. The error is in its `E ` lines.
    let explained = pytest::explained(&lines).filter(|_| not_loaded);
    let message_attr = explained.unwrap_or(message_attr);

    let has_message = !message_attr.trim().is_empty();
    let (raw_message, extra) = if has_message {
        (message_attr, Some(body))
    } else {
        (body, None)
    };
    Some(cx.failure(
        Some(test_id),
        file,
        line,
        raw_message,
        extra.filter(|b| !b.trim().is_empty()),
        None,
    ))
}

/// pytest names the module in `classname` (`tests.test_text` or `tests.test_text.TestSlug`).
/// When that matches the file the failure was located in, use pytest's own node id.
fn pytest_id(file: Option<&str>, classname: &str, name: &str) -> Option<String> {
    let file = file?;
    let module = file.strip_suffix(".py")?.replace('/', ".");
    let rest = classname.strip_prefix(&module)?;
    let class_path = match rest {
        "" => String::new(),
        r => format!("{}::", r.strip_prefix('.')?.replace('.', "::")),
    };
    Some(format!("{file}::{class_path}{name}"))
}
