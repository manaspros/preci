//! Re-running only some tests: build the command line that runs just the named failures.
//!
//! This works when the command is the test tool (`vitest`, `npx jest`, `mocha`, `pytest`,
//! `node --test`, `python -m unittest`, `go test`, `cargo test`), or a package.json script that is
//! one such command, the same rule `inject_reporter` uses. Behind another wrapper (`make`) the
//! tool's arguments are out of reach, so [`select_tests`] returns `None` and the caller re-runs the
//! whole check.
//!
//! Names and paths come from the output of the check, so anyone who wrote a test chose them. Where a
//! shell reads the command, only signs that no shell treats in a special way get into it.

use std::path::Path;

use preci_core::report::Failure;

/// Longest command line made here. `cmd.exe`, which runs every npm script on Windows, takes 8191
/// characters, and quotes need some.
const MAX_COMMAND_CHARS: usize = 6000;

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
        None => {
            let to = match through_a_shell(argv) {
                true => To::Shell,
                false => To::Program,
            };
            direct(argv, failures, &ids, cwd, to)?
        }
    };
    let size: usize = out.iter().map(|a| a.chars().count() + 3).sum();
    (size <= MAX_COMMAND_CHARS).then_some(out)
}

/// Who reads the command line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum To {
    Program,
    Shell,
    /// A shell, and the words that are there can't be taken away.
    Script,
}

/// Package managers and `.cmd` files hand their arguments to a shell.
pub(crate) fn through_a_shell(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    let lower = first.to_ascii_lowercase();
    [".cmd", ".bat", ".ps1"].iter().any(|e| lower.ends_with(e))
        || matches!(
            stem(first),
            "npx" | "bunx" | "npm" | "pnpm" | "yarn" | "bun" | "sh" | "bash" | "cmd" | "pwsh"
        )
}

/// Whether `word` means itself in sh, cmd and PowerShell, and is no option.
pub(crate) fn harmless(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:+@-".contains(c))
}

/// A pattern for `name` in harmless signs. It can match more tests than this one.
fn loose(name: &str) -> Option<String> {
    // `.` matches no line end.
    if name.contains(char::is_control) {
        return None;
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-:/".contains(c);
    let words: Vec<&str> = name
        .split(|c| !plain(c))
        .filter(|w| !w.is_empty())
        .collect();
    let pattern = words.join(".+");
    let pattern = pattern.trim_start_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
    harmless(pattern).then(|| pattern.to_string())
}

/// The pattern for `ids` that `to` can get.
fn pattern_for(ids: &[&str], to: To) -> Option<String> {
    if to == To::Program {
        return Some(full_names(ids));
    }
    // Two would need a `|`.
    match ids {
        [first, rest @ ..] if rest.iter().all(|id| id == first) => loose(first),
        _ => None,
    }
}

/// The script gets what the tool would get, behind its own arguments.
fn through_script(
    argv: &[String],
    script: &crate::prep::Script,
    failures: &[Failure],
    ids: &[&str],
    cwd: &Path,
) -> Option<Vec<String>> {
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
    let narrowed = direct(&full, failures, ids, cwd, To::Script)?;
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

fn direct(
    argv: &[String],
    failures: &[Failure],
    ids: &[&str],
    cwd: &Path,
    to: To,
) -> Option<Vec<String>> {
    let (start, tool) = tool_position(argv)?;
    let rest = &argv[start + 1..];
    match tool {
        "vitest" | "jest" => vitest_jest(argv, start, failures, ids, to),
        "mocha" => mocha(argv, rest, ids, to),
        "node" => node(argv, rest, ids, to),
        "python" | "python3" | "py" => unittest(argv, rest, ids, to),
        "go" => go(argv, start, ids, to),
        // These get the names as they are.
        "pytest" | "cargo" if to != To::Program && !ids.iter().all(|id| harmless(id)) => None,
        "pytest" => pytest(argv, start, ids, cwd),
        "cargo" => cargo(argv, start, ids),
        _ => None,
    }
}

/// A pattern for exactly these tests, whose suites and name the tool joins with spaces. A report
/// joins them with ` > `, which a name can have too, and then it is there for the tool as well.
fn full_names(ids: &[&str]) -> String {
    let name = |id: &&str| {
        let parts: Vec<String> = id.split(" › ").map(escape).collect();
        format!("^{}$", parts.join("(?: [>›])? "))
    };
    let names: Vec<String> = ids.iter().map(name).collect();
    names.join("|")
}

/// The pattern applies inside the files that the command names.
fn mocha(argv: &[String], rest: &[String], ids: &[&str], to: To) -> Option<Vec<String>> {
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
        vec!["--grep".to_string(), pattern_for(ids, to)?],
    ))
}

