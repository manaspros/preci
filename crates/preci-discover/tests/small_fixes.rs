//! Smaller findings of the review of the discovery of real repos.

mod common;

use common::{CI, found, held, here, job, package};
use preci_core::config::CheckKind;

fn with_env(env: &str) -> Vec<String> {
    let step = format!("{{ run: npm test, env: {{ {env} }} }}");
    let ci = job("", &[&step]);
    let files = [(CI, &*ci), ("package.json", &package(&[("test", "jest")]))];
    held(&files)
}

/// A sentence that denies production is about a secret. Elsewhere it can be the name of the place.
#[test]
fn a_denial_counts_only_for_a_secret() {
    // Still a name that preci doesn't know, so a person is asked.
    let secret = with_env("JWT_SECRET: test-secret-not-for-production");
    assert_eq!(secret, ["j/npm-test: Unclear", "test: Unclear"]);
    for env in ["TENANT: do-not-use-prod", "APP_DB: never-use-in-prod"] {
        assert_eq!(with_env(env)[0], "j/npm-test: RealUsers", "{env}");
    }
}

#[test]
fn rails_steps_in_single_quotes_are_read() {
    let runner = "#!/usr/bin/env ruby\nrequire_relative '../config/boot'\nrequire 'active_support/continuous_integration'\nCI = ActiveSupport::ContinuousIntegration\nrequire_relative '../config/ci.rb'\n";
    let steps = "CI.run do\n  step 'Style', 'bin/rubocop'\n  step 'Deploy', 'kamal deploy'\nend\n";
    let files = [("bin/ci", runner), ("config/ci.rb", steps)];
    assert_eq!(here(&files), [""; 0]);
    assert_eq!(held(&files), ["ci: Publishes"]);
    // A line that is no plain step isn't guessed.
    let odd = "CI.run do\n  step 'Style', 'bin/rubocop'\n  step(\"Deploy\", *deploy)\nend\n";
    let files = [("bin/ci", runner), ("config/ci.rb", odd)];
    assert!(!here(&files).contains(&"ci: bin/ci".to_string()));
}

#[test]
fn a_build_is_no_lint_because_of_a_name() {
    let ci = job(
        "",
        &[
            "run: yarn workspace @medusajs/eslint-plugin build",
            "run: cargo build --locked -p clippy-helper",
            "{ name: Build the linter, run: cargo build --locked }",
        ],
    );
    for check in found(&[(CI, &ci)]) {
        assert_eq!(check.def.kind, CheckKind::Build, "{}", check.name);
    }
}
