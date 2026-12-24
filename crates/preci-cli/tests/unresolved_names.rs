//! A check that depends on something nobody defines must stop the run, not run without it.

use preci_testkit::{fake_tool_path, fixture, preci_command};

#[test]
fn an_org_check_that_is_missing_stops_the_run() {
    let fx = fixture("empty");
    let config = tempfile::tempdir().unwrap();
    let tool = serde_json::to_string(&fake_tool_path()).unwrap();
    fx.write(
        ".preci.yml",
        &format!(
            "org: {{ server: \"https://preci.acme.test\", bundle_keys: [\"ed25519:11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=\"] }}\nguard: warn\nchecks:\n  a: {{ run: [{tool}], depends_on: [secrets] }}\n"
        ),
    );
    let out = preci_command()
        .args(["run", "--agent"])
        .current_dir(fx.dir.path())
        .env("PRECI_CONFIG_DIR", config.path())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("depends on `secrets`"), "{text}");
    assert!(!text.contains("panicked"), "{text}");
}
