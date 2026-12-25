//! Failures the org excuses for a while. A check passes with them only when that is proven: every
//! failure is on the list, and the same command passes once exactly those tests are left out.
//! Without the second run, a crash or a coverage limit could hide behind an excused test.

use std::collections::{BTreeMap, BTreeSet};

use preci_core::policy::Effective;
use preci_core::report::{CheckStatus, Failure, InputChanges};
use preci_runner::cache::Snapshot;
use time::OffsetDateTime;

use super::{Ctx, Evidence, Ran};
use crate::prep::Prepared;
use crate::select::{harmless, through_a_shell, tool_position};

impl Ctx<'_> {
    /// Let a failed check pass if the org excuses all of its failures and nothing else is wrong.
    /// Returns what changed in the working tree meanwhile.
    pub(super) async fn excuse(
        &self,
        entry: &mut Ran,
        p: &Prepared,
        evidence: &Evidence<'_>,
        notes: &mut Vec<String>,
    ) -> InputChanges {
        let mut changes = InputChanges::default();
        let tests_failed = entry.status == CheckStatus::Failed
            && entry.structured
            && entry.not_started.is_none()
            && entry.exec.exit_code.is_some();
        let Some(approved) = self.approved.as_ref().filter(|_| tests_failed) else {
            return changes;
        };
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let Some(tests) = excused(approved, &entry.name, &entry.failures, now) else {
            return changes;
        };
        let name = entry.name.clone();
        let ids = tests.keys().map(String::as_str).collect();
        let argv = without(&p.def.run, &ids).filter(|_| !p.def.shell);
        let Some(argv) = argv else {
            notes.push(format!(
                "`{name}` stays failed although the org's quarantine lists its failures: preci can't leave single tests out of its command to see whether the rest passes. Let `run` call the test tool itself (vitest, jest, pytest, go test, cargo test) without a filter of its own, then run `preci run`"
            ));
            return changes;
        };

        let root = self.repo.root.as_path();
        let mut def = p.def.clone();
        def.run = argv;
        let dir = self.run_dir.join("without-quarantined");
        let (exec, read) = self.run_once(&name, p, &def, root, dir, None).await;
        let Some(read) = read.filter(|_| !exec.unfinished()) else {
            notes.push(format!(
                "`{name}` stays failed although the org's quarantine lists its failures: there was no time left to see whether the rest passes. Run `preci run`"
            ));
            return changes;
        };
        let parsed = read.output;
        let second = Second {
            passed: exec.status == CheckStatus::Passed && parsed.failures.is_empty(),
            tests_run: parsed.tests_run.filter(|_| parsed.structured),
        };
        let said = match Snapshot::take(self.repo) {
            Ok(now) => {
                changes.merge(evidence.before.changes_to(&now));
                changes.settle(evidence.known_writes);
                match changes.invalidates() {
                    true => Err("files changed meanwhile".to_string()),
                    // By name: one test can have more than one failure.
                    false => proven(entry.tests_run, tests.len(), second),
                }
            }
            Err(_) => Err("git can't say whether files changed meanwhile".to_string()),
        };
        match said {
            Ok(()) => {
                entry.status = CheckStatus::Passed;
                entry.clean_pass = false;
                entry.quarantined = tests;
            }
            Err(why) => notes.push(format!(
                "`{name}` stays failed although the org's quarantine lists its failures. preci ran it again without them, and {why}. To see the run, use `{}`",
                preci_digest::command::log(&self.id, &name, None)
            )),
        }
        changes
    }
}

/// The last day on which the org excuses `test`, if it does now.
pub(super) fn last_day(approved: &Effective, check: &str, test: &str, now: i64) -> Option<String> {
    approved
        .quarantine
        .iter()
        .filter(|q| q.check == check && q.test == test && q.counts(now))
        .map(|q| q.until.clone())
        .max()
}

/// The excused tests with the last day of each entry, when every failure is excused now.
pub(crate) fn excused(
    approved: &Effective,
    check: &str,
    failures: &[Failure],
    now: i64,
) -> Option<BTreeMap<String, String>> {
    let mut tests = BTreeMap::new();
    for f in failures {
        let id = f.test_id.as_deref()?;
        tests.insert(id.to_string(), last_day(approved, check, id, now)?);
    }
    (!tests.is_empty()).then_some(tests)
}

/// What the run without the excused tests came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Second {
    pub passed: bool,
    pub tests_run: Option<u32>,
}

