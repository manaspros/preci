//! `schemas/attestation.schema.json` describes what `sign_run` really signs.

use std::collections::BTreeMap;
use std::path::Path;

use preci_attest::dsse;
use preci_attest::keys::SecretKey;
use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, Platform, RUN_TYPE, RunPredicate, RunResult, open_run,
    sign_run,
};
use preci_core::config::Os;
use preci_core::report::{
    CaseDrop, CheckStatus, Compliance, EvalResult, EvalVerdict, GuardFlag, GuardRule, RunReport,
};
use serde_json::Value;

/// The keywords the schema uses. Any other one fails the test, so none is skipped silently.
fn problems(root: &Value, schema: &Value, value: &Value, at: &str, out: &mut Vec<String>) {
    for (keyword, rule) in schema.as_object().expect("a schema is an object") {
        let ok = match keyword.as_str() {
            "$schema" | "$defs" | "title" | "description" => true,
            "$ref" => {
                let name = rule.as_str().unwrap().trim_start_matches("#/$defs/");
                problems(root, &root["$defs"][name], value, at, out);
                true
            }
            "const" => rule == value,
            "enum" => rule.as_array().unwrap().contains(value),
            "type" => {
                let is = |name: &Value| match name.as_str().unwrap() {
                    "object" => value.is_object(),
                    "array" => value.is_array(),
                    "string" => value.is_string(),
                    "integer" => value.is_i64() || value.is_u64(),
                    "boolean" => value.is_boolean(),
                    "null" => value.is_null(),
                    other => panic!("type `{other}`"),
                };
                rule.as_array()
                    .map_or_else(|| is(rule), |any| any.iter().any(is))
            }
            "minimum" => value.is_null() || value.as_i64() >= rule.as_i64(),
            "minItems" => value.as_array().unwrap().len() as u64 >= rule.as_u64().unwrap(),
            "maxItems" => value.as_array().unwrap().len() as u64 <= rule.as_u64().unwrap(),
            "items" => {
                for (i, item) in value.as_array().unwrap().iter().enumerate() {
                    problems(root, rule, item, &format!("{at}[{i}]"), out);
                }
                true
            }
            "required" => rule
                .as_array()
                .unwrap()
                .iter()
                .all(|name| value.get(name.as_str().unwrap()).is_some()),
            "properties" => {
                for (name, inner) in rule.as_object().unwrap() {
                    if let Some(found) = value.get(name) {
                        problems(root, inner, found, &format!("{at}.{name}"), out);
                    }
                }
                true
            }
            "additionalProperties" => {
                let known = schema.get("properties");
                for (name, extra) in value.as_object().unwrap() {
                    if known.is_some_and(|k| k.get(name).is_some()) {
                        continue;
                    }
                    if rule == &Value::Bool(false) {
                        out.push(format!("{at}.{name} is not in the schema"));
                    } else {
                        problems(root, rule, extra, &format!("{at}.{name}"), out);
                    }
                }
                true
            }
            other => panic!("the schema uses `{other}`, which this test does not check"),
        };
        if !ok {
            out.push(format!("{at}: {keyword} {rule} does not allow {value}"));
        }
    }
}

fn schema() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/attestation.schema.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn statement(agent: Option<String>) -> Value {
    let key = SecretKey::generate();
    let statuses = [
        Outcome::Passed,
        Outcome::Failed,
        Outcome::TimedOut,
        Outcome::Skipped,
    ];
    let predicate = RunPredicate {
        nonce: "n".into(),
        device_id: "d".into(),
        base_commit: "b".into(),
        tree: "t".into(),
        config_hash: "h".into(),
        config_format: CONFIG_FORMAT,
        bundle_version: 7,
        compliance: Compliance::Compliant,
        result: RunResult::Failed,
        checks: statuses
            .map(|status| CheckOutcome {
                name: "test".into(),
                status,
                required: true,
                duration_ms: 5,
                eval: None,
                quarantined: vec![],
                toolchain: (status == Outcome::Passed)
                    .then(|| BTreeMap::from([("node".to_string(), "20.1.0".to_string())])),
            })
            .to_vec(),
        guard: vec![GuardFlag {
            rule: GuardRule::SkipMarkerAdded,
            file: Some("a.rs".into()),
            line: None,
            message: "quotes source".into(),
        }],
        platform: Platform {
            os: Os::Windows,
            arch: "x86_64".into(),
            toolchain: BTreeMap::from([("node".to_string(), "22.1.0".to_string())]),
        },
        agent,
        preci_version: "0.1.0".into(),
        started_at: 1,
        finished_at: 2,
        host_runs: vec![],
    };
    let envelope = sign_run("github.com/acme/app", "c0ffee", &predicate, &key);
    let signed = dsse::verify(&envelope, RUN_TYPE, &[key.public()]).unwrap();
    serde_json::from_slice(&signed).unwrap()
}

#[test]
fn a_signed_statement_matches_the_schema() {
    let schema = schema();
    for agent in [None, Some("claude".to_string())] {
        let mut found = Vec::new();
        problems(&schema, &schema, &statement(agent), "statement", &mut found);
        assert!(found.is_empty(), "{found:#?}");
    }
    // The check itself can fail.
    let mut wrong = statement(None);
    wrong["predicate"]["result"] = "GREEN".into();
    wrong["predicate"]["extra"] = 1.into();
    let mut found = Vec::new();
    problems(&schema, &schema, &wrong, "statement", &mut found);
    assert_eq!(found.len(), 2, "{found:#?}");
}

