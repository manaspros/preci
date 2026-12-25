use preci_core::config::CheckKind;
use preci_core::report::{Failure, Novelty};
use preci_flaky::{History, fingerprint, normalize};

fn failure(message: &str) -> Failure {
    Failure {
        check: "unit".into(),
        kind: CheckKind::Test,
        test_id: Some("suite::case".into()),
        file: Some("src/x.ts".into()),
        line: Some(12),
        message: message.into(),
        detail: None,
        log_lines: None,
        novelty: Novelty::Unknown,
        fingerprint: String::new(),
    }
}

fn open() -> (tempfile::TempDir, History) {
    let dir = tempfile::tempdir().unwrap();
    let h = History::open(&dir.path().join("index.db")).unwrap();
    (dir, h)
}

#[test]
fn normalize_strips_noise() {
    let a = normalize("timeout after 5012ms at /home/a/x.ts:12 0x7ffe");
    let b = normalize("timeout after 98ms at C:\\b\\x.ts:12 0x1234");
    assert_eq!(a, b);
    assert!(!a.contains("/home"));
}

#[test]
fn normalize_strips_uuid_timestamp_hex() {
    let a = normalize(
        "id 123e4567-e89b-12d3-a456-426614174000 at 2026-12-21T10:11:12.345Z sha deadbeef1",
    );
    let b =
        normalize("id 00000000-0000-0000-0000-000000000000 at 2025-01-01T00:00:00Z sha cafe1234");
    assert_eq!(a, b);
}

#[test]
fn fingerprint_ignores_noise_and_uses_first_line() {
    let a = fingerprint(&failure("timeout after 5012ms\nstack line 1"));
    let b = fingerprint(&failure("timeout after 98ms\nother stack"));
    assert_eq!(a, b);
    assert_eq!(a.len(), 16);
    assert_ne!(a, fingerprint(&failure("different problem")));
}

#[test]
fn flaky_when_both_outcomes() {
    let (_d, h) = open();
    h.record("fp1", "in1", "c1", false).unwrap();
    h.record("fp1", "in1", "c1", true).unwrap();
    assert_eq!(h.classify("fp1", "in1", None).unwrap(), Novelty::Flaky);
}

/// Only runs of exactly this code count.
#[test]
fn outcomes_at_one_input() {
    let (_d, h) = open();
    h.record("fp", "in1", "c1", false).unwrap();
    h.record("fp", "in1", "c2", false).unwrap();
    h.record("fp", "in2", "c1", true).unwrap();
    h.record("other", "in1", "c1", true).unwrap();
    let s = h.at_input("fp", "in1").unwrap();
    assert_eq!((s.passes, s.failures, s.flaky), (0, 2, false));
    assert_eq!(h.at_input("fp", "in3").unwrap().failures, 0);
}

#[test]
fn base_failing() {
    let (_d, h) = open();
    h.record("fp2", "inBase", "base1", false).unwrap();
    assert_eq!(
        h.classify("fp2", "inNew", Some("base1")).unwrap(),
        Novelty::BaseFailing
    );
}

#[test]
fn new_only_when_the_base_was_asked() {
    let (_d, h) = open();
    let at_base = |h: &History| h.classify("fp3", "in", Some("base")).unwrap();
    assert_eq!(at_base(&h), Novelty::Unknown);
    h.record("fp3", "in", "c1", false).unwrap();
    assert_eq!(at_base(&h), Novelty::Unknown);
    h.record("fp3", "in-base", "base", true).unwrap();
    assert_eq!(at_base(&h), Novelty::New);
}

#[test]
fn new_when_there_is_no_base() {
    let (_d, h) = open();
    h.record("fp3", "in", "c1", false).unwrap();
    assert_eq!(h.classify("fp3", "in", None).unwrap(), Novelty::New);
}

#[test]
fn reopen_shares_table() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("index.db");
    History::open(&p)
        .unwrap()
        .record("fp", "in", "c", false)
        .unwrap();
    assert_eq!(
        History::open(&p)
            .unwrap()
            .classify("fp", "x", Some("c"))
            .unwrap(),
        Novelty::BaseFailing
    );
}
