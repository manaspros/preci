//! `memory` of a check and `on_no_resources`.

use preci_core::config::{OnNoResources, parse_config, parse_memory};

#[test]
fn amounts_of_memory() {
    assert_eq!(parse_memory("4GB"), Some(4 << 30));
    assert_eq!(parse_memory("900MB"), Some(900 << 20));
    for wrong in ["4", "GB", "-1GB", "0GB", "lots", ""] {
        assert_eq!(parse_memory(wrong), None, "{wrong}");
    }
}

#[test]
fn both_settings_are_read_and_push_is_the_default() {
    let plain = parse_config("version: 1\nchecks:\n  a:\n    run: [x]\n").unwrap();
    assert_eq!(plain.on_no_resources, OnNoResources::Push);
    assert_eq!(plain.checks["a"].memory, None);
    let set = parse_config(
        "version: 1\non_no_resources: block\nchecks:\n  a:\n    run: [x]\n    memory: 2GB\n",
    )
    .unwrap();
    assert_eq!(set.on_no_resources, OnNoResources::Block);
    assert_eq!(set.checks["a"].memory, Some(2 << 30));
    // The stricter of two is the greater.
    assert!(OnNoResources::Block > OnNoResources::Push);
}

#[test]
fn a_wrong_amount_says_what_a_right_one_looks_like() {
    let e = parse_config("version: 1\nchecks:\n  a:\n    run: [x]\n    memory: much\n")
        .unwrap_err()
        .to_string();
    assert!(e.contains("4GB"), "{e}");
}
