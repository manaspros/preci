//! Envelopes, keys and run statements: what is accepted, and above all what is not.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use preci_attest::bundle::{BUNDLE_TYPE, BundlePayload, sign_bundle};
use preci_attest::dsse::{Envelope, VerifyError, pae, sign, verify};
use preci_attest::keys::{KeyError, PublicKey, SecretKey};
use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, PREDICATE_TYPE, Platform, RUN_TYPE, RunPredicate,
    RunResult, open_run, sign_run,
};
use preci_core::config::Os;
use preci_core::report::{Compliance, GuardFlag, GuardRule};
use serde_json::{Value, json};

const COMMIT: &str = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";

fn predicate() -> RunPredicate {
    RunPredicate {
        nonce: "n-1".into(),
        device_id: "d-1".into(),
        base_commit: "b".repeat(40),
        tree: "c".repeat(40),
        config_hash: "d".repeat(64),
        config_format: CONFIG_FORMAT,
        bundle_version: 7,
        compliance: Compliance::Compliant,
        result: RunResult::Passed,
        checks: vec![CheckOutcome {
            name: "test".into(),
            status: Outcome::TimedOut,
            required: true,
            duration_ms: 1200,
            eval: None,
            quarantined: vec![],
            toolchain: Some(BTreeMap::from([("node".into(), "20".into())])),
        }],
        guard: vec![],
        platform: Platform {
            os: Os::Windows,
            arch: "x86_64".into(),
            toolchain: BTreeMap::from([("node".into(), "22".into())]),
        },
        agent: Some("claude".into()),
        preci_version: "0.1.0".into(),
        started_at: 1_800_000_000,
        finished_at: 1_800_000_060,
        host_runs: vec![],
    }
}

fn payload(env: &Envelope) -> Vec<u8> {
    STANDARD.decode(&env.payload).unwrap()
}

/// Sign `statement` as a run, whatever it says.
fn signed_json(statement: &Value, key: &SecretKey) -> Envelope {
    sign(RUN_TYPE, &serde_json::to_vec(statement).unwrap(), key)
}

fn statement() -> Value {
    let env = sign_run("acme/app", COMMIT, &predicate(), &SecretKey::generate());
    serde_json::from_slice(&payload(&env)).unwrap()
}

#[test]
fn pae_matches_spec_vector() {
    assert_eq!(
        pae("http://example.com/HelloWorld", b"hello world"),
        b"DSSEv1 29 http://example.com/HelloWorld 11 hello world"
    );
}

/// The lengths count bytes, not characters.
#[test]
fn pae_counts_bytes() {
    assert_eq!(pae("é", b""), "DSSEv1 2 é 0 ".as_bytes());
}

#[test]
fn altered_payload_rejected() {
    let key = SecretKey::generate();
    let good = sign_run("acme/app", COMMIT, &predicate(), &key);
    let body = payload(&good);
    for at in [0, body.len() / 2, body.len() - 1] {
        let mut bad = body.clone();
        bad[at] ^= 1;
        let env = Envelope {
            payload: STANDARD.encode(bad),
            ..good.clone()
        };
        assert_eq!(
            verify(&env, RUN_TYPE, &[key.public()]),
            Err(VerifyError::BadSignature)
        );
        assert_eq!(
            open_run(&env, &key.public()).unwrap_err(),
            VerifyError::BadSignature
        );
    }
}

#[test]
fn altered_signature_rejected() {
    let key = SecretKey::generate();
    let good = sign(RUN_TYPE, b"{}", &key);
    let sig = STANDARD.decode(&good.signatures[0].sig).unwrap();
    let mut flipped = sig.clone();
    flipped[5] ^= 1;
    let long = [sig.as_slice(), &[0]].concat();
    for bad in [&flipped[..], &sig[..63], &long[..], &[]] {
        let mut env = good.clone();
        env.signatures[0].sig = STANDARD.encode(bad);
        assert_eq!(
            verify(&env, RUN_TYPE, &[key.public()]),
            Err(VerifyError::BadSignature)
        );
    }
}

