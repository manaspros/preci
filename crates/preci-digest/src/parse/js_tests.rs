//! What vitest and jest print themselves: ` FAIL  a.test.js > suite > test` and `● suite › test`,
//! each with the message, the diff and the code under it.

use std::collections::HashSet;
use std::sync::LazyLock;

use preci_core::report::Failure;
use regex::{Captures, Regex};

use super::text::{block, wrap_up};
use super::thrown::not_parsed;
use super::{Cx, Report, TestRun};
use crate::facts::own_frame;

/// vitest: ` FAIL  a.test.js > suite > test`. With projects, their name stands between bars, or
/// with colours three spaces behind the word. A file that doesn't load has its name twice, the
/// second time in brackets.
static VITEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*FAIL(?:\s{3}\S.*?\s{2}|\s+(?:\|[^|]+\|\s+)?)(\S.*?\.\w+)(?: > (.+)| \[ .+ \])$",
    )
    .expect("valid regex")
});
static JEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^  ● (.+)$").expect("valid regex"));
/// The header over the results of a test file, as jest's `getResultHeader` writes it: the word,
/// the project if it has a name, the path, and how long it took or how much memory. With colours the
/// word is ` FAIL ` and the project ` name `, so that more spaces stand between them.
static HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( ?)(?:FAIL|PASS)( +)(\S.*?)\s*$").expect("valid regex"));
static TOOK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r" \((?:[\d.]+ ?[a-zµμ]+(?:, \d+ MB heap size)?|\d+ MB heap size)\)$")
        .expect("valid regex")
});
/// For so many headers the disk is asked which way to read them is a file.
const MAX_LOOKS: usize = 100;

/// The path in a header, when it can be read for certain. `said` are the spaces after the word and
/// what follows them.
fn path_of<'a>(cx: &Cx, line: &'a str, looks: &mut usize) -> Option<&'a str> {
    let c = HEADER.captures(line)?;
    let tail = c.get(3)?.as_str();
    let tail = TOOK.find(tail).map_or(tail, |m| &tail[..m.start()]);
    let coloured = !c[1].is_empty() && c[2].len() >= 2;
    let path = if coloured && c[2].len() > 2 {
        // ` FAIL   project  path`
        tail.split_once("  ")?.1.trim_start()
    } else if coloured || !tail.contains(' ') {
        tail
    } else {
        // `FAIL project path` and `FAIL path with spaces` look the same.
        if *looks >= MAX_LOOKS {
            return None;
        }
        *looks += 1;
        let root = cx.root()?;
        let ways = [0]
            .into_iter()
            .chain(tail.match_indices(' ').map(|(at, _)| at + 1));
        let mut there = ways
            .map(|at| &tail[at..])
            .filter(|p| root.join(p).is_file());
        let path = there.next()?;
        if there.next().is_some() {
            return None;
        }
        path
    };
    let named = path.rsplit(['/', '\\']).next().unwrap_or(path);
    named.contains('.').then_some(path)
}

fn is_header(line: &str) -> bool {
    // No test is a `.json` file: `PASS config.json` is what a test printed.
    let test = !line.trim_end().ends_with(".json");
    (has_word(line, "FAIL") || has_word(line, "PASS")) && test && HEADER.is_match(line)
}

/// `Tests:  3 failed, 40 passed, 43 total` and `Tests  3 failed | 40 passed (43)`.
static TESTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*Tests:?\s+\d").expect("valid regex"));
static COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d+) (?:failed|passed)").expect("valid regex"));

/// vitest with `--reporter=verbose`: ` ✓ test/a.test.js > shop > adds 4ms`.
static VITEST_PASSED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ *[✓√] (?:\|[^|]+\| )?(\S+\.\w+) > (.+?)(?: \d+ms)?$").expect("valid regex")
});
/// jest with `--verbose`, below the file: the suites by their depth, then `✓ adds (5 ms)`.
static JEST_PASSED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( +)[✓√] (.+?)(?: \(\d+ ms\))?$").expect("valid regex"));
static JEST_OTHER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ +[✕×○✎] ").expect("valid regex"));
static JEST_SUITE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^((?: {2})+)(\S.*)$").expect("valid regex"));

/// The tests that passed, by name and file.
fn passed(cx: &Cx, lines: &[&str]) -> Vec<TestRun> {
    let mut tests = Vec::new();
    let mut file: Option<String> = None;
    let mut suites: Vec<(usize, &str)> = Vec::new();
    let mut looks = 0;
    for line in lines {
        let mark = line.trim_start().starts_with(['✓', '√']);
        if mark && let Some(c) = VITEST_PASSED.captures(line) {
            tests.push(TestRun {
                name: c[2].replace(" > ", " › "),
                file: Some(cx.path(&c[1])),
                ..TestRun::default()
            });
        } else if is_header(line) {
            file = path_of(cx, line, &mut looks).map(|p| cx.path(p));
            suites.clear();
        } else if let Some(in_file) = &file {
            if let Some(c) = JEST_PASSED.captures(line) {
                let depth = c[1].len();
                let above = suites.iter().filter(|(d, _)| *d < depth);
                let name: Vec<&str> = above.map(|(_, name)| *name).chain([&c[2]]).collect();
                tests.push(TestRun {
                    name: name.join(" › "),
                    file: Some(in_file.clone()),
                    ..TestRun::default()
                });
            } else if let Some(c) = JEST_SUITE
                .captures(line)
                .filter(|_| !JEST_OTHER.is_match(line))
            {
                let depth = c[1].len();
                suites.retain(|(d, _)| *d < depth);
                suites.push((depth, c.get(2).map_or("", |m| m.as_str())));
            } else if line.is_empty() || JEST.is_match(line) {
                // The tree has ended.
                file = None;
            }
        }
    }
    tests
}

