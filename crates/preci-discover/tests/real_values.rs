//! What `env:` says about a step: a dummy for the tests is no setting of production, and a real key
//! is never taken for a dummy. Only asks for the verdict: nothing here is ever run.

mod common;

use common::discover_step as discover;
use preci_core::config::Where;
use preci_discover::Note;
use preci_testkit::fixture;

/// For each step with these variables: `here`, `here without X`, or the reason.
fn verdicts(steps: &[(&[(&str, &str)], &str)]) -> Vec<String> {
    let mut text = String::from("on: push\njobs:\n  j:\n    steps:\n");
    for (i, (env, run)) in steps.iter().enumerate() {
        text.push_str(&format!(
            "      - name: s{i}\n        run: {run}\n        env:\n"
        ));
        for (name, value) in *env {
            text.push_str(&format!("          {name}: {value:?}\n"));
        }
    }
    let fx = fixture("empty");
    fx.write(".github/workflows/ci.yml", &text);
    let found = discover(&fx.repo).unwrap();
    assert_eq!(found.len(), steps.len());
    let verdicts = found.iter().map(|c| match (&c.def.r#where, &c.note) {
        (Where::Local, Some(Note::Without(names))) => format!("here without {}", names.join(" ")),
        (Where::Local, _) => "here".into(),
        (_, Some(Note::NotHere(n))) => format!("{:?}", n.why),
        other => panic!("{other:?}"),
    });
    verdicts.collect()
}

fn with_env(env: &[(&str, &str)], run: &str) -> String {
    verdicts(&[(env, run)]).remove(0)
}

/// Values with the form of a real key are put together here: GitHub's scanner refuses files that hold one.
fn key(start: &str, rest: &str) -> &'static str {
    [start, rest].concat().leak()
}

/// `NAME=start of the value: verdict` for `npm test` with one variable each.
fn each(all: &[(&str, &str)]) -> Vec<(bool, String)> {
    let steps: Vec<_> = all
        .iter()
        .map(|v| (std::slice::from_ref(v), "cargo test"))
        .collect();
    let got = verdicts(&steps).into_iter().zip(all);
    got.map(|(got, (name, value))| {
        (
            got.starts_with("here"),
            format!("{name}={value:.12}: {got}"),
        )
    })
    .collect()
}

#[test]
fn a_dummy_for_the_tests_is_no_production_setting() {
    let all = [
        ("APP_SECRET", "test-app-secret-not-for-production"),
        ("JWT_SECRET", "not-used-in-production"),
        ("SESSION_SECRET", "do-not-use-in-prod"),
        ("SECRET_KEY", "insecure-key-never-in-production"),
        ("STRIPE_SECRET_KEY", "sk_test_dummy"),
        ("STRIPE_SECRET_KEY", key("sk_test_", "12345678901234567890")),
        ("AWS_ACCESS_KEY_ID", "test"),
        ("AWS_SECRET_ACCESS_KEY", "localstack"),
        ("OPENAI_API_KEY", "fake-key-for-ci-0123456789"),
        ("NEXTAUTH_SECRET", "secret"),
        (
            "DATABASE_URL",
            "postgresql://user:pass@localhost:5432/dummy",
        ),
        (
            "DATABASE_URL",
            "postgres://placeholder:placeholder@localhost:5432/placeholder",
        ),
    ];
    // preci doesn't know these names, so a person is asked. Nothing calls them real.
    let other: Vec<_> = each(&all)
        .into_iter()
        .filter(|(_, said)| !said.ends_with(": Unclear"))
        .collect();
    assert!(other.is_empty(), "{other:#?}");
}

