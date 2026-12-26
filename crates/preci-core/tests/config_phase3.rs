//! Phase 3 additions to `.preci.yml`: `kind: eval`, `where: host` and `when`.

use std::collections::BTreeMap;
use std::time::Duration;

use preci_core::config::{
    Budget, CheckKind, Config, EvalSpec, EvalTool, HostReq, OnInconclusive, Price, Where,
    parse_config,
};
use preci_core::hash::canonical_hash;
use preci_core::policy::{PolicySet, effective};
use preci_core::repo_name::RepoName;
use preci_core::report::EvalVerdict;

/// The same file as in `config_phase2.rs`: it uses every Phase 1 field.
const PHASE1_YAML: &str = r#"
version: 1
checks:
  lint:
    run: ["npm", "run", "lint"]
    report: { format: eslint-json, path: .preci/out/eslint.json }
    paths: ["src/**", "*.config.*"]
    required: false
    kind: lint
  typecheck:
    run: ["npx", "tsc", "--noEmit"]
    parser: tsc
  test:
    run: "npm test -- --run"
    shell: true
    cwd: web
    env: { CI: "1" }
    depends_on: [typecheck]
    timeout: 15m
    os: [linux, windows]
    kind: test
  e2e:
    run: ["npm", "run", "e2e"]
    where: remote
triggers: [push]
mode: block
guard: warn
"#;

const ORG_YAML: &str = r#"
org:
  server: https://preci.acme.test
  bundle_keys: ["ed25519:11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo="]
setup: ["npm ci"]
hosted:
  - { id: ci.yml/test, leg: windows-latest, name: test (windows-latest), os: windows, toolchain: { node: "22" } }
checks:
  test: { run: [npm, test], kind: test, timeout: 90s, replaces: [ci.yml/test] }
  e2e: { run: [npm, run, e2e], where: remote, required: false }
"#;

const POLICY: &str = r#"
name: acme
allow: [[npm]]
stage: enforce
protected: ["ci/**"]
checks:
  lint: { run: [npm, run, lint], kind: lint }
"#;

const ORG: &str = "org: { server: \"https://preci.acme.test\", bundle_keys: [\"ed25519:11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=\"] }\n";

fn parse(yaml: &str) -> Config {
    parse_config(yaml).unwrap_or_else(|e| panic!("{e}\n{yaml}"))
}

fn error(yaml: &str) -> String {
    parse_config(yaml).expect_err(yaml).to_string()
}

/// A file whose one check, `answers`, has this `eval` block.
fn eval_yaml(block: &str) -> String {
    format!("checks:\n  answers: {{ run: [npx, promptfoo, eval], kind: eval, eval: {block} }}\n")
}

fn eval_spec(block: &str) -> EvalSpec {
    let mut config = parse(&eval_yaml(block));
    let check = config.checks.swap_remove("answers").expect("is defined");
    check.eval.expect("has an eval block")
}

/// The literals were captured on 2148688, before the Phase 3 fields existed.
#[test]
fn phase2_hashes_unchanged() {
    assert_eq!(
        canonical_hash(&parse(PHASE1_YAML)),
        "e26941306b77151027b8c5b678cde23794fbcf3c113c89867de3233baddfc532"
    );
    let org = parse(ORG_YAML);
    assert_eq!(
        canonical_hash(&org),
        "544e23e778d5197631504525b3313172d483e677224506b8a5975fdb044bad6b"
    );
    let files = BTreeMap::from([("org.yml".to_string(), POLICY.to_string())]);
    let set = PolicySet::from_files(&files).expect("policy parses");
    let repo = RepoName::parse("acme/app").expect("names a repo");
    assert_eq!(
        effective(&set, &repo, &org).expect("merges").hash(),
        "4a26194ab5aa3547d0a6c66131669ceadbbe2d4a23289071fb5af80a1c1f6b5c"
    );
}

