//! The server evaluates conditions that people write in their repos, over file names that anyone who
//! opens a PR chooses. So no condition may use much memory or time, or end the process.

use std::time::{Duration, Instant};

use preci_when::{Change, MAX_EXPRESSION_BYTES, MAX_FILES, MAX_INPUT_BYTES, When};

/// As small as the stack of a server's worker thread.
const STACK: usize = 2 * 1024 * 1024;
/// Without the limits, each of these conditions would take minutes or gigabytes in a debug build.
const SOON: Duration = Duration::from_secs(5);

fn change(files: Vec<String>) -> Change {
    Change {
        repo: "acme/shop".into(),
        branch: "topic".into(),
        files: Some(files),
    }
}

fn many_files() -> Change {
    change((0..MAX_FILES).map(|i| format!("src/f{i}.rs")).collect())
}

/// One name of nearly everything a change may have, and many short ones.
fn large_names() -> Change {
    let mut files: Vec<String> = (1..MAX_FILES).map(|i| format!("f{i}")).collect();
    files.push("a".repeat(MAX_INPUT_BYTES - 4096));
    change(files)
}

/// The answer, and how long it took. A condition that can't be parsed runs the check.
fn ask(text: String, change: Change) -> (bool, Duration) {
    let run = move || {
        let start = Instant::now();
        let holds = When::parse(&text).map_or(true, |when| when.holds(&change));
        (holds, start.elapsed())
    };
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(run);
    thread.unwrap().join().unwrap()
}

#[test]
fn deep_nesting_does_not_end_the_process() {
    let fill = |open: &str, middle: &str, close: &str| {
        let times = (MAX_EXPRESSION_BYTES - middle.len()) / (open.len() + close.len());
        format!("{}{middle}{}", open.repeat(times), close.repeat(times))
    };
    for text in [
        fill("(", "false", ")"),
        fill("[", "false", "]"),
        fill("!", "true", ""),
        fill("-", "1", ""),
        fill("{1:", "false", "}"),
        fill("false?1:", "false", ""),
        fill("", "files", "[0]"),
        fill("", "branch", ".a"),
        fill("", "false", "||false"),
        fill("", "1", "+1"),
        fill("size(", "branch", ")"),
        fill("[1].all(a,", "true", ")"),
    ] {
        let start: String = text.chars().take(20).collect();
        let (_, took) = ask(text, many_files());
        assert!(took < SOON, "{took:?}: {start}");
    }
}

#[test]
fn a_condition_that_builds_large_values_runs_the_check() {
    let last = "files[size(files) - 1]";
    // The long name sorts first or last, so both ends are used.
    for text in [
        "files.map(f, files[0] + files[0] + files[0]).size() == 0".to_string(),
        format!("files.map(f, {last} + {last} + {last}).size() == 0"),
        format!(
            "[{last} + files[0]]{}.map(a, files.map(f, a)).size() == 0",
            ".map(a, a + a)".repeat(3)
        ),
        "files.map(a, files.map(b, a + b)).size() == 0".to_string(),
    ] {
        let (holds, took) = ask(text.clone(), large_names());
        assert!(holds, "{text}");
        assert!(took < SOON, "{took:?}: {text}");
    }
}

#[test]
fn a_regex_that_is_dear_to_build_runs_the_check() {
    for text in [
        r#"files.exists(f, f.matches("(a{200}){100}"))"#.to_string(),
        r#"files.exists(f, f.matches("(\\w{30}){10}"))"#.to_string(),
        vec![r#"files.exists(f, f.matches("\\w{40}x"))"#; 40].join("||"),
        (0..40)
            .map(|i| format!(r#"files.exists(f, f.matches("\\w{{4}}{i}"))"#))
            .collect::<Vec<_>>()
            .join("||"),
    ] {
        let (holds, took) = ask(text.clone(), many_files());
        assert!(holds, "{text}");
        assert!(took < SOON, "{took:?}: {text}");
    }
}

/// Whoever opens the PR would choose the pattern then.
#[test]
fn a_regex_has_to_be_written_out() {
    for text in [
        "branch.matches(files[0])",
        "files.exists(f, 'x'.matches(f))",
        "branch.matches('a' + 'b')",
    ] {
        let error = When::parse(text).err().expect(text).to_string();
        assert!(error.contains("matches"), "{error}");
    }
}

/// Limits that nobody meets by accident: long paths, the most files, and several patterns.
#[test]
fn ordinary_conditions_on_a_large_change_are_answered() {
    let path = |i: usize| {
        format!(
            "packages/some-service-{i}/src/{}/index.ts",
            "part/".repeat(12)
        )
    };
    let large = change((0..MAX_FILES).map(path).collect());
    let ten = (0..10)
        .map(|i| format!(r#"files.exists(f, f.matches("^services/p{i}/.*[.](py|ts)$"))"#))
        .collect::<Vec<_>>()
        .join(" || ");
    for text in [
        ten.as_str(),
        r#"files.filter(f, f.startsWith("docs/")).map(f, f + "!").size() > 0"#,
        r#"!files.all(f, f.endsWith(".ts") || f in ["README.md", "LICENSE"])"#,
        r#"repo == "acme/other" || branch.startsWith("release/")"#,
    ] {
        let (holds, took) = ask(text.into(), large.clone());
        assert!(!holds, "{text}: {took:?}");
    }
    // `\w` knows every alphabet, so it is a large regex.
    let (holds, _) = ask(
        r#"files.exists(f, f.matches("^\\w+[.]md$"))"#.into(),
        change((0..20).map(path).collect()),
    );
    assert!(!holds);
}

/// Found in review: the regex was built again for each file, which took 29 s in a release build.
#[test]
fn no_condition_takes_long() {
    let regex = r#"files.all(f, !f.matches("(\\pL{40}){20}x"))"#;
    let scan = r#"files.all(a, files.exists(b, b.contains("ab") || b.contains("ac") || b.contains("ad")) || true)"#;
    for text in [
        regex.to_string(),
        vec![regex; 40].join(" && "),
        vec![scan; 20].join(" && "),
    ] {
        assert!(text.len() <= MAX_EXPRESSION_BYTES);
        for change in [many_files(), large_names()] {
            let (holds, took) = ask(text.clone(), change);
            assert!(holds, "{text}");
            assert!(took < SOON, "{took:?}: {text}");
        }
    }
}

/// Large regexes that are let through, in a loop over all files.
#[test]
fn a_regex_is_built_once() {
    for text in [
        r#"files.exists(f, f.matches("^\\w{3}[.]md$"))"#,
        r#"files.exists(f, f.matches("(a{200}){20}"))"#,
    ] {
        let (holds, took) = ask(text.into(), many_files());
        assert!(!holds, "{text}");
        assert!(took < SOON, "{took:?}: {text}");
    }
}

#[test]
fn both_ways_to_write_matches_give_the_same_answer() {
    let c = change(vec!["docs/a.md".into(), "x".into()]);
    let holds = |text: &str| When::parse(text).unwrap().holds(&c);
    for (pattern, found) in [("[.]md$", true), ("[.]rs$", false)] {
        assert_eq!(
            holds(&format!("files.exists(f, f.matches('{pattern}'))")),
            found
        );
        assert_eq!(
            holds(&format!("files.exists(f, matches(f, '{pattern}'))")),
            found
        );
    }
    // Several patterns keep their own numbers.
    assert!(!holds("branch.matches('^top') && branch.matches('^x')"));
    assert!(holds("branch.matches('^x') || branch.matches('^top')"));
}
