use std::time::Duration;

use preci_core::config::{Mode, Where, json_schema, parse_config};

const SPEC_EXAMPLE: &str = r#"
version: 1
checks:
  lint:
    run: ["npm", "run", "lint", "--", "-f", "json", "-o", ".preci/out/eslint.json"]
    report: { format: eslint-json, path: .preci/out/eslint.json }
    paths: ["src/**", "*.config.*"]
  typecheck:
    run: ["npx", "tsc", "--noEmit", "--pretty", "false"]
    parser: tsc
  test:
    run: ["npx", "vitest", "run", "--reporter=junit", "--outputFile=.preci/out/junit.xml"]
    report: { format: junit, path: .preci/out/junit.xml }
    depends_on: [typecheck]
    timeout: 15m
    rerun_failed: 1          # used for flaky detection
  e2e:
    run: ["npm", "run", "e2e"]
    where: remote            # never run locally; left to hosted CI
triggers: [push, pr]         # agent events that start a run
mode: block                  # block | warn | async
"#;

#[test]
fn parses_spec_example() {
    let cfg = parse_config(SPEC_EXAMPLE).expect("spec example parses");
    assert_eq!(cfg.version, 1);
    assert_eq!(cfg.checks["test"].depends_on, vec!["typecheck"]);
    assert_eq!(
        cfg.checks["test"].timeout,
        Some(Duration::from_secs(15 * 60))
    );
    assert_eq!(cfg.checks["e2e"].r#where, Where::Remote);
    assert_eq!(cfg.mode, Mode::Block);
}

#[test]
fn defaults_follow_the_brief() {
    let cfg = parse_config(SPEC_EXAMPLE).expect("spec example parses");
    // required defaults to true; rerun_failed defaults to 1 for tests, 0 otherwise.
    assert!(cfg.checks["lint"].required);
    assert_eq!(cfg.checks["lint"].rerun_failed, 0);
    assert_eq!(cfg.checks["e2e"].rerun_failed, 0);
    let yaml = "version: 1\nchecks:\n  t: {run: [x], kind: test}\n  u: {run: [x], kind: test, rerun_failed: 3}\n";
    let cfg = parse_config(yaml).expect("parses");
    assert_eq!(cfg.checks["t"].rerun_failed, 1);
    assert_eq!(cfg.checks["u"].rerun_failed, 3);
}

#[test]
fn unknown_field_error_has_line() {
    let err = parse_config("checks: {t: {rn: [x]}}").expect_err("rn is not a field");
    let msg = err.to_string();
    assert!(msg.contains("line 1"), "message was: {msg}");
    assert!(msg.contains("rn"), "message was: {msg}");
}

#[test]
fn schema_matches_committed_file() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/preci.schema.json");
    let generated = json_schema();
    if std::env::var("PRECI_BLESS").is_ok_and(|v| v == "1") {
        let mut text = serde_json::to_string_pretty(&generated).expect("serialize schema");
        text.push('\n');
        std::fs::write(&path, text).expect("write schema");
    }
    let committed: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&path).expect("schema file exists; run with PRECI_BLESS=1"),
    )
    .expect("schema file is JSON");
    assert_eq!(
        generated, committed,
        "schema is stale; regenerate with PRECI_BLESS=1"
    );
}

#[test]
fn guard_follows_mode_when_it_is_not_set() {
    use preci_core::config::GuardMode;
    let guard = |settings: &str| {
        parse_config(&format!("version: 1\n{settings}"))
            .expect("parses")
            .guard
    };
    assert_eq!(guard(""), GuardMode::Block);
    assert_eq!(guard("mode: block\n"), GuardMode::Block);
    assert_eq!(guard("mode: warn\n"), GuardMode::Warn);
    assert_eq!(guard("mode: async\n"), GuardMode::Warn);
    assert_eq!(guard("mode: block\nguard: warn\n"), GuardMode::Warn);
    assert_eq!(guard("mode: warn\nguard: block\n"), GuardMode::Block);
    let err = parse_config("guard: async\n").expect_err("not a guard value");
    assert!(err.to_string().contains("async"), "{err}");
}

fn error_of(yaml: &str) -> String {
    parse_config(yaml).expect_err(yaml).to_string()
}

#[test]
fn a_glob_that_does_not_compile_is_a_config_error() {
    let msg = error_of("checks: {web: {run: [x], paths: [\"ok/**\", \"src/{a\"]}}");
    assert!(msg.contains("`web`") && msg.contains("`src/{a`"), "{msg}");
}

#[test]
fn checks_that_wait_for_each_other_are_a_config_error() {
    let msg = error_of(
        "checks: {free: {run: [x]}, late: {run: [x], depends_on: [a]}, a: {run: [x], depends_on: [free, b]}, b: {run: [x], depends_on: [a]}}",
    );
    assert!(msg.contains("`a`") && msg.contains("`b`"), "{msg}");
    assert!(!msg.contains("`late`") && !msg.contains("`free`"), "{msg}");
    let msg = error_of("checks: {a: {run: [x], depends_on: [a]}}");
    assert!(msg.contains("`a` depends on itself"), "{msg}");
}