#[test]
fn eval_check_parses_with_defaults() {
    let config = parse(&eval_yaml(
        r#"{ tool: promptfoo, budget: { usd: "2.50" }, prices: { small: { input: "3.00", output: "15" } } }"#,
    ));
    let check = &config.checks["answers"];
    assert_eq!(check.kind, CheckKind::Eval);
    assert_eq!(check.rerun_failed, 0, "trials replace re-runs");
    let price = Price {
        input: 3_000_000,
        output: 15_000_000,
        cache_write: None,
    };
    assert_eq!(
        check.eval,
        Some(EvalSpec {
            tool: EvalTool::Promptfoo,
            output: None,
            trials: 3,
            confidence: 95,
            max_drop: 5,
            min_score: None,
            on_inconclusive: OnInconclusive::Warn,
            budget: Budget {
                tokens: None,
                micro_usd: Some(2_500_000),
            },
            prices: BTreeMap::from([("small".to_string(), price)]),
        })
    );
}

#[test]
fn price_of_cache_writes_is_optional() {
    let spec = |price: &str| {
        eval_spec(&format!(
            r#"{{ tool: cases, output: r.json, budget: {{ usd: "1" }}, prices: {{ small: {{ {price} }} }} }}"#
        ))
    };
    let without = spec(r#"input: "3", output: "15""#).prices["small"];
    let with = spec(r#"input: "3", output: "15", cache_write: "3.75""#).prices["small"];
    assert_eq!(with.cache_write, Some(3_750_000));
    assert_eq!(without.cache_write, None);
    // Left out when absent, so hashes of configs without it stay as they were.
    let json = serde_json::to_string(&without).unwrap();
    assert_eq!(json, r#"{"input":3000000,"output":15000000}"#);
}

#[test]
fn every_eval_setting_is_read() {
    for (name, tool) in [
        ("promptfoo", EvalTool::Promptfoo),
        ("deepeval", EvalTool::Deepeval),
        ("inspect", EvalTool::Inspect),
        ("claude-plugin", EvalTool::ClaudePlugin),
        ("cases", EvalTool::Cases),
    ] {
        let spec = eval_spec(&format!(
            "{{ tool: {name}, output: out/r.json, trials: 20, confidence: 99, max_drop: 0, min_score: 80, on_inconclusive: fail, budget: {{ tokens: 5000 }} }}"
        ));
        assert_eq!(spec.tool, tool);
        assert_eq!(spec.output, Some("out/r.json".into()));
        assert_eq!((spec.trials, spec.confidence, spec.max_drop), (20, 99, 0));
        assert_eq!(spec.min_score, Some(80));
        assert_eq!(spec.on_inconclusive, OnInconclusive::Fail);
        assert_eq!(spec.budget.tokens, Some(5000));
    }
}

#[test]
fn eval_numbers_out_of_range_name_the_check() {
    for (setting, field) in [
        ("trials: 0", "trials"),
        ("trials: 21", "trials"),
        ("confidence: 94", "confidence"),
        ("max_drop: 101", "max_drop"),
        ("min_score: 101", "min_score"),
    ] {
        let message = error(&eval_yaml(&format!(
            "{{ tool: cases, budget: {{ tokens: 1 }}, {setting} }}"
        )));
        assert!(
            message.contains("`answers`") && message.contains(field),
            "{message}"
        );
    }
}

#[test]
fn eval_needs_a_budget() {
    for block in [
        "{ tool: cases }",
        "{ tool: cases, budget: {} }",
        "{ tool: cases, budget: { tokens: 0 } }",
    ] {
        let message = error(&eval_yaml(block));
        assert!(
            message.contains("`answers`") && message.contains("budget"),
            "{message}"
        );
    }
}

#[test]
fn dollar_budget_needs_prices() {
    let message = error(&eval_yaml(r#"{ tool: cases, budget: { usd: "2.50" } }"#));
    assert!(
        message.contains("`answers`") && message.contains("`prices`"),
        "{message}"
    );
    eval_spec("{ tool: cases, budget: { tokens: 1000 } }");
}

#[test]
fn dollar_amounts_are_exact_or_refused() {
    let spec = |usd: &str| {
        format!(
            "{{ tool: cases, budget: {{ usd: {usd} }}, prices: {{ m: {{ input: \"1\", output: \"1\" }} }} }}"
        )
    };
    for (text, micro) in [("0.000001", 1), ("10", 10_000_000), ("1.05", 1_050_000)] {
        let got = eval_spec(&spec(&format!("\"{text}\""))).budget.micro_usd;
        assert_eq!(got, Some(micro), "{text}");
    }
    for bad in [
        "",
        "-1",
        "+1",
        "1,5",
        ".5",
        "1.",
        "1.0000001",
        "$2",
        "1e3",
        "0",
        "99999999999999999999",
    ] {
        let message = error(&eval_yaml(&spec(&format!("\"{bad}\""))));
        assert!(message.contains("usd"), "{bad}: {message}");
    }
    // Without quotes the digits are read as written too, not through a float.
    let bare = eval_spec(&spec("1.000001")).budget.micro_usd;
    assert_eq!(bare, Some(1_000_001));
}

#[test]
fn eval_block_needs_kind_eval() {
    let no_kind =
        error("checks: {answers: {run: [x], eval: {tool: cases, budget: {tokens: 1}}}}\n");
    let no_block = error("checks: {answers: {run: [x], kind: eval}}\n");
    for message in [no_kind, no_block] {
        assert!(
            message.contains("`answers`") && message.contains("`kind: eval`"),
            "{message}"
        );
    }
}

#[test]
fn host_check_needs_an_org() {
    let check =
        "checks: {heavy: {run: [x], where: host, host: {labels: [big], queue_timeout: 5m}}}\n";
    let message = error(check);
    assert!(
        message.contains("`heavy`") && message.contains("`org`"),
        "{message}"
    );
    let config = parse(&format!("{ORG}{check}"));
    let heavy = &config.checks["heavy"];
    assert_eq!(heavy.r#where, Where::Host);
    assert_eq!(
        heavy.host,
        Some(HostReq {
            labels: vec!["big".into()],
            queue_timeout: Some(Duration::from_secs(300)),
        })
    );
    // A plain `where: host` takes any host.
    let plain = parse(&format!(
        "{ORG}checks: {{heavy: {{run: [x], where: host}}}}\n"
    ));
    assert_eq!(plain.checks["heavy"].host, None);
    assert_eq!(
        HostReq::default().queue_limit(),
        Duration::from_secs(600),
        "10 minutes unless the file says otherwise"
    );
}

/// The text is only stored here: `preci-when` compiles it.
#[test]
fn condition_is_kept_as_text_and_hashed() {
    let with = parse("checks: {a: {run: [x], when: 'branch == \"main\"'}}\n");
    let without = parse("checks: {a: {run: [x]}}\n");
    assert_eq!(with.checks["a"].when.as_deref(), Some("branch == \"main\""));
    assert_ne!(canonical_hash(&with), canonical_hash(&without));
}

#[test]
fn bad_globs_and_cycles_are_errors_in_phase3_checks_too() {
    let eval = "kind: eval, eval: { tool: cases, budget: { tokens: 1 } }";
    let glob = error(&format!(
        "checks:\n  answers: {{ run: [x], {eval}, paths: [\"a[\"] }}\n"
    ));
    assert!(
        glob.contains("`answers`") && glob.contains("not a valid glob"),
        "{glob}"
    );
    // With an `org` block names are looked up later, but a loop is still found at once.
    let cycle = error(&format!(
        "{ORG}checks:\n  answers: {{ run: [x], {eval}, depends_on: [heavy] }}\n  heavy: {{ run: [y], where: host, when: \"true\", depends_on: [answers] }}\n"
    ));
    assert!(cycle.contains("wait for each other"), "{cycle}");
}

#[test]
fn partial_fails_whatever_the_setting() {
    use EvalVerdict::*;
    for on in [OnInconclusive::Warn, OnInconclusive::Fail] {
        for verdict in [Partial, Regressed, BelowMinimum] {
            assert!(verdict.fails(on), "{verdict:?} {on:?}");
        }
        for verdict in [Passed, NoBase] {
            assert!(!verdict.fails(on), "{verdict:?} {on:?}");
        }
    }
    assert!(!Inconclusive.fails(OnInconclusive::Warn));
    assert!(Inconclusive.fails(OnInconclusive::Fail));
}

/// A file without it hashes as before there was the key, so no approval is asked for again.
#[test]
fn clean_is_off_and_not_in_the_json_until_someone_says_so() {
    let checks = "checks: { a: { run: [x] } }\n";
    let json = |text: &str| {
        let config = preci_core::config::parse_config(text).unwrap();
        (config.clean, serde_json::to_value(&config).unwrap())
    };
    let (clean, value) = json(&format!("version: 1\n{checks}"));
    assert!(!clean && value.get("clean").is_none(), "{value}");
    let (clean, value) = json(&format!("version: 1\nclean: true\n{checks}"));
    assert!(clean && value["clean"] == true, "{value}");
}
