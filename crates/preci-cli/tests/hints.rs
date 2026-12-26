//! Every command preci tells the user to run must be one that works. Hints are taken from real
//! output and from the message texts in the source, and parsed with preci's own command line.

use std::path::{Path, PathBuf};

use clap::{CommandFactory, Parser};
use preci_cli::cmd::{Cli, Commands};
use preci_core::config::{CheckKind, GuardMode};
use preci_core::report::{
    CheckResult, CheckStatus, Compliance, Failure, GuardFlag, GuardRule, NotStarted, Novelty,
    RunId, RunReport,
};
use preci_digest::{render_agent, render_human};
use preci_testkit::{fake_tool_path, fixture};

/// Split a command the way a POSIX shell does, for the quoting preci uses. Panics on what a
/// shell would expand, because a hint must mean the same when it is pasted.
fn shell_split(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    for c in command.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('"') if matches!(c, '$' | '`' | '\\') => panic!("{c} would expand: {command}"),
            Some(_) => word.get_or_insert_default().push(c),
            None if c == '"' || c == '\'' => {
                word.get_or_insert_default();
                quote = Some(c);
            }
            None if c.is_whitespace() => words.extend(word.take()),
            None if "$`\\|&;<>()*?#~".contains(c) => panic!("{c} is not quoted: {command}"),
            None => word.get_or_insert_default().push(c),
        }
    }
    assert!(quote.is_none(), "unbalanced quotes: {command}");
    words.extend(word);
    words
}

fn assert_parses(command: &str, context: &str) -> Cli {
    Cli::try_parse_from(shell_split(command))
        .unwrap_or_else(|e| panic!("`{command}` does not work: {e}\nfrom: {context}"))
}

/// The commands on the last line of a digest or human view: `more: preci a   |  preci b`.
fn last_line_hints(text: &str) -> Vec<String> {
    let last = text.trim_end().lines().last().unwrap();
    last.split("   |  ")
        .filter_map(|part| Some(part[part.find("preci ")?..].to_string()))
        .collect()
}

fn failure(check: &str, id: Option<&str>, message: &str) -> Failure {
    Failure {
        check: check.into(),
        kind: CheckKind::Test,
        test_id: id.map(Into::into),
        file: None,
        line: None,
        message: message.into(),
        detail: None,
        log_lines: Some((3, 9)),
        novelty: Novelty::New,
        fingerprint: "f".into(),
    }
}

fn check(name: &str, status: CheckStatus, failures: Vec<Failure>) -> CheckResult {
    CheckResult {
        name: name.into(),
        status,
        duration_ms: 1,
        exit_code: Some(1),
        log_path: PathBuf::from("x.log"),
        failures,
        tests_run: None,
        not_started: None,
        eval: None,
        quarantined: vec![],
        on_base: None,
        central: false,
        quarantine_ends: Default::default(),
        ran_on: None,
        fixable: false,
        resources: None,
    }
}

fn report(checks: Vec<CheckResult>) -> RunReport {
    RunReport {
        id: RunId("r_0000beef".into()),
        commit: "c".into(),
        base: None,
        started_at: "2026-12-21T10:00:00Z".into(),
        duration_ms: 1,
        checks,
        guard: vec![],
        approved: vec![],
        changed_during_run: Default::default(),
        guard_mode: GuardMode::Warn,
        mode: None,
        compliance: Compliance::Unknown,
        config_hash: "h".into(),
        on_no_resources: Default::default(),
        off: vec![],
        shared_missing: None,
        checks_change: None,
        partial: false,
        checks_chosen: Default::default(),
        checks_notes: Vec::new(),
        worktree: None,
        tree: None,
        open_changes: None,
        tree_after: None,
        clean: false,
        own_notes: Vec::new(),
        tests_not_compared: None,
        base_pushed: false,
        hosted: Vec::new(),
    }
}

fn flag() -> GuardFlag {
    GuardFlag {
        rule: GuardRule::SkipMarkerAdded,
        file: Some("a.test.ts".into()),
        line: Some(3),
        message: "a.test.ts:3 now skips a test".into(),
    }
}

/// One report per shape the renderers treat differently, with awkward names and messages.
fn reports() -> Vec<RunReport> {
    let mut all = Vec::new();
    for guard_mode in [GuardMode::Warn, GuardMode::Block] {
        let mut r = report(vec![check("test", CheckStatus::Passed, vec![])]);
        r.guard = vec![flag()];
        r.guard_mode = guard_mode;
        all.push(r);
    }
    let mut approved = report(vec![check("test", CheckStatus::Passed, vec![])]);
    approved.approved = vec![flag()];
    all.push(approved);
    let names = [
        "test",
        "unit tests",
        "build (linux)",
        "a|b",
        "$HOME",
        "it's",
        "a \"b\" $c",
        "-x",
        "a,b",
        "a-very-long-check-name-that-goes-on-for-more-than-forty-characters",
    ];
    for name in names {
        all.push(report(vec![check(name, CheckStatus::Failed, vec![])]));
        let one = failure(name, Some("suite › does it"), "boom");
        all.push(report(vec![check(name, CheckStatus::Failed, vec![one])]));
        let many: Vec<Failure> = (0..300)
            .map(|i| failure(name, Some(&format!("suite › case number {i}")), "boom"))
            .collect();
        all.push(report(vec![check(name, CheckStatus::Failed, many)]));
        let mut absent = check(name, CheckStatus::Failed, vec![]);
        absent.not_started = Some(NotStarted::not_installed("vitest"));
        all.push(report(vec![absent]));
    }
    for message in [
        "expected \"$x\" to be `y`",
        "--- FAIL: TestX (0.00s)",
        "\"\"",
        "C:\\src\\a.c: error",
        "don't panic!",
    ] {
        let f = failure("test", None, message);
        all.push(report(vec![check("test", CheckStatus::Failed, vec![f])]));
    }
    all
}

