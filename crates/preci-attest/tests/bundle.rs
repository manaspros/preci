//! Policy bundles: signature, age and version.

use std::collections::BTreeMap;

use preci_attest::bundle::{
    BUNDLE_SCHEMA, BUNDLE_TYPE, BundleError, BundlePayload, open_bundle, sign_bundle,
};
use preci_attest::dsse::{Envelope, sign};
use preci_attest::keys::SecretKey;
use serde_json::json;

const ISSUED: i64 = 1_800_000_000;
const EXPIRES: i64 = ISSUED + 30 * 86_400;

fn bundle(version: u64) -> BundlePayload {
    BundlePayload {
        schema: BUNDLE_SCHEMA,
        org: "acme".into(),
        server: None,
        version,
        issued_at: ISSUED,
        expires_at: EXPIRES,
        source_commit: "a".repeat(40),
        files: BTreeMap::from([("org.yml".into(), "# kept as written\r\nchecks: {}\n".into())]),
    }
}

#[test]
fn bundle_round_trips() {
    let key = SecretKey::generate();
    let env = sign_bundle(&bundle(7), &key);
    let env: Envelope = serde_json::from_str(&serde_json::to_string(&env).unwrap()).unwrap();
    assert_eq!(open_bundle(&env, &[key.public()], ISSUED, 0), Ok(bundle(7)));
}

#[test]
fn either_key_works_during_rotation() {
    let (old, new) = (SecretKey::generate(), SecretKey::generate());
    let keys = [old.public(), new.public()];
    for key in [&old, &new] {
        assert!(open_bundle(&sign_bundle(&bundle(7), key), &keys, ISSUED, 7).is_ok());
    }
    assert_eq!(
        open_bundle(&sign_bundle(&bundle(7), &old), &keys[1..], ISSUED, 7),
        Err(BundleError::BadSignature)
    );
}

#[test]
fn expired_and_older_bundles_rejected() {
    let key = SecretKey::generate();
    let env = sign_bundle(&bundle(7), &key);
    let open = |now, min_version| open_bundle(&env, &[key.public()], now, min_version);
    assert!(open(EXPIRES - 1, 7).is_ok());
    assert_eq!(open(EXPIRES, 7), Err(BundleError::Expired));
    assert_eq!(open(ISSUED, 8), Err(BundleError::Older));
    assert_eq!(open(ISSUED, 7), Ok(bundle(7)));
}

/// "Expired" may still be used, labelled stale. A replayed bundle must not get that far.
#[test]
fn older_wins_over_expired() {
    let key = SecretKey::generate();
    let env = sign_bundle(&bundle(7), &key);
    assert_eq!(
        open_bundle(&env, &[key.public()], EXPIRES, 8),
        Err(BundleError::Older)
    );
}

/// The signature is checked before anything the payload says is believed.
#[test]
fn unsigned_claims_are_not_reported() {
    let env = sign_bundle(&bundle(1), &SecretKey::generate());
    assert_eq!(
        open_bundle(&env, &[SecretKey::generate().public()], EXPIRES, 9),
        Err(BundleError::BadSignature)
    );
}

#[test]
fn newer_schema_says_update() {
    let key = SecretKey::generate();
    let body = json!({ "schema": BUNDLE_SCHEMA + 1, "layers": [] }).to_string();
    let env = sign(BUNDLE_TYPE, body.as_bytes(), &key);
    let err = open_bundle(&env, &[key.public()], ISSUED, 0).unwrap_err();
    assert!(matches!(err, BundleError::Format(_)));
    assert!(err.to_string().contains("Update preci"), "{err}");
}

#[test]
fn garbled_or_mislabelled_bundles_are_format_errors() {
    let key = SecretKey::generate();
    let body = serde_json::to_vec(&bundle(7)).unwrap();
    for env in [
        sign(BUNDLE_TYPE, b"not json", &key),
        sign(BUNDLE_TYPE, br#"{"schema":1}"#, &key),
        sign("application/json", &body, &key),
    ] {
        assert!(matches!(
            open_bundle(&env, &[key.public()], ISSUED, 0),
            Err(BundleError::Format(_))
        ));
    }
}

#[test]
fn a_bundle_can_name_its_server() {
    let key = SecretKey::generate();
    let mut named = bundle(7);
    named.server = Some("https://preci.acme.test".into());
    let env = sign_bundle(&named, &key);
    assert_eq!(open_bundle(&env, &[key.public()], ISSUED, 0), Ok(named));
    // Without one the field is left out, as in bundles signed before it existed.
    let json = serde_json::to_value(bundle(7)).unwrap();
    assert!(json.get("server").is_none(), "{json}");
}
