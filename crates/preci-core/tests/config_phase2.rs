//! Phase 2 additions to `.preci.yml`: `org`, `setup`, `hosted` and `replaces`.

use preci_core::config::{Config, GuardMode, Mode, Os, parse_config};
use preci_core::hash::canonical_hash;
use serde_json::json;

/// Uses every Phase 1 field, so a change to how any of them is hashed shows up.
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

/// Captured on 9a5ba67, before the Phase 2 fields existed.
const PHASE1_HASH: &str = "e26941306b77151027b8c5b678cde23794fbcf3c113c89867de3233baddfc532";

const HOSTED: &str = r#"
hosted:
  - id: ci.yml/test
    leg: windows-latest
    name: test (windows-latest)
    os: windows
    toolchain: { node: "22" }
"#;

fn parse(yaml: &str) -> Config {
    parse_config(yaml).unwrap_or_else(|e| panic!("{e}\n{yaml}"))
}

fn error(yaml: &str) -> String {
    parse_config(yaml).expect_err("is refused").to_string()
}

#[test]
fn phase1_hash_unchanged() {
    assert_eq!(canonical_hash(&parse(PHASE1_YAML)), PHASE1_HASH);
}

/// Policy layers need to know what a file said, but saying the default must not change the hash.
#[test]
fn absent_and_explicit_settings_differ_but_hash_alike() {
    let absent = parse("version: 1\n");
    let explicit = parse("mode: block\nguard: block\n");
    assert_eq!((absent.mode_set, absent.guard_set), (None, None));
    assert_eq!(explicit.mode_set, Some(Mode::Block));
    assert_eq!(explicit.guard_set, Some(GuardMode::Block));
    assert_eq!(canonical_hash(&absent), canonical_hash(&explicit));
}

#[test]
fn org_block_parses() {
    let config = parse(
        "org:\n  server: https://preci.acme.test\n  bundle_keys: [\"ed25519:11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=\"]\n",
    );
    let org = config.org.expect("org is set");
    assert_eq!(org.server, "https://preci.acme.test");
    assert_eq!(org.bundle_keys.len(), 1);
}

#[test]
fn setup_accepts_strings_and_lists() {
    let config = parse("setup: [\"npm ci\", [\"make\", \"deps\"]]\n");
    assert_eq!(config.setup, [["npm", "ci"], ["make", "deps"]]);
    // A string never sees a shell, so one that needs it is refused instead of misread.
    for bad in ["npm ci && make", "echo \\\"a b\\\"", "", "  "] {
        let message = error(&format!("setup: [\"{bad}\"]\n"));
        assert!(message.contains("`setup`"), "{message}");
    }
    assert!(error("setup: [[]]\n").contains("`setup`"));
}

#[test]
fn hosted_and_replaces_parse() {
    let config = parse(&format!(
        "checks:\n  test: {{ run: [npm, test], replaces: [ci.yml/test] }}\n{HOSTED}"
    ));
    let job = &config.hosted[0];
    assert_eq!(job.leg, Some(json!("windows-latest")));
    assert_eq!(job.os, Os::Windows);
    assert_eq!(job.toolchain["node"], "22");
    assert_eq!(job.runner, "windows", "follows `os` when it is not set");
    assert_eq!(config.checks["test"].replaces, ["ci.yml/test"]);
}

#[test]
fn replaces_unknown_hosted_job_is_an_error() {
    let message = error(&format!(
        "checks:\n  test: {{ run: [npm, test], replaces: [ci.yml/tset] }}\n{HOSTED}"
    ));
    assert!(message.contains("`ci.yml/tset`"), "{message}");
    assert!(message.contains("run `preci doctor`"), "{message}");
}

/// The org's policy may define them, so only the merged config can tell.
#[test]
fn names_are_not_checked_in_a_file_with_an_org() {
    let org = "org: { server: \"https://preci.acme.test\", bundle_keys: [\"ed25519:11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=\"] }\n";
    let depends = "checks: {a: {run: [x], depends_on: [secrets]}}\n";
    let replaces = "checks: {a: {run: [x], replaces: [ci.yml/e2e]}}\n";
    let both = "checks: {a: {run: [x], depends_on: [secrets], replaces: [ci.yml/e2e]}}\n";
    parse(&format!("{org}{both}"));
    for (yaml, name) in [(depends, "`secrets`"), (replaces, "`ci.yml/e2e`")] {
        assert!(error(yaml).contains(name));
        let unmerged = parse(&format!("{org}{yaml}")).check_names();
        let message = unmerged.expect_err("still unknown").to_string();
        assert!(
            message.contains(name) && message.contains("org policy"),
            "{message}"
        );
    }
}

#[test]
fn bad_bundle_key_is_an_error() {
    for key in ["ed25519:zz", "ed25519:c2hvcnQ=", "rsa:AAAA"] {
        let message = error(&format!(
            "org: {{ server: \"https://preci.acme.test\", bundle_keys: [\"{key}\"] }}\n"
        ));
        assert!(message.contains("org.bundle_keys"), "{message}");
    }
}
