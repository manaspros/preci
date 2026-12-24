//! Re-running only some tests: build the command line that runs just the named failures.
//!
//! This works when the command is the test tool (`vitest`, `npx jest`, `mocha`, `pytest`,
//! `node --test`, `python -m unittest`, `go test`, `cargo test`), or a package.json script that is
//! one such command, the same rule `inject_reporter` uses. Behind another wrapper (`make`) the
//! tool's arguments are out of reach, so [`select_tests`] returns `None` and the caller re-runs the
//! whole check.

use std::collections::BTreeSet;
use std::path::Path;

use preci_core::report::Failure;

/// Longest command line made here. `cmd.exe`, which runs every npm script on Windows, takes 8191
/// characters, and quotes need some.
const MAX_COMMAND_CHARS: usize = 6000;

/// How many tests a selection of `failures` has to run at least. When it ran fewer, the tool didn't
/// find one of them, which must not count as a pass.
pub fn wanted(argv: &[String], failures: &[Failure], cwd: &Path) -> usize {
    let script = crate::prep::script_of(cwd, argv).map(|s| s.tokens);
    let is_go = tool_position(script.as_deref().unwrap_or(argv)).is_some_and(|(_, t)| t == "go");
    let ids: BTreeSet<&str> = failures
        .iter()
        .filter_map(|f| f.test_id.as_deref())
        // Go counts a test with its subtests as one or as many.
        .map(|id| {
            if is_go {
                id.split('/').next().unwrap_or(id)
            } else {
                id
            }
        })
        .collect();
    ids.len()
}

/// `argv` narrowed to the tests in `failures`, or `None` when that is not possible.
pub fn select_tests(argv: &[String], failures: &[Failure], cwd: &Path) -> Option<Vec<String>> {
    if failures.is_empty() {
        return None;
    }
    let ids: Vec<&str> = failures
        .iter()
        .map(|f| f.test_id.as_deref())
        .collect::<Option<_>>()?;
    let out = match crate::prep::script_of(cwd, argv) {
        Some(script) => through_script(argv, &script, failures, &ids, cwd)?,
        None => direct(argv, failures, &ids, cwd)?,
    };
    let size: usize = out.iter().map(|a| a.chars().count() + 3).sum();
    (size <= MAX_COMMAND_CHARS).then_some(out)
}

/// The script gets what the tool would get, behind its own arguments.
fn through_script(
    argv: &[String],
    script: &crate::prep::Script,
    failures: &[Failure],
    ids: &[&str],
    cwd: &Path,
) -> Option<Vec<String>> {
    // These mean something to the shell that runs the script, also between quotes.
    if ids
        .iter()
        .any(|id| id.contains(['"', '%', '`', '\n', '\r']))
    {
        return None;
    }
    let npm = script.manager == "npm";
    let has_dashes = script.after.iter().any(|a| a == "--");
    // npm keeps the options before `--` for itself.
    if npm && !has_dashes && !script.after.is_empty() {
        return None;
    }
    let mut given = script.after.iter();
    let mut full = script.tokens.clone();
    if npm {
        given.by_ref().find(|a| *a == "--");
    }
    full.extend(given.cloned());
    let narrowed = direct(&full, failures, ids, cwd)?;
    // A script's own words can't be taken away.
    let extra = crate::prep::inserted(&full, &narrowed);
    if extra.is_empty() || extra.len() + full.len() != narrowed.len() {
        return None;
    }
    // At the end they must still mean the same.
    if full.iter().any(|a| a == "--") {
        return None;
    }
    let mut out = argv.to_vec();
    if npm && !has_dashes {
        out.push("--".to_string());
    }
    out.extend(extra);
    Some(out)
}

fn direct(argv: &[String], failures: &[Failure], ids: &[&str], cwd: &Path) -> Option<Vec<String>> {
    let (start, tool) = tool_position(argv)?;
    let rest = &argv[start + 1..];
    match tool {
        "vitest" | "jest" => vitest_jest(argv, rest, failures, ids),
        "mocha" => mocha(argv, rest, ids),
        "node" => node(argv, rest, ids),
        "pytest" => pytest(argv, start, ids, cwd),
        "python" | "python3" | "py" => unittest(argv, rest, ids),
        "go" => go(argv, start, ids),
        "cargo" => cargo(argv, start, ids),
        _ => None,
    }
}

/// A pattern for exactly these tests, whose suites and name the tool joins with spaces.
fn full_names(ids: &[&str]) -> String {
    let names: Vec<String> = ids
        .iter()
        .map(|id| format!("^{}$", escape(&id.replace(" › ", " "))))
        .collect();
    names.join("|")
}

/// The pattern applies inside the files that the command names.
fn mocha(argv: &[String], rest: &[String], ids: &[&str]) -> Option<Vec<String>> {
    let own = |a: &String| {
        matches!(a.as_str(), "-g" | "-f" | "-i")
            || ["--grep", "--fgrep", "--invert"]
                .iter()
                .any(|p| a.starts_with(p))
    };
    if rest.iter().any(own) {
        return None;
    }
    Some(insert_before_dashdash(
        argv,
        vec!["--grep".to_string(), full_names(ids)],
    ))
}