/// So many tests with one message get all of it. The others have its first line.
const MAX_OF_ONE_MESSAGE: usize = 100;

/// What stands under the names of failed tests.
struct Said {
    from: usize,
    last: u64,
    place: Option<(String, u32)>,
    failure: Failure,
    tests: usize,
}

// Most lines are none of these, and a look at the first word is quicker than a pattern.
fn has_word(line: &str, word: &str) -> bool {
    let rest = line.trim_start().strip_prefix(word);
    rest.is_some_and(|r| r.starts_with(char::is_whitespace))
}

fn vitest(line: &str) -> Option<Captures<'_>> {
    let first = has_word(line, "FAIL");
    first.then(|| VITEST.captures(line)).flatten()
}

fn is_vitest(line: &str) -> bool {
    has_word(line, "FAIL") && VITEST.is_match(line)
}

/// The place in a file that vite can't parse: `  File: /test/a.test.js:3:12`, from the root.
static VITE_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*File: /?(\S+?):(\d+):\d+$").expect("valid regex"));

fn vite_place(cx: &Cx, text: &str) -> Option<(String, u32)> {
    let c = VITE_FILE.captures(text)?;
    Some((cx.path(&c[1]), c[2].parse().ok()?))
}

pub(super) fn parse(cx: &Cx, log: &str) -> Report {
    if !["FAIL", "PASS", "Tests", "✓", "√"]
        .iter()
        .any(|w| log.contains(w))
    {
        return Report::default();
    }
    let lines: Vec<&str> = log.lines().collect();
    let mut failures: Vec<Failure> = Vec::new();
    let mut tests_run = None;
    // The last header of jest: its line, and the file when it can be read.
    let mut head: Option<(&str, Option<&str>)> = None;
    let mut looks = 0;
    let ends = |l: &str| {
        is_vitest(l)
            || (l.starts_with("  ● ") && JEST.is_match(l))
            || is_header(l)
            || l.trim_start().starts_with("⎯⎯")
            || l.starts_with("Test Suites:")
            || l.starts_with("Summary of all failing tests")
            || wrap_up(l)
    };
    // For each line, the next one that ends a block, and the next one that isn't one of vitest's names.
    let mut next_end = vec![lines.len(); lines.len() + 1];
    let mut next_other = next_end.clone();
    for i in (0..lines.len()).rev() {
        let named = is_vitest(lines[i]);
        next_end[i] = if named || ends(lines[i]) {
            i
        } else {
            next_end[i + 1]
        };
        next_other[i] = if named { next_other[i + 1] } else { i };
    }
    let mut known = HashSet::new();
    let mut said: Option<Said> = None;
    let mut no_words = None;
    let mut tests = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with("Tests") && TESTS.is_match(line) {
            let n: u32 = COUNT
                .captures_iter(line)
                .filter_map(|c| c[1].parse::<u32>().ok())
                .sum();
            tests_run = Some(tests_run.unwrap_or(0) + n);
            continue;
        }
        let (test, in_file, under) = if let Some(c) = vitest(line) {
            let test = c.get(2).map(|m| m.as_str().replace(" > ", " › "));
            let file = c.get(1).map(|m| m.as_str());
            head = None;
            (test, file, file.unwrap_or(""))
        } else if is_header(line) {
            head = Some((line, path_of(cx, line, &mut looks)));
            continue;
        } else if let Some((header, file)) = head
            && let Some(c) = JEST.captures(line)
        {
            if &c[1] == "Console" {
                continue;
            }
            let test = (&c[1] != "Test suite failed to run").then(|| c[1].to_string());
            // Without a file, its header tells two tests of one name apart.
            (test, file, file.unwrap_or(header))
        } else {
            continue;
        };
        // vitest names every test that failed in the same way above one message.
        let from = next_other[at + 1];
        if no_words == Some(from)
            || lines[from..next_end[from]]
                .iter()
                .all(|l| l.trim().is_empty())
        {
            no_words = Some(from);
            continue;
        }
        // jest repeats long lists under a summary.
        if !known.insert((test.clone(), under)) {
            continue;
        }
        let own_file = in_file.map(|p| cx.path(p));
        if let Some(name) = &test {
            tests.push(TestRun {
                name: name.clone(),
                file: own_file.clone(),
                failed: test.clone(),
                ..TestRun::default()
            });
        }
        // One message can stand under many names, and be long.
        if said.as_ref().is_none_or(|s| s.from != from) {
            let (text, last) = block(&lines, from, next_end[from]);
            let (text, place) = match not_parsed(cx, &text) {
                Some(thrown) => (thrown.text, thrown.place),
                None => {
                    let place = own_frame(&text).map(|(file, line)| (cx.path(&file), line));
                    let place = place.or_else(|| vite_place(cx, &text));
                    (text, place)
                }
            };
            said = Some(Said {
                from,
                last,
                place,
                failure: cx.failure(None, None, None, &text, None, None),
                tests: 0,
            });
        }
        let Some(said) = &mut said else { continue };
        said.tests += 1;
        if said.tests > MAX_OF_ONE_MESSAGE {
            said.failure.detail = None;
        }
        let in_test = said
            .place
            .as_ref()
            .filter(|(file, _)| own_file.as_ref() == Some(file))
            .map(|(_, line)| *line);
        failures.push(Failure {
            test_id: test,
            file: own_file,
            line: in_test,
            log_lines: Some((at as u64 + 1, said.last)),
            ..said.failure.clone()
        });
    }
    Report {
        failures,
        tests_run,
        tests: tests.into_iter().chain(passed(cx, &lines)).collect(),
        ..Report::default()
    }
}