/// What `sign_run` signed on 2148688, before the Phase 3 fields existed.
const PHASE2_STATEMENT: &str = r#"{"_type":"https://in-toto.io/Statement/v1","subject":[{"name":"github.com/acme/app","digest":{"gitCommit":"c0ffee"}}],"predicateType":"https://github.com/manaspros/preci/attestation/run/v1","predicate":{"nonce":"n","device_id":"d","base_commit":"b","tree":"t","config_hash":"h","config_format":1,"bundle_version":7,"compliance":"compliant","result":"FAILED","checks":[{"name":"test","status":"failed","required":true,"duration_ms":5}],"guard":[{"rule":"skip_marker_added","file":"a.rs","line":null,"message":""}],"platform":{"os":"linux","arch":"x86_64","toolchain":{"node":"22"}},"agent":"claude","preci_version":"0.1.0","started_at":1,"finished_at":2}}"#;

/// A saved report of the same age.
const PHASE2_REPORT: &str = r#"{"id":"r_00000001","commit":"c0ffee","base":null,"started_at":"2026-12-01T00:00:00Z","duration_ms":5,"checks":[{"name":"test","status":"failed","duration_ms":5,"exit_code":1,"log_path":"logs/test.log","failures":[],"tests_run":3}],"guard":[],"guard_mode":"warn","compliance":"unknown","config_hash":"h"}"#;

/// The predicate of [`PHASE2_STATEMENT`], with the new fields empty.
fn phase2_predicate() -> RunPredicate {
    RunPredicate {
        nonce: "n".into(),
        device_id: "d".into(),
        base_commit: "b".into(),
        tree: "t".into(),
        config_hash: "h".into(),
        config_format: 1,
        bundle_version: 7,
        compliance: Compliance::Compliant,
        result: RunResult::Failed,
        checks: vec![CheckOutcome {
            name: "test".into(),
            status: Outcome::Failed,
            required: true,
            duration_ms: 5,
            eval: None,
            quarantined: vec![],
            toolchain: None,
        }],
        guard: vec![GuardFlag {
            rule: GuardRule::SkipMarkerAdded,
            file: Some("a.rs".into()),
            line: None,
            message: "quotes source".into(),
        }],
        platform: Platform {
            os: Os::Linux,
            arch: "x86_64".into(),
            toolchain: BTreeMap::from([("node".into(), "22".into())]),
        },
        agent: Some("claude".into()),
        preci_version: "0.1.0".into(),
        started_at: 1,
        finished_at: 2,
        host_runs: vec![],
    }
}

/// The same run with every new field in use.
fn phase3_predicate() -> RunPredicate {
    let host = sign_run(
        "github.com/acme/app",
        "c0ffee",
        &phase2_predicate(),
        &SecretKey::generate(),
    );
    let mut predicate = phase2_predicate();
    predicate.host_runs = vec![host];
    predicate.checks[0].quarantined = vec!["auth > rejects expired token".into()];
    predicate.checks[0].eval = Some(EvalResult {
        verdict: EvalVerdict::Regressed,
        why: "the secret prompt scored lower".into(),
        base_commit: Some("b".into()),
        pairs: 20,
        trials: 3,
        confidence: 95,
        head_bp: 6000,
        base_bp: Some(10_000),
        interval_bp: Some((-6352, -1648)),
        worst: vec![CaseDrop {
            case: "secret prompt".into(),
            base_bp: 10_000,
            head_bp: 0,
        }],
        removed: 1,
        changed: 2,
        tokens: 18_000,
        micro_usd: Some(54_000),
        proxy_runs: vec!["l_1".into()],
    });
    predicate
}

/// The bytes that `sign_run` signs for `predicate`.
fn signed(predicate: &RunPredicate) -> String {
    let key = SecretKey::generate();
    let envelope = sign_run("github.com/acme/app", "c0ffee", predicate, &key);
    String::from_utf8(dsse::verify(&envelope, RUN_TYPE, &[key.public()]).unwrap()).unwrap()
}

#[test]
fn statement_without_new_fields_is_byte_identical() {
    assert_eq!(signed(&phase2_predicate()), PHASE2_STATEMENT);
}

#[test]
fn old_report_and_statement_still_load() {
    let report: RunReport = serde_json::from_str(PHASE2_REPORT).unwrap();
    let check = &report.checks[0];
    assert_eq!(check.status, CheckStatus::Failed);
    assert_eq!((&check.eval, &check.ran_on), (&None, &None));
    assert!(check.quarantined.is_empty());
    assert_eq!(serde_json::to_string(&report).unwrap(), PHASE2_REPORT);

    let key = SecretKey::generate();
    let envelope = dsse::sign(RUN_TYPE, PHASE2_STATEMENT.as_bytes(), &key);
    let mut expected = phase2_predicate();
    expected.guard[0].message.clear();
    assert_eq!(
        open_run(&envelope, &key.public()).unwrap().predicate,
        expected
    );
}

/// Case names and reasons can quote prompts, which stay on the machine. Everything else is kept.
#[test]
fn eval_case_names_are_not_signed() {
    let sent = phase3_predicate();
    let text = signed(&sent);
    for secret in ["secret", "\"worst\"", "\"why\""] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }

    let key = SecretKey::generate();
    let envelope = sign_run("github.com/acme/app", "c0ffee", &sent, &key);
    let got = open_run(&envelope, &key.public()).unwrap().predicate;
    let mut expected = sent;
    expected.guard[0].message.clear();
    let eval = expected.checks[0].eval.as_mut().unwrap();
    eval.worst.clear();
    eval.why.clear();
    assert_eq!(got, expected);
}

#[test]
fn a_statement_with_every_new_field_matches_the_schema() {
    let schema = schema();
    let statement: Value = serde_json::from_str(&signed(&phase3_predicate())).unwrap();
    let mut found = Vec::new();
    problems(&schema, &schema, &statement, "statement", &mut found);
    assert!(found.is_empty(), "{found:#?}");
}