/// Node takes options only before the files, so a command with files is left alone.
fn node(argv: &[String], rest: &[String], ids: &[&str]) -> Option<Vec<String>> {
    if !rest.iter().any(|a| a == "--test")
        || rest
            .iter()
            .any(|a| !a.starts_with("--") || a == "--" || a.starts_with("--test-name-pattern"))
    {
        return None;
    }
    let mut out = argv.to_vec();
    out.push(format!("--test-name-pattern={}", full_names(ids)));
    Some(out)
}

fn unittest(argv: &[String], rest: &[String], ids: &[&str]) -> Option<Vec<String>> {
    let (m, own) = rest.split_at_checked(2)?;
    if m != ["-m", "unittest"] {
        return None;
    }
    // With other arguments the names may be seen from another folder.
    let flags: Vec<&String> = own.iter().filter(|a| *a != "discover").collect();
    if !flags.iter().all(|a| {
        matches!(
            a.as_str(),
            "-v" | "--verbose" | "-q" | "--quiet" | "-b" | "--buffer"
        )
    }) {
        return None;
    }
    let mut out = argv[..argv.len() - own.len()].to_vec();
    out.extend(flags.into_iter().cloned());
    for id in ids {
        // Without the values of a `subTest`.
        let name = id.split([' ', '(', '[']).next()?.to_string();
        if !out.contains(&name) {
            out.push(name);
        }
    }
    Some(out)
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
    let pattern = full_names(ids);
    let mut files: Vec<&str> = failures.iter().filter_map(|f| f.file.as_deref()).collect();
    files.sort_unstable();
    files.dedup();
    let mut extra: Vec<String> = files.into_iter().map(str::to_string).collect();
    // With too many names for one command, whole files.
    if pattern.chars().count() < MAX_COMMAND_CHARS / 2 || extra.is_empty() {
        extra.push("-t".to_string());
        extra.push(pattern);
    }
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
    fn mocha_node_and_unittest_have_filters_too() {
        let here = Path::new(".");
        let f = [fail("shop › adds (1)", Some("test/a.js")), fail("b", None)];
        let out = select_tests(&v(&["npx", "mocha", "test/*.js"]), &f, here).unwrap();
        assert_eq!(out[3..], v(&["--grep", "^shop adds \\(1\\)$|^b$"]));
        assert!(select_tests(&v(&["mocha", "-g", "x"]), &f, here).is_none());
        let out = select_tests(&v(&["node", "--test"]), &f[1..], here).unwrap();
        assert_eq!(out[2..], v(&["--test-name-pattern=^b$"]));
        for other in [v(&["node", "--test", "a.js"]), v(&["node", "test.js"])] {
            assert!(select_tests(&other, &f, here).is_none());
        }
        let f = [
            fail("test_shop.T.test_a", None),
            fail("test_shop.T.test_b (x=1)", None),
            fail("test_shop.T.test_b (x=2)", None),
        ];
        let argv = v(&["python", "-m", "unittest", "discover", "-v"]);
        let out = select_tests(&argv, &f, here).unwrap();
        let want = ["-v", "test_shop.T.test_a", "test_shop.T.test_b"];
        assert_eq!(out[3..], v(&want));
        let argv = v(&["python", "-m", "unittest", "discover", "-s", "tests"]);
        assert!(select_tests(&argv, &f, here).is_none());
    }

    #[test]
    fn a_script_of_one_command_gets_the_filter_behind_it() {
        let dir = tempfile::tempdir().unwrap();
        let package = |test: &str| {
            let json = format!(r#"{{"scripts":{{"test":"{test}"}}}}"#);
            std::fs::write(dir.path().join("package.json"), json).unwrap();
        };
        let f = [fail("a › b", Some("a.test.js"))];
        let select = |argv: &[&str]| select_tests(&v(argv), &f, dir.path());
        package("vitest run");
        let tail = ["a.test.js", "-t", "^a b$"];
        let out = select(&["npm", "test"]).unwrap();
        assert_eq!(out, v(&[&["npm", "test", "--"], &tail[..]].concat()));
        let given = ["npm", "test", "--", "--reporter=junit"];
        let out = select(&given).unwrap();
        assert_eq!(out, v(&[&given[..], &tail[..]].concat()));
        let out = select(&["pnpm", "run", "test"]).unwrap();
        assert_eq!(out, v(&[&["pnpm", "run", "test"], &tail[..]].concat()));
        package("tsc && vitest run");
        assert!(select(&["npm", "test"]).is_none());
        package("vitest run");
        let odd = [fail("says \"no\"", Some("a.test.js"))];
        assert!(select_tests(&v(&["npm", "test"]), &odd, dir.path()).is_none());
    }

    #[test]
    fn many_failures_are_picked_by_file() {
        let f: Vec<Failure> = (0..500)
            .map(|i| fail(&format!("a test with number {i}"), Some("a.test.js")))
            .collect();
        let here = Path::new(".");
        let out = select_tests(&v(&["vitest", "run"]), &f, here).unwrap();
        assert_eq!(out, v(&["vitest", "run", "a.test.js"]));
        assert!(select_tests(&v(&["mocha"]), &f, here).is_none());
    }

    #[test]
    fn failures_without_ids_are_not_selectable() {
        let mut f = fail("a", None);
        f.test_id = None;
        assert!(select_tests(&v(&["vitest", "run"]), &[f], Path::new(".")).is_none());
    }
}