/// Whether the second run proves that nothing but `left_out` tests failed, else why it doesn't.
pub(crate) fn proven(first: Option<u32>, left_out: usize, second: Second) -> Result<(), String> {
    if !second.passed {
        return Err("it also fails without them".to_string());
    }
    let (Some(first), Some(now)) = (first, second.tests_run) else {
        return Err("its report doesn't say how many tests ran".to_string());
    };
    let expected = i64::from(first) - i64::try_from(left_out).unwrap_or(i64::MAX);
    match i64::from(now).cmp(&expected) {
        // An empty run proves nothing either.
        std::cmp::Ordering::Equal if now > 0 => Ok(()),
        std::cmp::Ordering::Equal => Err("no other test ran".to_string()),
        std::cmp::Ordering::Less => Err("leaving them out left out other tests too".to_string()),
        std::cmp::Ordering::Greater => {
            Err("the first run stopped before all tests had run".to_string())
        }
    }
}

/// `argv` without exactly the tests in `ids`, or `None` when that is not possible.
pub(crate) fn without(argv: &[String], ids: &BTreeSet<&str>) -> Option<Vec<String>> {
    if ids.is_empty() {
        return None;
    }
    let shell = through_a_shell(argv);
    let (start, tool) = tool_position(argv)?;
    let has = |flag: &str| {
        let with_value = format!("{flag}=");
        argv.iter().any(|a| a == flag || a.starts_with(&with_value))
    };
    let mut out = argv.to_vec();
    match tool {
        "vitest" | "jest" => {
            // A second pattern would replace the first, or be refused.
            if has("-t") || has("--testNamePattern") {
                return None;
            }
            // Through a shell a `.` for each sign. That can leave out more tests than one, which
            // the count of the second run shows.
            let names: Option<Vec<String>> = ids
                .iter()
                .map(|id| match shell {
                    true => dotted(id),
                    false => Some(escape(&id.replace(" › ", " "))),
                })
                .collect();
            let names = names?;
            let pattern = format!("^(?!(?:{})$)", names.join("|"));
            insert(&mut out, start, ["-t".to_string(), pattern]);
        }
        // These get the names whole.
        _ if shell && !ids.iter().all(|id| harmless(id)) => return None,
        "pytest" => {
            // `--deselect` also takes every test whose id starts like this one; the count shows it.
            if !ids.iter().all(|id| id.contains("::")) {
                return None;
            }
            let flags = ids.iter().map(|id| format!("--deselect={id}"));
            insert(&mut out, start, flags);
        }
        "go" => {
            if argv.get(start + 1).map(String::as_str) != Some("test") || has("-skip") {
                return None;
            }
            let names: Vec<String> = ids.iter().map(|id| go_name(id)).collect::<Option<_>>()?;
            out.insert(start + 2, format!("-skip={}", names.join("|")));
        }
        "cargo" => {
            if argv.get(start + 1).map(String::as_str) != Some("test") {
                return None;
            }
            if !out.iter().any(|a| a == "--") {
                out.push("--".to_string());
            }
            for id in ids {
                out.extend(["--skip".to_string(), (*id).to_string()]);
            }
            // Without it, `--skip` takes every test with the name in it.
            if !has("--exact") {
                out.push("--exact".to_string());
            }
        }
        _ => return None,
    }
    Some(out)
}

/// A pattern for `name` with a `.` for each sign that a shell could read. It matches the whole name.
fn dotted(name: &str) -> Option<String> {
    let kept = |c: char| c.is_alphanumeric() || " _-".contains(c);
    // `.` matches no line end.
    let line_end = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    if name.contains(line_end) || !name.contains(char::is_alphanumeric) {
        return None;
    }
    // node counts a character outside the first plane as two.
    Some(
        name.replace(" › ", " ")
            .chars()
            .map(|c| match kept(c) {
                true => c.to_string(),
                false => ".".repeat(c.len_utf16()),
            })
            .collect(),
    )
}

/// Behind the tool's own arguments, before a `--`.
fn insert(argv: &mut Vec<String>, start: usize, extra: impl IntoIterator<Item = String>) {
    let at = argv
        .iter()
        .skip(start + 1)
        .position(|a| a == "--")
        .map_or(argv.len(), |i| start + 1 + i);
    argv.splice(at..at, extra);
}

/// `example.com/pkg.TestA/sub` as go matches it: one anchored pattern for each level.
fn go_name(id: &str) -> Option<String> {
    let at = [".Test", ".Fuzz", ".Example"]
        .iter()
        .filter_map(|m| id.find(m))
        .min()?;
    let levels = id[at + 1..].split('/');
    let levels: Vec<String> = levels.map(|l| format!("^{}$", escape(l))).collect();
    Some(levels.join("/"))
}

