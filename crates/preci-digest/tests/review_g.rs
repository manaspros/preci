//! Review G: a run in which the computer lacked memory for many checks still fits the digest.

use preci_core::report::RunReport;
use preci_digest::render_agent;
use serde_json::{Value, json};

fn short(n: usize) -> Value {
    json!({
        "name": format!("integration-tests-of-package-{n}"),
        "status": "failed", "duration_ms": 1000, "exit_code": 1, "log_path": "x.log",
        "failures": [], "tests_run": null,
        "resources": { "retried": true, "shortage": {
            "of": "memory", "proven": true, "computer": true,
            "why": "the linker asked for more memory and got none. It used up to 4.1 GB, while this computer still had 300 MB",
            "running": ["node 3.1 GB", "chrome 2.4 GB", "lint of a-repo-with-a-long-name"],
        }},
    })
}

#[test]
fn many_unchecked_checks_fit_and_keep_the_next_step() {
    for count in [1, 5, 40] {
        let checks: Vec<Value> = (0..count).map(short).collect();
        let report: RunReport = serde_json::from_value(json!({
            "id": "r_1", "commit": "c", "base": null, "started_at": "", "duration_ms": 1,
            "checks": checks, "guard": [], "compliance": "compliant", "config_hash": "h",
        }))
        .unwrap();
        let text = render_agent(&report);
        assert!(text.chars().count() <= 1600, "{count}: {text}");
        assert!(text.contains("NOT CHECKED"), "{count}: {text}");
        assert!(
            text.contains("the push goes ahead unchecked"),
            "{count}: {text}"
        );
    }
}
