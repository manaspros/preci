//! Workflows and actions of the repo itself, which a job calls with `uses: ./...`.

mod common;

use common::{CI, held, here, job};

const TESTS: &str = "\
on:
  workflow_call:
    inputs:
      dir: { type: string, default: api }
      slow: { type: boolean, default: false }
jobs:
  unit:
    runs-on: ubuntu-latest
    defaults: { run: { working-directory: '${{ inputs.dir }}' } }
    steps:
      - uses: actions/checkout@v4
      - run: cargo fetch
      - run: cargo test
      - { if: inputs.slow, run: cargo clippy }
";

#[test]
fn a_workflow_of_the_repo_is_read_with_its_inputs() {
    let caller = "on: push\njobs:\n  tests:\n    uses: ./.github/workflows/tests.yml\n    with: { dir: web }\n";
    let files = [(CI, caller), (".github/workflows/tests.yml", TESTS)];
    assert_eq!(
        here(&files),
        [
            "tests-unit/cargo-fetch: cargo fetch in web",
            "tests-unit/cargo-test: cargo test in web"
        ]
    );
    let caller = caller.replace("dir: web", "slow: true");
    let files = [(CI, &*caller), (".github/workflows/tests.yml", TESTS)];
    assert_eq!(here(&files).len(), 3, "{:?}", here(&files));
    assert!(here(&files)[0].ends_with("cargo fetch in api"));
}

/// What holds for the job that calls it holds for all of it.
#[test]
fn a_workflow_that_a_release_calls_stays_there() {
    for around in [
        "environment: production",
        "if: github.ref == 'refs/heads/main'",
    ] {
        let caller = format!(
            "on: push\njobs:\n  tests:\n    {around}\n    uses: ./.github/workflows/tests.yml\n"
        );
        let files = [(CI, &*caller), (".github/workflows/tests.yml", TESTS)];
        assert_eq!(here(&files), [""; 0], "{around}");
        assert!(!held(&files).is_empty());
    }
}

#[test]
fn a_file_that_calls_itself_or_is_missing() {
    let caller = "on: [push, workflow_call]\njobs:\n  a:\n    uses: ./.github/workflows/ci.yml\n  b:\n    uses: ./.github/workflows/none.yml\n  c:\n    uses: acme/ci/.github/workflows/x.yml@v1\n  d:\n    steps: [{ run: cargo test }]\n";
    let files = [(CI, caller)];
    assert_eq!(here(&files), ["d/cargo-test: cargo test"]);
    let held = held(&files);
    assert!(held.contains(&"b: Action".into()), "{held:?}");
    assert!(held.contains(&"c: Action".into()), "{held:?}");
}

#[test]
fn an_action_of_the_repo_is_read_step_by_step() {
    let action = "\
inputs:
  script: { default: clippy }
runs:
  using: composite
  steps:
    - uses: actions/setup-node@v4
    - { run: cargo fetch, shell: bash }
    - { run: 'cargo ${{ inputs.script }}', shell: bash }
";
    let ci = job(
        "",
        &[
            "uses: ./.github/actions/check",
            "{ uses: ./.github/actions/check, with: { script: check } }",
            "uses: ./.github/actions/own",
        ],
    );
    let files = [
        (CI, &*ci),
        (".github/actions/check/action.yml", action),
        (
            ".github/actions/own/action.yaml",
            "runs: { using: node20, main: index.js }",
        ),
    ];
    let here = here(&files);
    let has = |end: &str| here.iter().any(|c| c.ends_with(end));
    assert!(
        has("cargo fetch") && has("cargo clippy") && has("cargo check"),
        "{here:#?}"
    );
    assert_eq!(held(&files), ["j/own: Action"]);
}

/// Two jobs that run the same command. Once is enough here.
#[test]
fn the_same_command_of_two_jobs_runs_once() {
    let ci = "\
on: push
jobs:
  a:
    steps: [{ run: cargo fetch }, { run: cargo clippy }]
  b:
    needs: a
    steps: [{ run: cargo fetch }, { run: cargo test }]
  c:
    env: { TZ: UTC }
    steps: [{ run: cargo test }]
";
    assert_eq!(
        here(&[(CI, ci)]),
        [
            "a/cargo-fetch: cargo fetch",
            "a/cargo-clippy: cargo clippy",
            "b/cargo-test: cargo test",
            "c/cargo-test: cargo test"
        ]
    );
}

#[test]
fn a_workflow_that_two_others_call_runs_once() {
    let caller = "on: push\njobs:\n  ci:\n    uses: ./.github/workflows/tests.yml\n";
    let files = [
        (CI, caller),
        (".github/workflows/nightly.yml", caller),
        (".github/workflows/tests.yml", TESTS),
    ];
    assert_eq!(here(&files).len(), 2, "{:?}", here(&files));
}