fn escape(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if "\\^$.|?*+()[]{}/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(command: &str, ids: &[&str]) -> Option<Vec<String>> {
        let argv: Vec<String> = command.split(' ').map(str::to_string).collect();
        without(&argv, &ids.iter().copied().collect())
    }

    fn joined(command: &str, ids: &[&str]) -> String {
        cut(command, ids).unwrap().join(" ")
    }

    #[test]
    fn names_are_whole_escaped_and_anchored() {
        assert_eq!(
            joined("vitest run", &["auth › rejects (old) token"]),
            "vitest run -t ^(?!(?:auth rejects \\(old\\) token)$)"
        );
        assert_eq!(
            joined("jest --ci -- x", &["a", "b"]),
            "jest --ci -t ^(?!(?:a|b)$) -- x"
        );
        assert_eq!(
            joined("python -m pytest -q", &["t.py::test_a[1]"]),
            "python -m pytest -q --deselect=t.py::test_a[1]"
        );
        assert_eq!(
            joined("go test ./...", &["ex.com/p.TestA/sub.x", "ex.com/p.TestB"]),
            "go test -skip=^TestA$/^sub\\.x$|^TestB$ ./..."
        );
        assert_eq!(
            joined("cargo test --lib", &["m::adds"]),
            "cargo test --lib -- --skip m::adds --exact"
        );
    }

    #[test]
    fn wrappers_and_commands_with_their_own_filter_are_refused() {
        for command in [
            "npm test",
            "make test",
            "go vet",
            "cargo build",
            "jest -t x",
        ] {
            assert_eq!(cut(command, &["p.TestA"]), None, "{command}");
        }
        assert_eq!(cut("go test -skip=TestB .", &["p.TestA"]), None);
        assert_eq!(cut("pytest", &["not a node id"]), None);
        assert_eq!(cut("pytest", &[]), None);
    }

    /// What a shell could take for a command doesn't get to one: only words of the name do.
    #[test]
    fn a_name_that_a_shell_reads_keeps_one_dot_for_each_sign() {
        for (name, dots) in [
            ("a; touch pwned", "a. touch pwned"),
            ("$(id)", "..id."),
            ("%PATH%", ".PATH."),
            ("a \"b\"", "a .b."),
            ("rejects (old)", "rejects .old."),
        ] {
            for command in ["npx vitest run", "C:/tools/jest.cmd --ci"] {
                let pattern = format!("^(?!(?:{dots})$)");
                assert!(
                    cut(command, &[name]).unwrap().contains(&pattern),
                    "{command}: {name}: {:?}",
                    cut(command, &[name])
                );
            }
            assert!(cut("vitest run", &[name]).is_some());
        }
        assert_eq!(cut("npx vitest run", &["; & |"]), None);
    }

    /// The test is left out only when its pattern matches its own name, in node as the tools do.
    #[test]
    fn every_pattern_matches_its_own_name() {
        const NAMES: [&str; 9] = [
            "rejects (old)",
            "parses add()",
            "handles empty input.",
            ".env [a] {b}",
            "a \"b\" and 'c' `d`",
            "100% of %PATH%",
            "costs $5 $(id) ^ & | < > ! ; * ?",
            "back\\slash, café",
            "smile 😀 .",
        ];
        for command in ["npx vitest run", "vitest run"] {
            for name in NAMES {
                let argv = cut(command, &[name]).unwrap();
                let pattern = argv.last().unwrap();
                let script = "const [p, n] = process.argv.slice(1); process.exit(new RegExp(p).test(n) ? 1 : 0)";
                let out = std::process::Command::new("node")
                    .args(["-e", script, "--", pattern, name])
                    .status()
                    .unwrap();
                // The pattern is of all tests but this one.
                assert!(out.success(), "{command}: {name}: {pattern}");
            }
        }
    }

    /// Only what is harmless for every shell gets through from a name, as in a second try.
    #[test]
    fn a_name_through_a_shell_has_only_harmless_signs() {
        assert_eq!(
            joined("npx vitest run", &["auth › rejects (old) * token"]),
            "npx vitest run -t ^(?!(?:auth rejects .old. . token)$)"
        );
        assert_eq!(cut("C:/tools/pytest.cmd", &["t.py::test_a[x y]"]), None);
    }

    #[test]
    fn only_an_exact_count_proves_it() {
        let ran = |passed, tests_run| Second { passed, tests_run };
        assert_eq!(proven(Some(5), 1, ran(true, Some(4))), Ok(()));
        // A test whose name starts the same was left out as well.
        assert!(proven(Some(5), 1, ran(true, Some(3))).is_err());
        // `-x` stopped the first run early.
        assert!(proven(Some(2), 1, ran(true, Some(4))).is_err());
        assert!(proven(Some(5), 1, ran(false, Some(4))).is_err());
        assert!(proven(Some(1), 1, ran(true, Some(0))).is_err());
        assert!(proven(None, 1, ran(true, Some(4))).is_err());
        assert!(proven(Some(5), 1, ran(true, None)).is_err());
    }
}
