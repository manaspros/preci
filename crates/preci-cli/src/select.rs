//! Re-running only some tests: build the command line that runs just the named failures.
//!
//! This works only when the command *is* the test tool (`vitest`, `npx jest`, `pytest`,
//! `go test`, `cargo test`), the same rule `inject_reporter` uses. Behind a wrapper (`npm test`,
//! `make`) the tool's arguments are out of reach, so [`select_tests`] returns `None` and the
//! caller re-runs the whole check.

use std::path::Path;

use preci_core::report::Failure;

/// `argv` narrowed to the tests in `failures`, or `None` when that is not possible.
pub fn select_tests(argv: &[String], failures: &[Failure], cwd: &Path) -> Option<Vec<String>> {
    if failures.is_empty() {
        return None;
    }
    let (start, tool) = tool_position(argv)?;
    let rest = &argv[start + 1..];
    let ids: Vec<&str> = failures
        .iter()
        .map(|f| f.test_id.as_deref())
        .collect::<Option<_>>()?;
    match tool {
        "vitest" | "jest" => vitest_jest(argv, rest, failures, &ids),
        "pytest" => pytest(argv, start, &ids, cwd),
        "go" => go(argv, start, &ids),
        "cargo" => cargo(argv, start, &ids),
        _ => None,
    }
}