/// Node takes options only before the files, so a command with files is left alone.
fn node(argv: &[String], rest: &[String], ids: &[&str], to: To) -> Option<Vec<String>> {
    if !rest.iter().any(|a| a == "--test")
        || rest
            .iter()
            .any(|a| !a.starts_with("--") || a == "--" || a.starts_with("--test-name-pattern"))
    {
        return None;
    }
    // A file that failed as a whole stands under its name, which no test has.
    let a_file = |id: &&str| {
        [".js", ".mjs", ".cjs", ".ts", ".mts", ".cts"]
            .iter()
            .any(|end| id.ends_with(end))
    };
    if ids.iter().any(a_file) {
        return None;
    }
    let mut out = argv.to_vec();
    out.push(format!("--test-name-pattern={}", pattern_for(ids, to)?));
    Some(out)
}

/// What `unittest` prints in place of a test that didn't start. Told to run one, it fails in another
/// way.
const NO_TESTS: [&str; 5] = [
    "_FailedTest",
    "setUpClass",
    "tearDownClass",
    "setUpModule",
    "tearDownModule",
];

/// Always with `-v`, without which it doesn't name the tests that pass.
fn unittest(argv: &[String], rest: &[String], ids: &[&str], to: To) -> Option<Vec<String>> {
    let (m, own) = rest.split_at_checked(2)?;
    if m != ["-m", "unittest"] {
        return None;
    }
    let is_a_test = |id: &&str| !id.split(['.', ' ']).any(|part| NO_TESTS.contains(&part));
    if !ids.iter().all(is_a_test) {
        return None;
    }
    let verbose = |a: &String| matches!(a.as_str(), "-v" | "--verbose");
    let quiet = |a: &String| matches!(a.as_str(), "-q" | "--quiet");
    let known = |a: &String| verbose(a) || matches!(a.as_str(), "-b" | "--buffer");
    let dropped = |a: &String| a == "discover" || quiet(a);
    // With other arguments the names may be seen from another folder. Then all tests, with names.
    if !own.iter().all(|a| known(a) || dropped(a)) || (to == To::Script && own.iter().any(dropped))
    {
        if own.iter().any(|a| verbose(a) || quiet(a) || a == "--") {
            return None;
        }
        let mut out = argv.to_vec();
        out.push("-v".to_string());
        return Some(out);
    }
    let mut out = argv[..argv.len() - own.len()].to_vec();
    out.extend(own.iter().filter(|a| known(a)).cloned());
    if !own.iter().any(verbose) {
        out.push("-v".to_string());
    }
    for id in ids {
        // Without the values of a `subTest`.
        let name = id.split([' ', '(', '[']).next()?.to_string();
        if to != To::Program && !harmless(&name) {
            return None;
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    Some(out)
}

fn vitest_jest(
    argv: &[String],
    start: usize,
    failures: &[Failure],
    ids: &[&str],
    to: To,
) -> Option<Vec<String>> {
    let rest = &argv[start + 1..];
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
    // Without the file of one test, the files of the others would leave it out.
    let files: Option<Vec<&str>> = failures.iter().map(|f| f.file.as_deref()).collect();
    let mut files = files.unwrap_or_default();
    files.sort_unstable();
    files.dedup();
    if to != To::Program && !files.iter().all(|f| harmless(f)) {
        return None;
    }
    let mut extra: Vec<String> = files.into_iter().map(str::to_string).collect();
    // With too many names for one command, or names that a shell must not see, whole files.
    let pattern = pattern_for(ids, to)
        .filter(|p| p.chars().count() < MAX_COMMAND_CHARS / 2 || extra.is_empty());
    if pattern.is_none() && extra.is_empty() {
        return None;
    }
    // Otherwise jest takes a path for a pattern, in which `[id]` is one letter.
    let by_path = "--runTestsByPath";
    if stem(&argv[start]) == "jest" && !extra.is_empty() && !rest.iter().any(|a| a == by_path) {
        extra.insert(0, by_path.to_string());
    }
    if let Some(pattern) = pattern {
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

fn go(argv: &[String], start: usize, ids: &[&str], to: To) -> Option<Vec<String>> {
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
    let pattern = match (&names[..], to) {
        (_, To::Program) => format!("^({})$", names.join("|")),
        ([one], _) if harmless(one) => one.clone(),
        _ => return None,
    };
    let mut out = argv.to_vec();
    out.insert(start + 2, "-run".to_string());
    out.insert(start + 3, pattern);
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
                "auth.+rejects.+expired.+token"
            ])
        );
    }

    #[test]
    fn jest_alternates_several_names_and_stays_before_dashdash() {
        let argv = v(&["jest", "--json", "--", "--ci"]);
        let f = [fail("a › b", None), fail("c", None)];
        let out = select_tests(&argv, &f, Path::new(".")).unwrap();
        let names = "^a(?: [>›])? b$|^c$";
        assert_eq!(out, v(&["jest", "--json", "-t", names, "--", "--ci"]));
    }

    #[test]
    fn vitest_with_its_own_filter_is_not_narrowed() {
        let argv = v(&["vitest", "run", "src/"]);
        assert!(select_tests(&argv, &[fail("a", None)], Path::new(".")).is_none());
    }

    /// No test has the file's name, so node would run none and call the file a success.
    #[test]
    fn node_runs_everything_again_after_a_file_failed_as_a_whole() {
        let argv = v(&["node", "--test"]);
        let f = [fail("a.test.js", Some("a.test.js"))];
        assert_eq!(select_tests(&argv, &f, Path::new(".")), None);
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

    /// Told to run one of these, Python fails in another way, which looked like a pass.
    #[test]
    fn python_names_that_are_no_tests_are_not_selected() {
        let argv = v(&["python", "-m", "unittest"]);
        for id in [
            "unittest.loader._FailedTest.test_shop",
            "test_shop.T.setUpClass",
            "test_shop.setUpModule",
        ] {
            assert!(select_tests(&argv, &[fail(id, None)], Path::new(".")).is_none());
        }
    }

    /// jest reads a path as a pattern, in which `[slug]` is one letter.
    #[test]
    fn jest_gets_its_files_as_paths() {
        let f = [fail("renders", Some("app/[slug]/page.test.tsx"))];
        let out = select_tests(&v(&["jest", "--ci"]), &f, Path::new(".")).unwrap();
        let want = ["--runTestsByPath", "app/[slug]/page.test.tsx", "-t"];
        assert_eq!(out[2..5], v(&want));
    }

    /// A report joins names with ` > `, which can also be part of a name.
    #[test]
    fn a_name_with_a_sign_between_words_matches_itself() {
        let f = [fail("n › 0 is ok", None)];
        let out = select_tests(&v(&["vitest", "run"]), &f, Path::new(".")).unwrap();
        let pattern = regex::Regex::new(out.last().unwrap()).unwrap();
        assert!(pattern.is_match("n > 0 is ok") && pattern.is_match("n 0 is ok"));
        assert!(!pattern.is_match("n 10 is ok"));
    }

    /// npm, npx and `.cmd` files hand their arguments to a shell.
    #[test]
    fn what_a_shell_reads_has_only_harmless_signs() {
        let dir = tempfile::tempdir().unwrap();
        let json = r#"{"scripts":{"test":"vitest run"}}"#;
        std::fs::write(dir.path().join("package.json"), json).unwrap();
        for argv in [
            &["npm", "test"][..],
            &["npx", "vitest", "run"],
            &["C:/tools/vitest.cmd", "run"],
        ] {
            let argv = v(argv);
            let select = |f: &[Failure]| select_tests(&argv, f, dir.path());
            for name in [
                "a; touch pwned",
                "$(id)",
                "a & b | c",
                "%PATH%",
                "'x'",
                "-u",
            ] {
                let out = select(&[fail(name, Some("src/a.test.js"))]).unwrap();
                let harmless = |a: &String| {
                    a.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_./:+@-".contains(c))
                };
                assert!(out[argv.len()..].iter().all(harmless), "{out:?}");
                assert!(!out.last().unwrap().starts_with('-'), "{out:?}");
            }
            for file in ["$(id).test.js", "a b.test.js", "-x.test.js", "a&b.test.js"] {
                assert_eq!(select(&[fail("a", Some(file))]), None, "{file}");
            }
        }
    }

    #[test]
    fn mocha_node_and_unittest_have_filters_too() {
        let here = Path::new(".");
        let f = [fail("shop › adds (1)", Some("test/a.js")), fail("b", None)];
        let out = select_tests(&v(&["mocha", "test/*.js"]), &f, here).unwrap();
        assert_eq!(
            out[2..],
            v(&["--grep", "^shop(?: [>›])? adds \\(1\\)$|^b$"])
        );
        // Through a shell only one name, without the `|`.
        let npx = v(&["npx", "mocha", "test/*.js"]);
        assert!(select_tests(&npx, &f, here).is_none());
        let out = select_tests(&npx, &f[..1], here).unwrap();
        assert_eq!(out[3..], v(&["--grep", "shop.+adds.+1"]));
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
        // The names are seen from another folder: all tests, each with its name.
        let out = select_tests(&argv, &f, here).unwrap();
        assert_eq!(out, [&argv[..], &v(&["-v"])].concat());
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
        let tail = ["a.test.js", "-t", "a.+b"];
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
        let out = select_tests(&v(&["npm", "test"]), &odd, dir.path()).unwrap();
        assert_eq!(out[3..], v(&["a.test.js", "-t", "says.+no"]));
        // Two names would need a `|`, so the file.
        let two = [fail("a", Some("a.test.js")), fail("b", Some("a.test.js"))];
        let out = select_tests(&v(&["npm", "test"]), &two, dir.path()).unwrap();
        assert_eq!(out[3..], v(&["a.test.js"]));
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
