//! Review E, included from `tests/evals.rs` for its bench.

use super::*;

/// The check prints a variable that holds a secret. Its name is what decides whether it is hidden.
#[test]
fn e_secrets_under_other_common_names_are_hidden() {
    let mut shown = Vec::new();
    for name in [
        "GH_PAT",
        "DB_PASS",
        "PGPASSWORD",
        "SERVICE_CREDENTIALS",
        "BASIC_AUTH",
        "OPENAI_KEYS",
        "DATABASE_URL",
    ] {
        let b = Bench::new();
        let mut def = shell(&format!("echo {} ", var(name)));
        def.env.insert(name.into(), KEY.into());
        let o = b.run(&def);
        assert_eq!(o.result.verdict, EvalVerdict::Passed, "{:?}", o.result);
        if log_of(&o).contains(KEY) {
            shown.push(name);
        }
    }
    assert!(shown.is_empty(), "in the log as they are: {shown:?}");
}