fn vitest_jest(
    argv: &[String],
    rest: &[String],
    failures: &[Failure],
    ids: &[&str],
) -> Option<Vec<String>> {
    // Existing filters would widen the selection (they are OR-ed), so give up on them.
    if rest
        .iter()
        .any(|a| !a.starts_with('-') && !matches!(a.as_str(), "run" | "watch" | "dev" | "--"))
        || rest
            .iter()
            .any(|a| a == "-t" || a.starts_with("--testNamePattern"))
    {
        return None;
    }
    let pattern = ids
        .iter()
        .map(|id| {
            format!(
                "^{}$",
                escape(&id.split(" › ").collect::<Vec<_>>().join(" "))
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    let mut files: Vec<&str> = failures.iter().filter_map(|f| f.file.as_deref()).collect();
    files.sort_unstable();
    files.dedup();
    let mut extra: Vec<String> = files.into_iter().map(str::to_string).collect();
    extra.push("-t".to_string());
    extra.push(pattern);
    Some(insert_before_dashdash(argv, extra))
}

/// pytest flags whose next argument is their value.
const VALUE_FLAGS: [&str; 9] = [
    "-c",
    "--rootdir",
    "--ignore",
    "-p",
    "-k",
    "-m",
    "--confcutdir",
    "--basetemp",
    "--deselect",
];

fn pytest(argv: &[String], start: usize, ids: &[&str], cwd: &Path) -> Option<Vec<String>> {
    if !ids.iter().all(|id| id.contains("::")) {
        return None;
    }
    // Paths already on the command line would run everything in them; node ids replace them.
    let mut out: Vec<String> = Vec::new();
    let mut value_next = false;
    for (i, a) in argv.iter().enumerate() {
        let keep = i <= start
            || value_next
            || a.starts_with('-')
            || !cwd.join(a.split("::").next().unwrap_or(a)).exists();
        // The value of `-c pytest.ini` or `--rootdir .` is not a path to run.
        value_next = i > start && !value_next && VALUE_FLAGS.contains(&a.as_str());
        if keep {
            out.push(a.clone());
        }
    }
    let at = out
        .iter()
        .skip(start + 1)
        .position(|a| a == "--")
        .map_or(out.len(), |i| start + 1 + i);
    for (i, id) in ids.iter().enumerate() {
        out.insert(at + i, (*id).to_string());
    }
    Some(out)
}

fn go(argv: &[String], start: usize, ids: &[&str]) -> Option<Vec<String>> {
    if argv.get(start + 1).map(String::as_str) != Some("test")
        || argv.iter().any(|a| a == "-run" || a.starts_with("-run="))
    {
        return None;
    }
    // Ids are `<package import path>.<TestName>[/subtest]`; run the top-level tests.
    let mut names: Vec<String> = Vec::new();
    for id in ids {
        let at = [".Test", ".Fuzz", ".Example", ".Benchmark"]
            .iter()
            .filter_map(|m| id.find(m))
            .min()?;
        let top = id[at + 1..].split('/').next()?;
        let top = escape(top);
        if !names.contains(&top) {
            names.push(top);
        }
    }
    let mut out = argv.to_vec();
    out.insert(start + 2, "-run".to_string());
    out.insert(start + 3, format!("^({})$", names.join("|")));
    Some(out)
}

fn cargo(argv: &[String], start: usize, ids: &[&str]) -> Option<Vec<String>> {
    if argv.get(start + 1).map(String::as_str) != Some("test") {
        return None;
    }
    let after_test = &argv[start + 2..];
    let dashdash = after_test.iter().position(|a| a == "--");
    let before = dashdash.map_or(after_test, |i| &after_test[..i]);
    // Only flags may precede; a name filter already there would be OR-ed with ours.
    if before.iter().any(|a| !a.starts_with('-')) {
        return None;
    }
    // cargo takes one TESTNAME before `--`, so the names go after it, to libtest.
    let mut out: Vec<String> = argv[..start + 2].to_vec();
    out.extend(before.iter().cloned());
    out.push("--".to_string());
    out.extend(ids.iter().map(|s| (*s).to_string()));
    if let Some(i) = dashdash {
        out.extend(after_test[i + 1..].iter().cloned());
    }
    if !out.iter().any(|a| a == "--exact") {
        out.push("--exact".to_string());
    }
    Some(out)
}

fn insert_before_dashdash(argv: &[String], extra: Vec<String>) -> Vec<String> {
    let at = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    let mut out = argv.to_vec();
    for (i, e) in extra.into_iter().enumerate() {
        out.insert(at + i, e);
    }
    out
}

/// Escape regex metacharacters so a test name matches exactly itself.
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

fn stem(arg: &str) -> &str {
    let base = arg.rsplit(['/', '\\']).next().unwrap_or(arg);
    for ext in [".exe", ".cmd", ".bat", ".ps1"] {
        if let Some(s) = base.strip_suffix(ext) {
            return s;
        }
    }
    base
}

/// Index and name of the test tool in `argv`, past a package runner prefix (same rule as
/// `preci_digest::inject_reporter`).
pub(crate) fn tool_position(argv: &[String]) -> Option<(usize, &str)> {
    let first = stem(argv.first()?);
    let i = match first {
        "npx" | "bunx" => argv.iter().skip(1).position(|a| !a.starts_with('-'))? + 1,
        "pnpm" if argv.get(1).map(String::as_str) == Some("exec") => {
            (argv.len() > 2).then_some(2)?
        }
        "python" | "python3" | "py"
            if argv.get(1).map(String::as_str) == Some("-m")
                && argv.get(2).map(String::as_str) == Some("pytest") =>
        {
            2
        }
        _ => 0,
    };
    Some((i, stem(&argv[i])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_core::config::CheckKind;
    use preci_core::report::Novelty;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn fail(id: &str, file: Option<&str>) -> Failure {
        Failure {
            check: "t".into(),
            kind: CheckKind::Test,
            test_id: Some(id.into()),
            file: file.map(String::from),
            line: None,
            message: "m".into(),
            detail: None,
            log_lines: None,
            novelty: Novelty::Unknown,
            fingerprint: String::new(),
        }
    }

    #[test]
    fn vitest_gets_file_and_escaped_name_pattern() {
        let argv = v(&["npx", "vitest", "run", "--reporter=junit"]);
        let f = [fail(
            "auth › rejects (expired) token",
            Some("src/auth/login.test.ts"),
        )];
        let out = select_tests(&argv, &f, Path::new(".")).unwrap();
        assert_eq!(
            out,
            v(&[
                "npx",
                "vitest",
                "run",
                "--reporter=junit",
                "src/auth/login.test.ts",
                "-t",
                "^auth rejects \\(expired\\) token$"
            ])
        );
    }

    #[test]
    fn jest_alternates_several_names_and_stays_before_dashdash() {
        let argv = v(&["jest", "--json", "--", "--ci"]);
        let f = [fail("a › b", None), fail("c", None)];
        let out = select_tests(&argv, &f, Path::new(".")).unwrap();
        assert_eq!(out, v(&["jest", "--json", "-t", "^a b$|^c$", "--", "--ci"]));
    }

    #[test]
    fn vitest_with_its_own_filter_is_not_narrowed() {
        let argv = v(&["vitest", "run", "src/"]);
        assert!(select_tests(&argv, &[fail("a", None)], Path::new(".")).is_none());
    }

    #[test]
    fn pytest_uses_node_ids_and_drops_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("tests")).unwrap();
        let argv = v(&["pytest", "tests", "-q", "--junitxml=x.xml"]);
        let f = [
            fail("tests/test_text.py::test_slugify", None),
            fail("tests/test_text.py::TestA::test_b", None),
        ];
        let out = select_tests(&argv, &f, dir.path()).unwrap();
        assert_eq!(
            out,
            v(&[
                "pytest",
                "-q",
                "--junitxml=x.xml",
                "tests/test_text.py::test_slugify",
                "tests/test_text.py::TestA::test_b"
            ])
        );
        // Without node ids there is nothing to select by.
        assert!(select_tests(&argv, &[fail("slugify", None)], dir.path()).is_none());
    }

    #[test]
    fn python_m_pytest_is_recognised() {
        let argv = v(&["python", "-m", "pytest", "-q"]);
        let out = select_tests(&argv, &[fail("t.py::a", None)], Path::new(".")).unwrap();
        assert_eq!(out, v(&["python", "-m", "pytest", "-q", "t.py::a"]));
    }

    #[test]
    fn go_runs_top_level_names_exactly() {
        let argv = v(&["go", "test", "-json", "./..."]);
        let f = [
            fail("github.com/x/y.TestA/sub_case", None),
            fail("github.com/x/y.TestB", None),
            fail("github.com/x/z.TestA", None),
        ];
        let out = select_tests(&argv, &f, Path::new(".")).unwrap();
        assert_eq!(
            out,
            v(&["go", "test", "-run", "^(TestA|TestB)$", "-json", "./..."])
        );
    }

    #[test]
    fn cargo_names_go_after_the_dashdash() {
        let argv = v(&["cargo", "test", "--workspace"]);
        let f = [fail("tests::adds", None), fail("tests::subs", None)];
        let out = select_tests(&argv, &f, Path::new(".")).unwrap();
        assert_eq!(
            out,
            v(&[
                "cargo",
                "test",
                "--workspace",
                "--",
                "tests::adds",
                "tests::subs",
                "--exact"
            ])
        );
        let with = v(&["cargo", "test", "--", "--nocapture"]);
        let out = select_tests(&with, &f[..1], Path::new(".")).unwrap();
        assert_eq!(
            out,
            v(&[
                "cargo",
                "test",
                "--",
                "tests::adds",
                "--nocapture",
                "--exact"
            ])
        );
    }

    #[test]
    fn pytest_keeps_values_of_value_flags() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pytest.ini"), "").unwrap();
        std::fs::create_dir(dir.path().join("tests")).unwrap();
        let argv = v(&["pytest", "-c", "pytest.ini", "--rootdir", ".", "tests"]);
        let out = select_tests(&argv, &[fail("tests/t.py::a", None)], dir.path()).unwrap();
        assert_eq!(
            out,
            v(&[
                "pytest",
                "-c",
                "pytest.ini",
                "--rootdir",
                ".",
                "tests/t.py::a"
            ])
        );
    }

    #[test]
    fn wrappers_fall_back_to_the_whole_check() {
        for argv in [v(&["npm", "test"]), v(&["make", "test"]), v(&["bin/ci"])] {
            assert!(select_tests(&argv, &[fail("a", None)], Path::new(".")).is_none());
        }
    }

    #[test]
    fn failures_without_ids_are_not_selectable() {
        let mut f = fail("a", None);
        f.test_id = None;
        assert!(select_tests(&v(&["vitest", "run"]), &[f], Path::new(".")).is_none());
    }
}