#[test]
fn wrong_key_with_right_keyid_rejected() {
    let (good, other) = (SecretKey::generate(), SecretKey::generate());
    let mut env = sign(RUN_TYPE, b"{}", &other);
    env.signatures[0].keyid = good.public().fingerprint();
    assert_eq!(
        verify(&env, RUN_TYPE, &[good.public()]),
        Err(VerifyError::BadSignature)
    );
}

#[test]
fn keyid_is_ignored() {
    let (old, new) = (SecretKey::generate(), SecretKey::generate());
    let mut env = sign(RUN_TYPE, b"{}", &new);
    env.signatures[0].keyid = "anything".into();
    assert_eq!(
        verify(&env, RUN_TYPE, &[old.public(), new.public()]).unwrap(),
        b"{}"
    );
}

#[test]
fn bundle_signature_not_valid_as_run() {
    let key = SecretKey::generate();
    let bundle = BundlePayload {
        schema: 1,
        org: "acme".into(),
        server: None,
        version: 1,
        issued_at: 0,
        expires_at: 10,
        source_commit: COMMIT.into(),
        files: BTreeMap::new(),
    };
    let mut env = sign_bundle(&bundle, &key);
    assert!(verify(&env, BUNDLE_TYPE, &[key.public()]).is_ok());
    assert_eq!(
        verify(&env, RUN_TYPE, &[key.public()]),
        Err(VerifyError::WrongType {
            expected: RUN_TYPE.into(),
            found: BUNDLE_TYPE.into()
        })
    );
    env.payload_type = RUN_TYPE.into();
    assert_eq!(
        verify(&env, RUN_TYPE, &[key.public()]),
        Err(VerifyError::BadSignature)
    );
}

#[test]
fn weak_public_key_rejected() {
    let text = |bytes: [u8; 32]| format!("ed25519:{}", STANDARD.encode(bytes));
    let mut identity = [0; 32];
    identity[0] = 1;
    for weak in [[0; 32], identity] {
        assert_eq!(PublicKey::parse(&text(weak)), Err(KeyError::Weak));
    }
}

#[test]
fn malformed_public_keys_rejected() {
    let good = SecretKey::generate().public().to_string();
    assert_eq!(PublicKey::parse(&good).unwrap().to_string(), good);
    let bare = good.strip_prefix("ed25519:").unwrap();
    let short = format!("ed25519:{}", STANDARD.encode([1; 31]));
    for bad in [
        "",
        "ed25519:",
        "ed25519:zz",
        bare,
        &format!("rsa:{bare}"),
        &short,
    ] {
        assert!(PublicKey::parse(bad).is_err(), "{bad:?} was accepted");
    }
}

#[test]
fn url_safe_base64_accepted() {
    let key = SecretKey::generate();
    // These bytes need both characters in which the two alphabets differ.
    let body = [0xfb, 0xef, 0xff, 0xff];
    let mut env = sign(RUN_TYPE, &body, &key);
    let sig = STANDARD.decode(&env.signatures[0].sig).unwrap();
    assert!(env.payload.contains('+') && env.payload.contains('/'));
    env.payload = URL_SAFE.encode(body);
    env.signatures[0].sig = URL_SAFE.encode(&sig);
    assert_eq!(verify(&env, RUN_TYPE, &[key.public()]).unwrap(), body);
    for engine in [&URL_SAFE_NO_PAD, &STANDARD_NO_PAD] {
        env.payload = engine.encode(body);
        env.signatures[0].sig = engine.encode(&sig);
        assert_eq!(verify(&env, RUN_TYPE, &[key.public()]).unwrap(), body);
    }
}