#[test]
fn a_real_key_or_place_is_never_taken_for_a_dummy() {
    let all = [
        ("APP_ENV_NAME", "production"),
        ("DB_NAME", "test-production"),
        ("DB_NAME", "app_production"),
        ("TARGET", "not-staging-but-production"),
        ("APP_SECRET", "production-not-for-tests"),
        ("TARGET", "non-production"),
        ("TARGET", "not-production"),
        (
            "STRIPE_SECRET_KEY",
            key("sk_live_", "4eC39HqLyjWDarjtT1zdp7dc"),
        ),
        ("PAYMENT", key("sk_live_", "4eC39HqLyjWDarjtT1zdp7dc")),
        ("DEPLOY_KEY", "test"),
        (
            "AWS_SECRET_ACCESS_KEY",
            key("wJalrXUtnFEMIK7MDENG", "bPxRfiCYz9kQ2mVtLs8d"),
        ),
        ("AWS_ACCESS_KEY_ID", key("AKIA", "IOSFODNN7QWERTYU")),
        (
            "RAILWAY_TOKEN",
            key("8f3ad2c1-77be-", "4f0e-9d53-1b2c3d4e5f60"),
        ),
        ("FLY_API_TOKEN", key("FlyV1", "fm2lJPECAAAAAAAAE4zxBC7")),
        ("VERCEL_TOKEN", key("a8Kx02mQpL5v", "Tz91RnYcW3eU")),
        (
            "SOMETHING",
            key("ghp_", "16C7e42F292c6912E7710c838347Ae178B4a"),
        ),
        (
            "SOMETHING",
            key("xoxb-", "2154537752-215453775298-x7Yd9QzLm2"),
        ),
        (
            "SENTRY_AUTH_TOKEN",
            key("5f1c7b0e9a2d4c6f", "b8e3a1d0c9b7f5e3"),
        ),
        ("DATABASE_URL", "postgres://dummy:dummy@localhost:5432/app"),
        ("DATABASE_URL", "postgres://user:pass@db.acme.dev/dummy"),
    ];
    let runs: Vec<_> = each(&all).into_iter().filter(|(here, _)| *here).collect();
    assert!(runs.is_empty(), "{runs:#?}");
}

/// No program reads a name that the project made up. The step doesn't use it, so it runs without it.
#[test]
fn a_variable_of_the_project_that_the_step_does_not_use_is_left_out() {
    let features = "--no-default-features --features minimal,bugreport";
    let env = [("MSRV_FEATURES", features), ("CI_DIR", "_cicd")];
    assert_eq!(
        with_env(&env, "cargo fmt -- --check"),
        "here without CI_DIR MSRV_FEATURES"
    );
    assert_ne!(with_env(&env, "cargo test $MSRV_FEATURES"), "here");
    let heap = [("NODE_HEAP_HIGH", "--max-old-space-size=8192")];
    assert_eq!(
        with_env(&heap, "cargo clippy"),
        "here without NODE_HEAP_HIGH"
    );
    // These names are read as code or as options, so nothing changes for them.
    let runs: Vec<_> = each(&[
        ("NODE_OPTIONS", "--require ./x"),
        ("RUSTFLAGS", "-C linker=x"),
        ("PYTEST_ADDOPTS", "--exec=x;y"),
        ("BASH_ENV", "{x}"),
    ])
    .into_iter()
    .filter(|(here, _)| *here)
    .collect();
    assert!(runs.is_empty(), "{runs:#?}");
}

/// The form of a key says that it is real, whatever else stands in it.
#[test]
fn a_known_form_of_a_key_comes_before_the_word_test() {
    let said = |name, value| with_env(&[(name, value)], "cargo test");
    let stripe = key("sk_live_", "test51Habcdefgh12345678");
    assert_eq!(said("STRIPE_KEY", stripe), "RealUsers");
    let github = key("ghp_", "testAbCdEfGh1234567890abcdef");
    assert_eq!(said("GH_PAT", github), "RealUsers");
    let example = key("AKIA", "IOSFODNN7EXAMPLE");
    assert_eq!(said("AWS_ACCESS_KEY_ID", example), "Unclear");
}
