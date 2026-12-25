//! Tests that get secrets, a database or an address in hosted CI don't run here without them.

mod common;

use common::{CI, found, here, job, package};
use preci_core::config::Where;
use preci_discover::offers;

/// The commands that run here, and those that are offered.
fn split(files: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
    let found = found(files);
    let runs = found.iter().filter(|c| c.def.r#where == Where::Local);
    let runs = runs.map(|c| c.def.run.join(" ")).collect();
    (
        runs,
        offers(&found).into_iter().map(|o| o.command).collect(),
    )
}

fn workflow(env: &str, step: &str) -> String {
    let env: String = env.lines().map(|l| format!("  {l}\n")).collect();
    job("", &[step]).replace("jobs:\n", &format!("env:\n{env}jobs:\n"))
}

#[test]
fn a_test_without_its_secrets_is_an_offer() {
    let scripts = package(&[("test", "jest"), ("lint", "eslint .")]);
    for env in [
        "AWS_SECRET_ACCESS_KEY: ${{ secrets.AWS_SECRET_ACCESS_KEY }}",
        "S3_BUCKET_NAME: ${{ secrets.S3_BUCKET_NAME }}",
        "STRIPE_KEY: ${{ secrets.STRIPE_KEY }}",
        "AWS_REGION: ${{ vars.AWS_REGION }}",
    ] {
        let ci = workflow(env, "run: npm test");
        let (runs, offers) = split(&[(CI, &ci), ("package.json", &scripts)]);
        assert_eq!(runs, ["npm run lint"], "{env}");
        assert_eq!(offers, ["npm test"], "{env}");
        // A linter needs none of them.
        let ci = workflow(env, "run: npx eslint .");
        assert_eq!(here(&[(CI, &ci)]).len(), 1, "{env}");
    }
    let step = "{ run: npm test, env: { GH_TOKEN: '${{ secrets.GITHUB_TOKEN }}' } }";
    let (runs, offers) = split(&[(CI, &job("", &[step])), ("package.json", &scripts)]);
    assert_eq!(
        (runs, offers),
        (vec!["npm run lint".into()], vec!["npm test".into()])
    );
    // It only makes the same tests faster.
    let ci = workflow("TURBO_TOKEN: ${{ secrets.TURBO_TOKEN }}", "run: npm test");
    let (runs, _) = split(&[(CI, &ci), ("package.json", &scripts)]);
    assert!(runs.contains(&"npm test".into()), "{runs:?}");
}

#[test]
fn a_setting_with_an_unusual_value_is_passed_on_exactly() {
    let scripts = package(&[("test", "jest")]);
    for (name, value) in [
        ("NODE_CONFIG", r#"{"db":{"name":"app_test"}}"#),
        ("TEST_SCHEMA", "ci_#1"),
    ] {
        let step = format!("{{ run: npm test, env: {{ {name}: '{value}' }} }}");
        let found = found(&[(CI, &job("", &[&step])), ("package.json", &scripts)]);
        let runs = found.iter().filter(|c| c.def.r#where == Where::Local);
        for check in runs {
            let given = check.def.env.get(name).map(String::as_str);
            assert_eq!(given, Some(value), "{:?}", check.name);
        }
    }
}

#[test]
fn a_test_held_for_its_settings_does_not_come_back_without_them() {
    let scripts = package(&[("test", "jest")]);
    for env in [
        "API_URL: 'https://api.acme.dev'",
        "TENANT: '${{ vars.TENANT }}'",
        "DATABASE_URL: '${{ secrets.DATABASE_URL }}'",
    ] {
        let step = format!("{{ run: npm test, env: {{ {env} }} }}");
        let (runs, offers) = split(&[(CI, &job("", &[&step])), ("package.json", &scripts)]);
        assert_eq!(runs, [""; 0], "{env}");
        assert_eq!(offers, ["npm test"], "{env}");
    }
    let top = "services: { db: { image: 'postgres:16' } }\nenv: { DATABASE_URL: 'postgres://postgres@localhost/app' }";
    for step in ["run: ./ci/run-suite.sh", "uses: acme/run-tests@v1"] {
        let ci = job(top, &[step]);
        let (runs, _) = split(&[(CI, &ci), ("go.mod", "module x\n")]);
        assert_eq!(runs, [""; 0], "{step}");
    }
}