#[test]
fn payload_that_is_not_base64_rejected() {
    let key = SecretKey::generate();
    let mut env = sign(RUN_TYPE, b"{}", &key);
    env.payload = "not base64!".into();
    assert!(matches!(
        verify(&env, RUN_TYPE, &[key.public()]),
        Err(VerifyError::Format(_))
    ));
}

#[test]
fn no_signatures_rejected() {
    let key = SecretKey::generate();
    let mut env = sign(RUN_TYPE, b"{}", &key);
    env.signatures.clear();
    assert_eq!(
        verify(&env, RUN_TYPE, &[key.public()]),
        Err(VerifyError::BadSignature)
    );
}

#[test]
fn no_trusted_keys_rejected() {
    let env = sign(RUN_TYPE, b"{}", &SecretKey::generate());
    assert_eq!(verify(&env, RUN_TYPE, &[]), Err(VerifyError::BadSignature));
}

/// Anyone can post an envelope, and each signature costs a hash of the whole payload.
#[test]
fn too_many_signatures_rejected() {
    let key = SecretKey::generate();
    let mut env = sign(RUN_TYPE, b"{}", &key);
    env.signatures = vec![env.signatures[0].clone(); 17];
    assert!(matches!(
        verify(&env, RUN_TYPE, &[key.public()]),
        Err(VerifyError::Format(_))
    ));
}

#[test]
fn envelope_json_is_the_dsse_form() {
    let key = SecretKey::generate();
    let env = sign(RUN_TYPE, b"{}", &key);
    let json = serde_json::to_value(&env).unwrap();
    assert_eq!(
        json,
        json!({
            "payload": "e30=",
            "payloadType": RUN_TYPE,
            "signatures": [{
                "keyid": key.public().fingerprint(),
                "sig": env.signatures[0].sig,
            }],
        })
    );
    // `keyid` is optional and unknown fields are ignored.
    let other: Envelope = serde_json::from_value(json!({
        "payload": "e30=",
        "payloadType": RUN_TYPE,
        "signatures": [{ "sig": env.signatures[0].sig, "cert": "x" }],
        "extra": 1,
    }))
    .unwrap();
    assert!(verify(&other, RUN_TYPE, &[key.public()]).is_ok());
}

#[test]
fn run_round_trips() {
    let key = SecretKey::generate();
    let sent = predicate();
    let env = sign_run("acme/app", COMMIT, &sent, &key);

    let json: Value = serde_json::from_slice(&payload(&env)).unwrap();
    assert_eq!(json["_type"], "https://in-toto.io/Statement/v1");
    assert_eq!(json["predicateType"], PREDICATE_TYPE);
    assert_eq!(
        json["subject"],
        json!([{ "name": "acme/app", "digest": { "gitCommit": COMMIT } }])
    );
    assert_eq!(json["predicate"]["result"], "PASSED");
    assert_eq!(json["predicate"]["checks"][0]["status"], "timed_out");

    // Through JSON, as it travels.
    let env: Envelope = serde_json::from_str(&serde_json::to_string(&env).unwrap()).unwrap();
    let got = open_run(&env, &key.public()).unwrap();
    assert_eq!(got.repo, "acme/app");
    assert_eq!(got.commit, COMMIT);
    assert_eq!(got.predicate, sent);
}

#[test]
fn results_of_older_clients_open_without_versions_per_check() {
    let key = SecretKey::generate();
    let mut old = statement();
    let check = old["predicate"]["checks"][0].as_object_mut().unwrap();
    check.remove("toolchain").expect("it is signed when known");
    let run = open_run(&signed_json(&old, &key), &key.public()).unwrap();
    assert_eq!(run.predicate.checks[0].toolchain, None);
}

#[test]
fn run_from_another_config_format_still_opens() {
    let key = SecretKey::generate();
    let mut json = statement();
    json["predicate"]["config_format"] = json!(CONFIG_FORMAT + 1);
    json["predicate"]["added_later"] = json!(true);
    let got = open_run(&signed_json(&json, &key), &key.public()).unwrap();
    assert_eq!(got.predicate.config_format, CONFIG_FORMAT + 1);
}