#[test]
fn the_last_line_of_every_digest_is_a_command_that_works() {
    for r in reports() {
        for text in [render_agent(&r), render_human(&r, false)] {
            let hints = last_line_hints(&text);
            if hints.is_empty() {
                assert!(text.trim_end().ends_with("git push"), "{text}");
            }
            for hint in hints {
                assert_parses(&hint, &text);
            }
        }
    }
}

#[test]
fn a_hinted_check_name_reaches_the_command_unchanged() {
    for name in ["unit tests", "build (linux)", "it's", "$HOME", "-x"] {
        let r = report(vec![check(name, CheckStatus::Failed, vec![])]);
        let text = render_human(&r, false);
        let hint = last_line_hints(&text).remove(0);
        match assert_parses(&hint, &text).command {
            Some(Commands::Log(args)) => assert_eq!(args.check, name),
            other => panic!("{hint}: {other:?}"),
        }
    }
}

/// `preci …` commands written in backticks or after a colon in the message texts of the source.
/// Placeholders such as `{id}` and `<part>` stand for a value.
fn source_hints() -> Vec<(String, String)> {
    let mut found = Vec::new();
    let commands: Vec<String> = Cli::command()
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(crates)
        .unwrap()
        .map(|e| e.unwrap().path().join("src"))
        .collect();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            for (n, line) in text.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                let at = format!("{}:{}", path.display(), n + 1);
                let line = line.replace("\\\"", "\"");
                let ticks = line.split('`').skip(1).step_by(2).map(str::to_string);
                let colons = line
                    .split(": preci ")
                    .skip(1)
                    // Prose can have ": preci reran the check"; a command names a subcommand.
                    .filter(|rest| {
                        let first = rest.split(|c: char| !c.is_ascii_lowercase()).next();
                        commands.iter().any(|c| Some(c.as_str()) == first)
                    })
                    .map(|rest| {
                        let end = rest.find(['\\', '`', '}']).filter(|_| !rest.contains('{'));
                        let end = end.or_else(|| rest.rfind('"')).unwrap_or(rest.len());
                        // Two hints on one line are both checked by the digest test.
                        let one = rest[..end].split("   |").next().unwrap_or_default();
                        format!("preci {}", one.trim_end_matches(['.', ',']))
                    });
                found.extend(
                    ticks
                        .chain(colons)
                        // Not commands to run as they are: piping with no arguments, and the
                        // start of a digest.
                        .filter(|c| c.starts_with("preci "))
                        .filter(|c| !["preci | cat", "preci ✗"].contains(&c.as_str()))
                        .map(|c| (c, at.clone())),
                );
            }
        }
    }
    found
}

/// Put a value where a placeholder is.
fn fill(command: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in command.chars() {
        match c {
            '{' | '<' => inside = true,
            '}' | '>' if inside => {
                inside = false;
                out.push('1');
            }
            c if !inside => out.push(c),
            _ => {}
        }
    }
    out
}

#[test]
fn every_command_in_a_message_text_works() {
    let hints = source_hints();
    assert!(hints.len() > 100, "only {} hints found", hints.len());
    for wanted in ["preci doctor", "preci run --detach"] {
        assert!(hints.iter().any(|(h, _)| h == wanted), "{wanted}");
    }
    let bad: Vec<String> = hints
        .iter()
        .filter(|(h, _)| match Cli::try_parse_from(shell_split(&fill(h))) {
            // `preci run` only parses a command to refuse it.
            Ok(cli) => matches!(cli.command, Some(Commands::Run(args)) if !args.command.is_empty()),
            Err(_) => true,
        })
        .map(|(h, at)| format!("{h}   ({at})"))
        .collect();
    assert!(bad.is_empty(), "these do not work:\n{}", bad.join("\n"));
}

/// The command itself, not only its shape: run what a guard-only digest suggests.
#[test]
fn the_hint_of_a_guard_only_run_can_be_run() {
    let fx = fixture("empty");
    let config = tempfile::tempdir().unwrap();
    let preci = |args: &[String]| {
        preci_testkit::preci_command()
            .args(args)
            .current_dir(fx.dir.path())
            .env("PRECI_CONFIG_DIR", config.path())
            .output()
            .unwrap()
    };
    let tool = serde_json::to_string(&fake_tool_path().to_string_lossy().replace('\\', "/"));
    // `.preci.yml` is itself protected, and edited here: that is the guard flag.
    let checks = format!(
        "version: 1\nguard: warn\nchecks:\n  c:\n    run: [{}]\n",
        tool.unwrap()
    );
    fx.write(".preci.yml", &checks);
    for args in [&["add", "-A"][..], &["commit", "-q", "-m", "checks"]] {
        let mut git = preci_testkit::sandboxed("git");
        let done = git.args(args).current_dir(fx.dir.path()).status().unwrap();
        assert!(done.success(), "git {args:?}");
    }
    fx.write(".preci.yml", &format!("{checks}    timeout: 60s\n"));
    let run = preci(&["run".into(), "--agent".into()]);
    let text = String::from_utf8_lossy(&run.stdout).into_owned();
    assert!(text.contains("⚠ guard:"), "{text}");
    for hint in last_line_hints(&text) {
        let out = preci(&shell_split(&hint)[1..]);
        assert!(out.status.success(), "{hint}: {out:?}");
    }
}
