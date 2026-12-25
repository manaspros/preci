//! Conditions and values that hold for a normal push, so a step with them runs here too.

mod common;

use common::{CI, found, held, here, job};

/// Which of the conditions let a step run here. Each belongs to a step of the same job.
fn met(top: &str, conditions: &[&'static str]) -> Vec<&'static str> {
    let steps = conditions.iter().enumerate();
    let steps: Vec<String> = steps
        .map(|(i, c)| format!("{{ name: c{i}, if: \"{c}\", run: cargo test }}"))
        .collect();
    let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
    let here = here(&[(CI, &job(top, &steps))]);
    let runs = |i: usize| here.iter().any(|h| h.starts_with(&format!("j/c{i}: ")));
    let met = conditions.iter().enumerate().filter(|(i, _)| runs(*i));
    met.map(|(_, c)| *c).collect()
}

#[test]
fn a_condition_that_holds_for_a_normal_push() {
    let all = [
        "github.event_name == 'push'",
        "github.event_name == 'pull_request'",
        "github.event_name != 'schedule'",
        "github.event_name == 'push' || github.event_name == 'pull_request'",
        "${{ always() && github.event_name != 'workflow_dispatch' }}",
        "needs.changes.outputs.backend == 'true'",
        "needs.detect-changes.outputs.src != 'false'",
        "steps.filter.outputs.web == 'true'",
        "steps.changed-files.outputs.any_changed == 'true'",
        "needs.prepare.outputs.has-files-for-checks == 'true'",
        "needs.changed.outputs.should_skip != 'true'",
        "!needs.pre.outputs.should_skip",
        "needs.build.result == 'success'",
        "needs.build.result != 'failure'",
        "steps.cache.outputs.cache-hit != 'true'",
        "!contains(github.event.head_commit.message, '[skip ci]')",
        "!contains(github.event.pull_request.labels.*.name, 'no-tests')",
        "github.event.pull_request.draft == false",
        "!github.event.pull_request.draft",
        "github.repository == 'acme/app'",
        "github.repository_owner == 'acme'",
        "github.actor != 'dependabot[bot]'",
        "github.event.pull_request.head.repo.full_name != github.repository",
        "runner.os == 'Linux'",
        "runner.os != 'Windows'",
    ];
    assert_eq!(met("", &all), all);
}

#[test]
fn a_condition_that_only_some_runs_meet() {
    let all = [
        "github.ref == 'refs/heads/main'",
        "github.event_name == 'push' && github.ref == 'refs/heads/main'",
        "github.event_name == 'schedule'",
        "github.event_name == 'workflow_dispatch'",
        "github.event_name != 'push'",
        "github.event_name != 'pull_request'",
        "startsWith(github.ref, 'refs/tags/')",
        "contains(github.event.pull_request.labels.*.name, 'e2e')",
        "contains(github.event.head_commit.message, '[deploy]')",
        "needs.build.result == 'failure'",
        "needs.build.outputs.image == 'true'",
        "needs.changed.outputs.should_skip == 'true'",
        "needs.changed.outputs.should_skip",
        "steps.cache.outputs.cache-hit == 'true'",
        "github.event.pull_request.draft",
        "github.actor == 'dependabot[bot]'",
        "runner.os == 'Windows'",
        "vars.RUN_TESTS == 'true'",
        "inputs.deploy",
        "matrix.os == 'windows-latest'",
    ];
    assert_eq!(met("", &all), [""; 0]);
}

#[test]
fn a_condition_about_the_matrix() {
    let matrix = "strategy:\n  matrix:\n    os: [windows-latest, ubuntu-latest]\n    node: [20, 22]\n    include:\n      - { os: ubuntu-latest, node: 22, lint: true }";
    let yes = [
        "matrix.node == 22",
        "matrix.node == '20'",
        "matrix.lint",
        "matrix.os == 'ubuntu-latest'",
        "startsWith(matrix.os, 'ubuntu')",
        "matrix.os != 'windows-latest'",
    ];
    assert_eq!(met(matrix, &yes), yes);
    let no = [
        "matrix.node == 18",
        "matrix.docs",
        "matrix.os == 'windows-latest'",
        "startsWith(matrix.os, 'macos')",
    ];
    assert_eq!(met(matrix, &no), [""; 0]);

    // Without lists, each `include` is a leg.
    let legs = "strategy:\n  matrix:\n    include:\n      - { os: ubuntu-latest, docs: false }\n      - { os: ubuntu-24.04-arm, docs: true }";
    assert_eq!(met(legs, &["matrix.docs"]), ["matrix.docs"]);
}

/// One job for several commands is common: `npm run ${{ matrix.task }}`.
#[test]
fn each_command_of_a_matrix_is_a_check() {
    let tasks = "strategy: { matrix: { task: [lint, typecheck, 'test:e2e'] } }";
    let text = job(tasks, &["run: npm run ${{ matrix.task }}"]);
    let files = [
        (CI, &*text),
        (
            "package.json",
            r#"{"scripts":{"lint":"eslint .","typecheck":"tsc --noEmit","test:e2e":"playwright test"}}"#,
        ),
    ];
    assert_eq!(
        here(&files),
        [
            "j/npm-run-lint: npm run lint",
            "j/npm-run-typecheck: npm run typecheck"
        ]
    );
    assert_eq!(held(&files), ["j/npm-run-test-e2e: EndToEnd"]);

    let rust = "strategy: { matrix: { rust: [nightly, stable, beta] } }";
    let text = job(rust, &["run: cargo +${{ matrix.rust }} test"]);
    // These are offered, with the one that a person would take.
    let has = |text: &str, run: &str| {
        let all = preci_discover::offers(&found(&[(CI, text)]));
        all.iter().any(|o| o.command == run)
    };
    assert!(has(&text, "cargo +stable test"));
    let tox = "strategy: { matrix: { env: [py311, py312, lint] } }";
    let text = job(tox, &["run: tox -e ${{ matrix.env }}"]);
    assert!(has(&text, "tox -e lint"));
    assert_eq!(held(&[(CI, &text)]).len(), 2);
    // A part of the tests is no choice that anybody made for this computer.
    let shards = "strategy: { matrix: { shard: [1, 2, 3] } }";
    let text = job(
        shards,
        &["run: 'npx vitest run --shard=${{ matrix.shard }}/3'"],
    );
    assert_eq!(here(&[(CI, &text)]), [""; 0]);
}

#[test]
fn a_value_that_the_file_itself_gives() {
    let text = job(
        "env: { SRC: src, KEY: '${{ secrets.KEY }}' }\nstrategy: { matrix: { python: ['3.12'] } }",
        &[
            "run: 'ruff check ${{ env.SRC }}'",
            "run: 'mypy --python-version ${{ matrix.python }} src'",
            "run: 'pytest ${{ env.KEY }}'",
        ],
    );
    let files = [(CI, &*text)];
    let runs = here(&files);
    assert!(runs[0].ends_with(": ruff check src"), "{runs:?}");
    assert!(
        runs[1].ends_with(": mypy --python-version 3.12 src"),
        "{runs:?}"
    );
    assert_eq!(runs.len(), 2);

    let matrix = "strategy: { matrix: { include: [{ python: '3.13' }] } }";
    let run = |step: &str| here(&[(CI, &job(matrix, &[step]))]);
    let or = run("run: \"mypy --python-version ${{ matrix.tox || '3.12' }} src\"");
    assert!(
        or[0].ends_with(": mypy --python-version 3.12 src"),
        "{or:?}"
    );
    let worked_out = run("run: \"tox run -e ${{ matrix.tox || format('py{0}', matrix.python) }}\"");
    assert_eq!(worked_out, [""; 0]);
}

/// A key that stands above all jobs is often for one of them.
#[test]
fn a_key_of_the_whole_workflow_holds_tests_back_and_no_linter() {
    let run = |top: &str, step: &str| {
        let ci = format!("on: push\nenv:\n  {top}\njobs:\n  j:\n    steps:\n      - {step}\n");
        here(&[(CI, &ci)]).len()
    };
    let key = "TRANSLATE_KEY: ${{ secrets.TRANSLATE_KEY }}";
    // Without it, a test could take the person's own account.
    assert_eq!(run(key, "run: cargo test"), 0);
    assert_eq!(run(key, "run: eslint ."), 1);
    assert_eq!(run(key, "run: cargo test -- --key $TRANSLATE_KEY"), 0);
    let own = format!(
        "{{ run: cargo test, env: {{ {} }} }}",
        key.replace("${{", "'${{").replace("}}", "}}'")
    );
    assert_eq!(run("A: b", &own), 0);
    assert_eq!(run("DATABASE_URL: ${{ secrets.DB }}", "run: cargo test"), 0);
}
