use std::time::{Duration, Instant};

use preci_core::config::parse_config;
use preci_when::{Change, MAX_EXPRESSION_BYTES, MAX_FILES, MAX_INPUT_BYTES, When, problems};

fn change(files: &[&str]) -> Change {
    Change {
        repo: "acme/shop".into(),
        branch: "release/1".into(),
        files: Some(files.iter().map(|f| f.to_string()).collect()),
    }
}

fn holds(text: &str, change: &Change) -> bool {
    When::parse(text).unwrap().holds(change)
}

fn many_files() -> Change {
    Change {
        files: Some((0..MAX_FILES).map(|i| format!("src/f{i}.rs")).collect()),
        ..change(&[])
    }
}

#[test]
fn files_exists_matches() {
    let text = r#"files.exists(f, f.startsWith("ml/"))"#;
    assert!(holds(text, &change(&["README.md", "ml/train.py"])));
    assert!(!holds(text, &change(&["README.md"])));
    assert!(!holds(text, &change(&[])));
}

#[test]
fn branch_and_repo_are_available() {
    let c = change(&["a"]);
    assert!(holds(r#"branch.startsWith("release/")"#, &c));
    assert!(holds(r#"repo == "acme/shop""#, &c));
    assert!(!holds(r#"branch == "main" || repo == "other""#, &c));
}

#[test]
fn broken_condition_runs_the_check() {
    let c = change(&["a"]);
    for text in [
        r#"files[5] == "x""#,
        r#"files[5] == "x" || false"#,
        "1 / 0 == 1",
        r#"branch > 1"#,
        r#""a".matches("(")"#,
        "size(files)",
        r#""yes""#,
        "files",
        "null",
    ] {
        assert!(holds(text, &c), "{text}");
    }
}

#[test]
fn unknown_file_list_runs_the_check() {
    let c = Change {
        files: None,
        ..change(&[])
    };
    assert!(holds("false", &c));
    assert!(holds(r#"files.exists(f, f == "x")"#, &c));
}

#[test]
fn more_than_max_files_runs_the_check() {
    let mut c = many_files();
    assert!(!holds("false", &c));
    c.files.as_mut().unwrap().push("one/more".into());
    assert!(holds("false", &c));
}

/// Each of these is false when it runs to the end, so `true` shows that a limit stopped it.
#[test]
fn endless_condition_stops() {
    let c = many_files();
    for text in [
        r#"!files.all(a, files.all(b, files.all(c, c != "")))"#,
        r#"!files.all(a, files.all(b, files.all(c, c != ""))) && true"#,
    ] {
        let when = When::parse(text).unwrap();
        let start = Instant::now();
        assert!(when.holds(&c), "{text}");
        let took = start.elapsed();
        assert!(when.stopped_by_iteration_limit(&c), "{text}");
        assert!(took < Duration::from_millis(200), "{took:?}: {text}");
    }
}

#[test]
fn a_nested_loop_inside_the_limit_is_answered() {
    let mut c = many_files();
    c.files.as_mut().unwrap().truncate(50);
    assert!(!holds(r#"!files.all(a, files.all(b, b != ""))"#, &c));
}

/// The kinds of condition a repo writes, on the largest change that is still evaluated.
#[test]
fn real_conditions_on_a_large_change_stay_inside_the_limit() {
    let c = many_files();
    let ten_paths = (0..10)
        .map(|i| format!(r#"files.exists(f, f.startsWith("p{i}/"))"#))
        .collect::<Vec<_>>()
        .join(" || ");
    for text in [
        ten_paths.as_str(),
        r#"files.exists(f, f.matches("^ml/.*[.]py$")) || branch.startsWith("release/x")"#,
        r#"!files.all(f, f.endsWith(".rs"))"#,
        r#"files.filter(f, f.startsWith("docs/")).map(f, f).size() > 0"#,
    ] {
        let when = When::parse(text).unwrap();
        assert!(!when.holds(&c), "{text}");
        assert!(!when.stopped_by_iteration_limit(&c), "{text}");
    }
}

/// Thousands of files are more than any forge lists, so nothing is evaluated.
#[test]
fn thousands_of_files_run_the_check() {
    let c = Change {
        files: Some((0..5000).map(|i| format!("src/f{i}.rs")).collect()),
        ..change(&[])
    };
    let when = When::parse("false").unwrap();
    assert!(when.holds(&c));
    assert!(!when.stopped_by_iteration_limit(&c));
}

/// The regex engine does not backtrack, so the classic bad pattern is answered at once.
#[test]
fn a_backtracking_regex_stays_fast() {
    let name = format!("{}!", "a".repeat(50_000));
    let c = change(&[&name]);
    let start = Instant::now();
    assert!(!holds(r#"files.exists(f, f.matches("^(a+)+$"))"#, &c));
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_regex_too_big_to_compile_runs_the_check() {
    assert!(holds(
        r#"branch.matches("a{1000}{1000}{1000}")"#,
        &change(&["a"])
    ));
}

#[test]
fn a_regex_in_a_nested_loop_is_a_problem() {
    assert!(When::parse(r#"files.exists(a, files.exists(b, b.matches("x")))"#).is_err());
    assert!(When::parse(r#"files.exists(a, a.matches("x"))"#).is_ok());
}

#[test]
fn a_value_that_could_grow_without_end_is_a_problem() {
    let doubling = format!(r#"["aaaaaaaa"]{}.size() == 0"#, ".map(a, a + a)".repeat(40));
    assert!(When::parse(&doubling).is_err());
    let nesting = format!("[files]{}.size() == 0", ".map(a, [a, a])".repeat(40));
    assert!(When::parse(&nesting).is_err());
}

#[test]
fn many_exists_are_allowed() {
    let text = vec![r#"files.exists(f, f.startsWith("ml/"))"#; 20].join(" || ");
    assert!(holds(&text, &change(&["ml/a"])));
}

#[test]
fn a_long_expression_is_a_problem() {
    let long = format!(r#"branch == "{}""#, "a".repeat(MAX_EXPRESSION_BYTES));
    assert!(When::parse(&long).is_err());
}

#[test]
fn a_large_input_runs_the_check() {
    let name = "a".repeat(MAX_INPUT_BYTES);
    assert!(holds("false", &change(&[&name])));
}

#[test]
fn unknown_variable_is_a_problem() {
    for text in [
        "branhc == 'main'",
        "files.exists(f, g == 'x')",
        "nope(files)",
        "files.nope()",
        "false && secrets",
    ] {
        assert!(When::parse(text).is_err(), "{text}");
    }
    let message = When::parse("branhc == 'main'").err().unwrap().to_string();
    assert!(message.contains("branhc"), "{message}");
}

#[test]
fn known_names_are_not_problems() {
    for text in [
        "size(files) > 0 && files.map(f, f + '!').filter(f, f.endsWith('!')).size() > 0",
        "files.exists_one(f, f.contains('a')) || !(repo in ['x', 'y'])",
        "type(branch) == string && (size(files) > 1 ? files[0] : branch) != ''",
    ] {
        When::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
    }
}

#[test]
fn syntax_error_names_the_check() {
    let config = parse_config(
        "version: 1\nchecks:\n  ok: {run: [x], when: \"branch == 'main'\"}\n  ml: {run: [x], when: \"files.exists(\"}\n  plain: {run: [x]}\n",
    )
    .unwrap();
    let found = problems(&config);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("`ml`"), "{found:?}");
}

#[test]
fn same_answer_for_any_file_order() {
    for text in [
        r#"files[0] == "a""#,
        r#"files.exists(f, f == "a" || f[9] == "x")"#,
        r#"files.all(f, f != "b")"#,
        r#"files.map(f, f) == ["a", "b", "c"]"#,
    ] {
        assert_eq!(
            holds(text, &change(&["a", "b", "c"])),
            holds(text, &change(&["c", "a", "b"])),
            "{text}"
        );
    }
}

#[test]
fn condition_cannot_read_the_environment() {
    for text in [
        "env.PATH != ''",
        "getenv('PATH') != ''",
        "PATH != ''",
        "HOME != ''",
    ] {
        assert!(When::parse(text).is_err(), "{text}");
    }
}