#[test]
fn signed_statements_of_another_shape_rejected() {
    let key = SecretKey::generate();
    let changed = |path: &str, value: Value| {
        let mut json = statement();
        *json.pointer_mut(path).unwrap() = value;
        json
    };
    let subject = |commit: &str| json!({ "name": "acme/app", "digest": { "gitCommit": commit } });
    for bad in [
        changed("/_type", json!("https://in-toto.io/Statement/v0.1")),
        changed("/predicateType", json!("https://slsa.dev/provenance/v1")),
        changed("/subject", json!([])),
        changed("/subject", json!([subject("a"), subject("b")])),
        changed("/subject/0/digest", json!({ "sha1": COMMIT })),
        changed("/predicate/result", json!("passed")),
        changed("/predicate", json!({})),
        json!([]),
    ] {
        assert!(
            matches!(
                open_run(&signed_json(&bad, &key), &key.public()),
                Err(VerifyError::Format(_))
            ),
            "accepted {bad}"
        );
    }
}

#[test]
fn guard_message_text_is_not_signed_or_sent() {
    let key = SecretKey::generate();
    let flag = GuardFlag {
        rule: GuardRule::SkipMarkerAdded,
        file: Some("tests/a.test.ts".into()),
        line: Some(3),
        message: "it.skip('secret source line')".into(),
    };
    let sent = RunPredicate {
        guard: vec![flag.clone()],
        ..predicate()
    };
    let env = sign_run("acme/app", COMMIT, &sent, &key);
    let text = String::from_utf8(payload(&env)).unwrap();
    assert!(!text.contains("secret source line"));
    let got = open_run(&env, &key.public()).unwrap().predicate.guard;
    assert_eq!(
        got,
        [GuardFlag {
            message: String::new(),
            ..flag
        }]
    );
}

#[test]
fn key_file_round_trips_and_replaces() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("devices").join("host.key");
    let (first, second) = (SecretKey::generate(), SecretKey::generate());
    assert_ne!(first.public(), second.public());
    first.save(&path).unwrap();
    second.save(&path).unwrap();
    assert_eq!(SecretKey::load(&path).unwrap().public(), second.public());
    let files = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
    assert_eq!(files, 1, "a temporary file was left behind");
}

#[test]
fn key_file_problems_name_the_file_but_not_its_content() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.key");
    let missing = SecretKey::load(&path).unwrap_err();
    assert!(matches!(missing, KeyError::Io { .. }));
    assert!(missing.to_string().contains("host.key"));

    std::fs::write(&path, "ed25519-secret:c2VjcmV0").unwrap();
    let garbled = SecretKey::load(&path).unwrap_err().to_string();
    assert!(!garbled.contains("c2VjcmV0"), "{garbled}");
}

#[test]
fn secret_text_is_not_a_public_key_and_debug_hides_it() {
    let key = SecretKey::generate();
    let text = key.expose_text();
    assert_eq!(
        SecretKey::parse(&format!("{text}\n")).unwrap().public(),
        key.public()
    );
    assert!(PublicKey::parse(&text).is_err());
    assert!(SecretKey::parse(&key.public().to_string()).is_err());
    let secret = text.split_once(':').unwrap().1;
    assert!(!format!("{key:?}").contains(secret));
}

#[test]
fn fingerprint_is_short_and_stable() {
    // The public key of RFC 8032 test 1.
    let bytes = hex::decode("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
    let key = PublicKey::parse(&format!("ed25519:{}", STANDARD.encode(bytes.unwrap()))).unwrap();
    assert_eq!(key.fingerprint(), "SHA256:21fe31dfa154a261");
}

#[cfg(unix)]
#[test]
fn key_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.key");
    // Also when it replaces a file that everyone could read.
    std::fs::write(&path, "old").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    SecretKey::generate().save(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}