#[test]
fn a_cycle_is_found_in_a_file_with_an_org_and_in_the_config_that_runs() {
    let org = "org: {server: \"https://p.example.com\", bundle_keys: [\"ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"]}\n";
    let msg = error_of(&format!(
        "{org}checks: {{a: {{run: [x], depends_on: [b]}}, b: {{run: [x], depends_on: [a]}}}}"
    ));
    assert!(msg.contains("`a`") && msg.contains("`b`"), "{msg}");
    // A dependency that only the policy defines is fine here; the merged config is checked later.
    let mut config = parse_config(&format!(
        "{org}checks: {{a: {{run: [x], depends_on: [b]}}}}"
    ))
    .unwrap();
    let mut b = config.checks["a"].clone();
    b.depends_on = vec!["a".into()];
    config.checks.insert("b".into(), b);
    assert!(config.check_names().is_err());
}

#[test]
fn the_same_name_twice_is_a_config_error() {
    for (yaml, name) in [
        ("checks:\n  a: {run: [x]}\n  a: {run: [y]}\n", "`a`"),
        (
            "checks:\n  a: {run: [x], env: {CI: '1', CI: '0'}}\n",
            "`CI`",
        ),
    ] {
        let err = parse_config(yaml).expect_err(yaml);
        assert!(
            err.message.contains(name) && err.message.contains("twice"),
            "{err}"
        );
        assert!(err.line.is_some(), "{err}");
    }
}

#[test]
fn a_check_may_name_its_fix() {
    let config =
        parse_config("checks: {f: {run: [fmt, --check], fix: [fmt]}, g: {run: [x]}}").unwrap();
    assert_eq!(config.checks["f"].fix, Some(vec!["fmt".to_string()]));
    assert_eq!(config.checks["g"].fix, None);
    let shell = parse_config("checks: {f: {run: a && b, shell: true, fix: a && c}}").unwrap();
    assert_eq!(shell.checks["f"].fix, Some(vec!["a && c".to_string()]));
    // Old approvals and signatures are over this text.
    let text = serde_json::to_string(&config.checks["g"]).unwrap();
    assert!(!text.contains("fix"), "{text}");
}

#[test]
fn a_fix_that_cannot_work_is_a_config_error() {
    for (yaml, part) in [
        ("checks: {f: {run: [x], fix: fmt .}}", "list"),
        ("checks: {f: {run: [x], fix: []}}", "empty"),
        ("checks: {f: {run: [x], kind: test, fix: [y]}}", "test"),
        ("checks: {f: {run: [x], where: remote, fix: [y]}}", "remote"),
    ] {
        let msg = error_of(yaml);
        assert!(
            msg.contains("`f`") && msg.contains("`fix`") && msg.contains(part),
            "{yaml}: {msg}"
        );
    }
}

/// What preci may write or delete is inside the repo, read the same way on every system, but for
/// the names that only Windows reads another way.
#[test]
fn paths_that_preci_writes_stay_in_the_repo() {
    use preci_core::inside::why_outside;
    use std::path::Path;
    let outside = |base: Option<&str>, path: &str| {
        why_outside(base.map(Path::new), Path::new(path)).is_some()
    };
    for path in [
        "..",
        "../a.xml",
        "a/../../b.xml",
        "/etc/x",
        "\\\\host\\share\\x",
        "\\\\?\\C:\\x",
    ] {
        assert!(outside(None, path), "{path}");
    }
    for path in [".preci/out/a.xml", "./a.xml", "a/../b.xml", "nulls.xml"] {
        assert!(!outside(None, path), "{path}");
    }
    for path in ["C:x", "NUL", "com\u{b9}", "out/aux.xml", "a:b", "x./y"] {
        assert_eq!(outside(None, path), cfg!(windows), "{path}");
    }
    // Counted from `cwd`.
    assert!(!outside(Some("web"), "../out/a.xml"));
    assert!(outside(Some("web"), "../../a.xml"));
}

/// Only "there is nothing" counts as nothing. A name that can't be looked at is refused.
#[test]
fn a_path_that_can_not_be_looked_at_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let name = match cfg!(windows) {
        true => "a<b".to_string(),
        false => "a".repeat(300),
    };
    let path = std::path::PathBuf::from(format!("{name}/x.xml"));
    let said = preci_core::inside::resolve(dir.path(), None, &path);
    assert_eq!(said, Err("can't be looked at"));
}

#[test]
fn pass_env_takes_names_only() {
    let with = |list: &str| {
        let yml = format!("pass_env: {list}\nchecks: {{ a: {{ run: [x] }} }}\n");
        parse_config(&yml).map(|config| config.pass_env)
    };
    assert_eq!(
        with("[NPM_TOKEN, B, NPM_TOKEN]").unwrap(),
        ["NPM_TOKEN", "B"]
    );
    assert!(with("[]").unwrap().is_empty());
    for bad in ["[\"\"]", "[\"A B\"]", "[\"$TOKEN\"]"] {
        let why = with(bad).unwrap_err().to_string();
        assert!(why.contains("not the name of a variable"), "{why}");
    }
    // Somebody may have put the secret there, so the message doesn't repeat it.
    let why = with("[\"TOKEN=s3cret\"]").unwrap_err().to_string();
    assert!(
        why.contains("only the name") && !why.contains("s3cret"),
        "{why}"
    );
}
