mod common;

use common::discover_step as discover;
use preci_core::config::{CheckKind, Where};
use preci_discover::{DiscoveredCheck, Note, Source, Why};
use preci_testkit::fixture;

fn by_name<'a>(checks: &'a [DiscoveredCheck], name: &str) -> &'a DiscoveredCheck {
    checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no check named {name}; got {:?}", names(checks)))
}

fn names(checks: &[DiscoveredCheck]) -> Vec<&str> {
    checks.iter().map(|c| c.name.as_str()).collect()
}

const PRECI_YML: &str = "version: 1\nchecks:\n  unit:\n    run: [\"npm\", \"test\"]\n    kind: test\n  lint:\n    run: [\"npm\", \"run\", \"lint\"]\n";

#[test]
fn prefers_preci_yml() {
    let fx = fixture("node-vitest");
    fx.write(".preci.yml", PRECI_YML);
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(names(&checks), ["unit", "lint"]);
    assert!(checks.iter().all(|c| c.source == Source::PreciYml));
    assert_eq!(by_name(&checks, "unit").origin, ".preci.yml#unit");
    assert_eq!(by_name(&checks, "unit").def.run, ["npm", "test"]);
}

#[test]
fn preci_yml_beats_ci_entry_and_does_not_merge() {
    let fx = fixture("make-bin-ci");
    fx.write(".preci.yml", PRECI_YML);
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(names(&checks), ["unit", "lint"]);
}

#[test]
fn invalid_preci_yml_is_an_error_not_a_fallthrough() {
    let fx = fixture("node-vitest");
    fx.write(".preci.yml", "version: 7\n");
    let err = discover(&fx.repo).unwrap_err().to_string();
    assert!(err.contains("preci doctor"), "{err}");
}

#[test]
fn preci_yml_without_checks_falls_through() {
    let fx = fixture("node-vitest");
    fx.write(".preci.yml", "version: 1\n");
    let checks = discover(&fx.repo).unwrap();
    assert!(!checks.is_empty());
    assert!(checks.iter().all(|c| c.source == Source::Scripts));
}

#[test]
fn bin_ci_entry() {
    let fx = fixture("make-bin-ci");
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].name, "ci");
    assert_eq!(checks[0].def.run, ["bin/ci"]);
    assert_eq!(checks[0].source, Source::CiEntry);
    assert_eq!(checks[0].origin, "bin/ci");
}

#[test]
fn make_ci_entry_when_no_bin_ci() {
    let fx = fixture("make-bin-ci");
    std::fs::remove_file(fx.dir.path().join("bin/ci")).unwrap();
    let _ = std::fs::remove_file(fx.dir.path().join("bin/ci.cmd"));
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].def.run, ["make", "ci"]);
    assert_eq!(checks[0].source, Source::CiEntry);
}

#[test]
fn npm_run_ci_entry() {
    let fx = fixture("node-vitest");
    fx.write(
        "package.json",
        r#"{"scripts":{"ci":"npm test","test":"vitest run"}}"#,
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(names(&checks), ["ci"]);
    assert_eq!(checks[0].def.run, ["npm", "run", "ci"]);
    assert_eq!(checks[0].source, Source::CiEntry);
}

#[test]
fn just_and_mise_ci_entries() {
    let fx = fixture("empty");
    fx.write("justfile", "build := \"x\"\nci: build\n    echo hi\n");
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(checks[0].def.run, ["just", "ci"]);

    let fx = fixture("empty");
    fx.write("mise.toml", "[tasks.ci]\nrun = \"echo hi\"\n");
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(checks[0].def.run, ["mise", "run", "ci"]);
}

#[test]
fn make_variable_named_ci_is_not_a_target() {
    let fx = fixture("empty");
    fx.write("Makefile", "ci := 1\nall:\n\techo hi\n");
    assert!(discover(&fx.repo).unwrap().is_empty());
}

#[test]
fn workflow_run_steps() {
    let fx = fixture("gh-workflow");
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(
        names(&checks),
        ["build/lint", "build/test", "build/unknown"]
    );
    assert!(!checks.is_empty());
    assert!(checks.iter().all(|c| c.source == Source::Workflow));

    let lint = by_name(&checks, "build/lint");
    assert_eq!(held(lint).map(|h| h.0), Some(Why::Unclear));
    assert_eq!(lint.def.run, ["git --version && echo \"lint ok\""]);
    assert!(lint.def.shell);
    assert_eq!(lint.origin, ".github/workflows/ci.yml#build");
    assert_eq!(by_name(&checks, "build/test").def.kind, CheckKind::Test);

    // `uses: actions/setup-node` is dropped.
    assert!(checks.iter().all(|c| !c.name.contains("setup")));
    // `uses: some/unknown@v1` cannot run here.
    let unknown = by_name(&checks, "build/unknown");
    assert_eq!(unknown.def.r#where, Where::Remote);
}

#[test]
fn workflow_maps_known_wrapper_actions() {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/lint.yml",
        "name: lint\non: push\njobs:\n  go:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - uses: golangci/golangci-lint-action@v6\n",
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].name, "go/golangci-lint-action");
    assert_eq!(checks[0].def.run, ["golangci-lint", "run"]);
    assert!(!checks[0].def.shell);
    assert_eq!(checks[0].def.r#where, Where::Local);
    assert_eq!(checks[0].def.kind, CheckKind::Lint);
}

#[test]
fn workflow_expressions_and_duplicate_names() {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yaml",
        "on: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: make one\n      - run: make one\n      - run: echo ${{ secrets.TOKEN }}\n      - name: In dir\n        working-directory: app\n        run: |\n          npm ci\n          npm test\n",
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(
        names(&checks),
        [
            "t/make-one",
            "t/make-one-2",
            "t/echo-secrets-token",
            "t/in-dir"
        ]
    );
    assert_eq!(
        by_name(&checks, "t/echo-secrets-token").def.r#where,
        Where::Remote
    );
    let in_dir = by_name(&checks, "t/in-dir");
    assert_eq!(in_dir.def.cwd.as_deref(), Some(std::path::Path::new("app")));
    assert_eq!(in_dir.def.run, ["npm ci\nnpm test"]);
}

#[test]
fn malformed_workflow_is_a_clear_error() {
    let fx = fixture("empty");
    fx.write(".github/workflows/ci.yml", "jobs: [unclosed\n");
    let err = discover(&fx.repo).unwrap_err().to_string();
    assert!(err.contains(".github/workflows/ci.yml"), "{err}");
    assert!(err.contains("preci doctor"), "{err}");
}

#[test]
fn package_scripts() {
    let fx = fixture("node-vitest");
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(names(&checks), ["test", "lint", "typecheck"]);
    assert!(checks.iter().all(|c| c.source == Source::Scripts));
    assert_eq!(by_name(&checks, "test").def.run, ["npm", "test"]);
    assert_eq!(by_name(&checks, "test").def.kind, CheckKind::Test);
    assert_eq!(by_name(&checks, "lint").def.run, ["npm", "run", "lint"]);
    assert_eq!(by_name(&checks, "lint").def.kind, CheckKind::Lint);
    assert_eq!(
        by_name(&checks, "typecheck").def.run,
        ["npm", "run", "typecheck"]
    );
    assert_eq!(by_name(&checks, "typecheck").def.kind, CheckKind::Typecheck);
    assert_eq!(by_name(&checks, "lint").origin, "package.json#scripts.lint");
}

#[test]
fn package_scripts_use_the_lockfile_package_manager() {
    let fx = fixture("node-vitest");
    fx.write("pnpm-lock.yaml", "lockfileVersion: 9\n");
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(by_name(&checks, "test").def.run, ["pnpm", "test"]);
    assert_eq!(by_name(&checks, "lint").def.run, ["pnpm", "run", "lint"]);
}

#[test]
fn conventions() {
    let cases: [(&str, &[&str]); 3] = [
        ("rust-cargo", &["cargo", "test"]),
        ("go-mod", &["go", "test", "./..."]),
        ("python-pytest", &["pytest"]),
    ];
    for (name, want) in cases {
        let fx = fixture(name);
        let checks = discover(&fx.repo).unwrap();
        assert_eq!(checks.len(), 1, "{name}: {:?}", names(&checks));
        assert_eq!(checks[0].def.run, want, "{name}");
        assert_eq!(checks[0].name, "test", "{name}");
        assert_eq!(checks[0].def.kind, CheckKind::Test, "{name}");
        assert_eq!(checks[0].source, Source::Convention, "{name}");
    }
}

#[test]
fn empty_repo_ok() {
    let fx = fixture("empty");
    assert_eq!(discover(&fx.repo).unwrap(), vec![]);
}

#[test]
fn workflow_steps_chain_and_jobs_follow_needs() {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yml",
        "on: [push]\njobs:\n  test:\n    needs: [lint, empty]\n    steps:\n      - uses: actions/checkout@v4\n      - run: cargo fetch\n      - run: cargo test\n  lint:\n    steps:\n      - run: cargo clippy\n      - run: cargo fmt --check\n  empty:\n    needs: lint\n    steps:\n      - uses: actions/checkout@v4\n",
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(
        names(&checks),
        [
            "test/cargo-fetch",
            "test/cargo-test",
            "lint/cargo-clippy",
            "lint/cargo-fmt-check"
        ]
    );
    let deps = |n: &str| by_name(&checks, n).def.depends_on.clone();
    // `lint` is declared after `test`, and `empty` has no kept steps, so it passes `lint` through.
    assert_eq!(deps("test/cargo-fetch"), ["lint/cargo-fmt-check"]);
    assert_eq!(deps("test/cargo-test"), ["test/cargo-fetch"]);
    assert!(deps("lint/cargo-clippy").is_empty());
    assert_eq!(deps("lint/cargo-fmt-check"), ["lint/cargo-clippy"]);
}

#[test]
fn non_ci_workflows_are_skipped() {
    let fx = fixture("empty");
    for (file, on) in [
        ("release.yml", "release:\n    types: [published]"),
        ("nightly.yml", "schedule:\n    - cron: '0 0 * * *'"),
        ("after.yml", "workflow_run:\n    workflows: [ci]"),
    ] {
        fx.write(
            &format!(".github/workflows/{file}"),
            &format!("on:\n  {on}\njobs:\n  j:\n    steps:\n      - run: npm publish\n"),
        );
    }
    assert!(discover(&fx.repo).unwrap().is_empty());

    fx.write(
        ".github/workflows/pr.yml",
        "on:\n  pull_request:\n    branches: [main]\njobs:\n  j:\n    steps:\n      - run: npm test\n",
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(names(&checks), ["j/npm-test"]);
}

#[test]
fn conditional_steps_are_remote() {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  j:\n    steps:\n      - run: cargo test\n      - if: github.ref == 'refs/heads/main'\n        run: npm run deploy\n",
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(by_name(&checks, "j/cargo-test").def.r#where, Where::Local);
    assert_eq!(
        by_name(&checks, "j/npm-run-deploy").def.r#where,
        Where::Remote
    );
}

#[test]
fn npm_init_placeholder_test_script_is_not_a_check() {
    let fx = fixture("empty");
    fx.write(
        "package.json",
        r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1","lint":"eslint ."}}"#,
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(names(&checks), ["lint"]);
}

#[test]
fn taskfile_tasks() {
    let fx = fixture("empty");
    fx.write(
        "Taskfile.yml",
        "version: '3'\ntasks:\n  build:\n    cmds: [echo b]\n  test:\n    cmds: [echo t]\n  check:\n    cmds: [echo c]\n",
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(names(&checks), ["test", "check"]);
    assert_eq!(checks[0].def.run, ["task", "test"]);
    assert_eq!(checks[0].source, Source::Scripts);
    assert_eq!(checks[0].origin, "Taskfile.yml#test");
}

#[test]
fn lefthook_prefers_pre_push() {
    let fx = fixture("empty");
    fx.write(
        "lefthook.yml",
        "pre-commit:\n  commands:\n    fmt:\n      run: echo f\npre-push:\n  commands:\n    test:\n      run: echo t\n",
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(names(&checks), ["pre-push"]);
    assert_eq!(checks[0].def.run, ["lefthook", "run", "pre-push"]);

    let fx = fixture("empty");
    fx.write(
        "lefthook.yml",
        "pre-commit:\n  commands:\n    fmt:\n      run: echo f\n",
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(checks[0].def.run, ["lefthook", "run", "pre-commit"]);
}

#[test]
fn pre_commit_config() {
    let fx = fixture("empty");
    fx.write(".pre-commit-config.yaml", "repos: []\n");
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(names(&checks), ["pre-commit"]);
    assert_eq!(checks[0].def.run, ["pre-commit", "run", "--all-files"]);
    assert_eq!(checks[0].source, Source::Scripts);
}

// ---- what a workflow's step may do on the user's computer -----------------------------------

/// `local`, or the reason why it doesn't run here.
fn verdict(check: &DiscoveredCheck) -> String {
    match (&check.def.r#where, &check.note) {
        (Where::Local, None) => "local".into(),
        (Where::Local, Some(Note::Without(names))) => format!("local without {}", names.join(" ")),
        (Where::Remote, Some(Note::NotHere(n))) => format!("{:?}: {}", n.why, n.line),
        other => panic!("{}: {other:?}", check.name),
    }
}

/// The checks of one workflow file, each as `name = verdict`.
fn verdicts(workflow: &str) -> Vec<String> {
    let fx = fixture("empty");
    fx.write(".github/workflows/ci.yml", workflow);
    let checks = discover(&fx.repo).unwrap();
    checks
        .iter()
        .map(|c| format!("{} = {}", c.name, verdict(c)))
        .collect()
}

#[test]
fn steps_of_a_push_workflow_that_change_the_world_stay_off_this_computer() {
    let steps = [
        ("npm publish", "Publishes"),
        ("git push origin HEAD:release", "Publishes"),
        ("docker push acme/web", "Publishes"),
        ("terraform apply -auto-approve", "Publishes"),
        ("sudo apt-get install -y jq", "Installs"),
        ("npm install -g pnpm", "Installs"),
        ("rm -rf ~/.cache/app", "Outside"),
        ("git config --global core.autocrlf false", "Settings"),
        ("python -m pip install pytest", "Installs"),
    ];
    for (step, why) in steps {
        let got = verdicts(&format!(
            "on: push\njobs:\n  j:\n    steps:\n      - name: Step\n        run: {step}\n"
        ));
        assert_eq!(got, [format!("j/step = {why}: {step}")], "{step}");
    }
}

/// Shortened from the workflows of well-known projects and GitHub's own starter workflows.
#[test]
fn real_workflows() {
    let cases: [(&str, &str, &[&str]); 7] = [
        (
            "starter: python package",
            "on:\n  push:\n    branches: [main]\npermissions:\n  contents: read\njobs:\n  build:\n    steps:\n      - uses: actions/checkout@v4\n      - name: Install dependencies\n        run: |\n          python -m pip install --upgrade pip\n          if [ -f requirements.txt ]; then pip install -r requirements.txt; fi\n      - name: Lint with flake8\n        run: |\n          # stop the build if there are errors\n          flake8 . --count --select=E9 --show-source\n          flake8 . --count --exit-zero\n      - name: Test with pytest\n        run: pytest\n",
            &[
                "build/install-dependencies = Installs: python -m pip install --upgrade pip",
                "build/lint-with-flake8 = Unclear: # stop the build if there are errors",
                "build/test-with-pytest = local",
            ],
        ),
        (
            "starter: npm publish",
            "on: push\njobs:\n  build:\n    steps:\n      - run: npm ci\n      - run: npm test\n  publish-npm:\n    needs: build\n    steps:\n      - run: npm ci\n      - run: npm publish\n        env:\n          NODE_AUTH_TOKEN: ${{secrets.npm_token}}\n",
            &[
                "build/npm-ci = Unclear: npm ci",
                "build/npm-test = Unclear: npm test",
                "publish-npm/npm-ci = ReleaseJob: publish-npm",
                "publish-npm/npm-publish = Publishes: npm publish",
            ],
        ),
        (
            "starter: gradle and dotnet",
            "on: pull_request\njobs:\n  build:\n    steps:\n      - run: chmod +x gradlew\n      - run: ./gradlew build\n      - run: dotnet test --no-build --verbosity normal\n",
            &[
                "build/chmod-x-gradlew = Unclear: chmod +x gradlew",
                "build/gradlew-build = Unclear: ./gradlew build",
                "build/dotnet-test-no-build-verbosity-normal = local",
            ],
        ),
        (
            "starter: laravel",
            "on: push\njobs:\n  tests:\n    steps:\n      - name: Copy .env\n        run: php -r \"file_exists('.env') || copy('.env.example', '.env');\"\n      - name: Execute tests\n        env:\n          DB_CONNECTION: sqlite\n        run: vendor/bin/phpunit\n",
            &[
                "tests/copy-env = Unclear: php -r \"file_exists('.env') || copy('.env.example', '.env');\"",
                "tests/execute-tests = Unclear: DB_CONNECTION: sqlite",
            ],
        ),
        (
            "a coverage step after the tests",
            "on: push\njobs:\n  test:\n    steps:\n      - run: go test -coverprofile=c.out ./...\n      - uses: codecov/codecov-action@v5\n      - run: bash <(curl -s https://codecov.io/bash)\n      - if: failure()\n        run: cat npm-debug.log\n      - if: failure()\n        uses: slackapi/slack-github-action@v2\n",
            &[
                "test/go-test-coverprofile-c-out = local",
                "test/codecov-action = Action: codecov/codecov-action@v5",
                "test/bash-curl-s-https-codecov-io-bash = Installs: bash <(curl -s https://codecov.io/bash)",
            ],
        ),
        (
            "pages and terraform",
            "on: push\njobs:\n  plan:\n    steps:\n      - run: terraform fmt -check\n      - run: terraform init\n      - run: terraform plan -input=false\n  site:\n    environment: github-pages\n    steps:\n      - run: npm run build\n  comment:\n    permissions:\n      pull-requests: write\n    steps:\n      - run: npm test\n      - run: ./scripts/ci.sh\n",
            &[
                "plan/terraform-fmt-check = local",
                "plan/terraform-init = Unclear: terraform init",
                "plan/terraform-plan-input-false = Unclear: terraform plan -input=false",
                "site/npm-run-build = ReleaseJob: environment: github-pages",
                "comment/npm-test = Unclear: npm test",
                "comment/scripts-ci-sh = Unclear: ./scripts/ci.sh",
            ],
        ),
        (
            "names of jobs",
            "on: push\njobs:\n  build-and-deploy:\n    steps:\n      - run: npm run build\n      - run: ./ci.sh\n      - run: npx wrangler deploy\n  staging:\n    name: Deploy to staging\n    steps:\n      - run: npm run build\n      - uses: golangci/golangci-lint-action@v6\n",
            &[
                "build-and-deploy/npm-run-build = Unclear: npm run build",
                "build-and-deploy/ci-sh = Unclear: ./ci.sh",
                "build-and-deploy/npx-wrangler-deploy = Publishes: npx wrangler deploy",
                "staging/npm-run-build = ReleaseJob: Deploy to staging",
                "staging/golangci-lint-action = ReleaseJob: Deploy to staging",
            ],
        ),
    ];
    let mut wrong = vec![];
    for (name, workflow, want) in cases {
        let got = verdicts(workflow);
        if got != want {
            wrong.push((name, got));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn conditions_that_hold_in_a_normal_run_are_none() {
    let got = verdicts(
        "on: push\njobs:\n  j:\n    if: always()\n    steps:\n      - name: a\n        if: ${{ !cancelled() }}\n        run: cargo test\n      - name: b\n        if: success()\n        run: cargo test\n      - name: c\n        if: failure()\n        run: cargo test\n      - name: d\n        if: github.ref == 'refs/heads/main'\n        run: cargo test\n      - name: e\n        if: ${{ always() && matrix.os == 'x' }}\n        run: cargo test\n  cleanup:\n    if: failure()\n    needs: j\n    steps:\n      - run: cargo test\n",
    );
    assert_eq!(
        got,
        [
            "j/a = local",
            "j/b = local",
            "j/d = Condition: github.ref == 'refs/heads/main'",
            "j/e = Condition: ${{ always() && matrix.os == 'x' }}",
        ]
    );
}

#[test]
fn a_variable_that_only_github_knows_is_left_out_unless_the_step_needs_it() {
    let step = |name: &str, value: &str, run: &str| {
        verdicts(&format!(
            "on: push\njobs:\n  j:\n    steps:\n      - name: s\n        env:\n          CI: 1\n          {name}: ${{{{ {value} }}}}\n        run: {run}\n"
        ))
    };
    assert_eq!(
        step("DB", "matrix.os == 'x' && 'y' || ''", "cargo test"),
        ["j/s = local without DB"]
    );
    assert_eq!(
        step("DB", "matrix.db", "cargo test $DB"),
        ["j/s = OnlyOnGitHub: DB: ${{ matrix.db }}"]
    );
    assert_eq!(
        step("TOKEN", "secrets.TOKEN", "cargo test"),
        ["j/s = OnlyOnGitHub: TOKEN: ${{ secrets.TOKEN }}"]
    );

    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  j:\n    env:\n      OS: ${{ matrix.os }}\n      CI: 1\n    steps:\n      - run: cargo test\n",
    );
    let checks = discover(&fx.repo).unwrap();
    let env: Vec<_> = checks[0].def.env.iter().collect();
    assert_eq!(env, [(&"CI".to_string(), &"1".to_string())]);
}

#[test]
fn a_check_waits_only_for_checks_that_run_here() {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  a:\n    steps:\n      - name: lint\n        run: cargo clippy\n      - name: push\n        run: git push\n      - name: test\n        run: cargo test\n      - name: publish\n        run: npm publish\n  b:\n    needs: a\n    steps:\n      - name: global\n        run: npm i -g x\n      - name: fmt\n        run: cargo fmt --check\n  c:\n    needs: b\n    steps:\n      - name: publish\n        run: npm publish\n  d:\n    needs: c\n    steps:\n      - name: build\n        run: cargo build\n",
    );
    let checks = discover(&fx.repo).unwrap();
    let deps = |n: &str| by_name(&checks, n).def.depends_on.clone();
    assert_eq!(deps("a/test"), ["a/lint"]);
    assert_eq!(deps("a/publish"), ["a/test"]);
    assert_eq!(deps("b/fmt"), ["a/test"]);
    // Nothing of `c` runs here, so `d` waits for what `c` waits for.
    assert_eq!(deps("d/build"), ["b/fmt"]);
    for check in &checks {
        for dep in &check.def.depends_on {
            assert_eq!(by_name(&checks, dep).def.r#where, Where::Local, "{dep}");
        }
    }
}

#[test]
fn a_push_of_tags_only_is_a_release() {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/x.yml",
        "on:\n  push:\n    tags: ['v*']\njobs:\n  j:\n    steps:\n      - run: npm test\n",
    );
    assert!(discover(&fx.repo).unwrap().is_empty());
    fx.write(
        ".github/workflows/x.yml",
        "on:\n  push:\n    tags: ['v*']\n    branches: [main]\njobs:\n  j:\n    steps:\n      - run: npm test\n",
    );
    assert_eq!(discover(&fx.repo).unwrap().len(), 1);
}

#[test]
fn what_preci_yml_says_is_left_as_it_is() {
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        "version: 1\nchecks:\n  ship:\n    run: [\"npm publish\"]\n    shell: true\n",
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(checks[0].def.r#where, Where::Local);
    assert_eq!(checks[0].note, None);
}

/// What a workflow and a job set for all of their steps counts for each step.
#[test]
fn a_step_is_judged_with_what_the_workflow_and_the_job_set() {
    let of = |top: &str, job: &str, step: &str| {
        verdicts(&format!(
            "on: push\n{top}\njobs:\n  j:\n    {job}\n    steps:\n      - name: Step\n        run: cargo test\n        {step}\n"
        ))
        .join("; ")
    };
    let local = "j/step = local";
    let shell = |s: &str| format!("j/step = Shell: shell: {s}");
    let push = "j/step = Publishes: PUSH: true";
    assert_eq!(of("env: { CI: true }", "", "shell: bash -e {0}"), local);
    assert_eq!(of("env: { PUSH: true }", "", ""), push);
    assert_eq!(of("", "env: { PUSH: true }", ""), push);
    assert_eq!(of("", "", "env: { PUSH: true }"), push);

    let pwsh = "defaults: { run: { shell: pwsh } }";
    assert_eq!(of(pwsh, "", ""), shell("pwsh"));
    assert_eq!(of("", pwsh, ""), shell("pwsh"));
    assert_eq!(of("", "", "shell: cmd"), shell("cmd"));
    assert_eq!(of("", "", "shell: bash -c x {0}"), shell("bash -c x {0}"));
    // The closest one counts.
    assert_eq!(of(pwsh, "", "shell: sh"), local);

    let up = "defaults: { run: { working-directory: ../x } }";
    let outside = "j/step = Outside: working-directory: ../x";
    assert_eq!(of(up, "", ""), outside);
    assert_eq!(of("", up, ""), outside);
    assert_eq!(of(up, "", "working-directory: web"), local);
}

/// preci runs one line in `cmd` on Windows. A second line makes it use bash everywhere.
#[test]
fn a_step_that_asks_for_bash_gets_it() {
    let run = |shell: &str, text: &str| {
        let fx = fixture("empty");
        fx.write(
            ".github/workflows/ci.yml",
            &format!("on: push\njobs:\n  j:\n    steps:\n      - run: {text}\n{shell}"),
        );
        discover(&fx.repo).unwrap()[0].def.run.join("")
    };
    assert_eq!(run("", "npm test"), "npm test");
    let two = "set -e\nnpm test; echo done";
    assert_eq!(run("", "npm test; echo done"), two);
    let bash = "        shell: bash\n";
    assert_eq!(run(bash, "npm test"), "set -eo pipefail\nnpm test");
    let options = "        shell: bash -e {0}\n";
    assert_eq!(run(options, "npm test"), "set -e\nnpm test");
    // Several lines run in bash anyway.
    let two = "|\n          npm ci\n          npm test";
    assert_eq!(run(bash, two).trim(), "npm ci\nnpm test");
}

/// A step that doesn't run here is still a check unless all of it is known to be none. Signoff would
/// mark a commit without a check that is missing in the file.
#[test]
fn a_remote_step_is_a_check_or_only_a_step() {
    let step = |name: &str, run: &str| {
        let fx = fixture("empty");
        let name = match name {
            "" => String::new(),
            name => format!("name: {name}\n        "),
        };
        fx.write(
            ".github/workflows/ci.yml",
            &format!("on: push\njobs:\n  test:\n    steps:\n      - {name}{run}\n"),
        );
        let found = discover(&fx.repo).unwrap();
        assert_eq!(found[0].def.r#where, Where::Remote, "{run}");
        found[0].is_check()
    };
    let mut wrong = vec![];
    for (name, run) in [
        ("", "run: pip install x && pytest"),
        ("", "run: npm run build && npm publish"),
        ("", "run: sudo npm test"),
        ("", "run: docker compose run app pytest"),
        ("", "run: docker compose up --exit-code-from tests"),
        ("", "run: npx cypress run --record"),
        ("", "run: make test DESTDIR=/x"),
        ("", "run: npm run test:prod"),
        ("", "run: cargo test $FLAGS"),
        ("", "run: ./tools/shellcheck-all.sh $X"),
        ("", "run: npm run gen && git diff --exit-code"),
        ("", "{ run: npm test, if: github.actor == 'x' }"),
        ("Test on a phone", "run: ./phone.sh"),
        ("Check install.sh", "run: ./look.sh"),
        ("", "uses: acme/lint-action@v1"),
        ("", "uses: docker/build-push-action@v6"),
        ("", "run: ./run.sh"),
        ("Upload test results", "run: ./send.sh"),
        ("", "run: curl -f http://localhost:80/health"),
        ("", "run: curl https://x.dev/test | sh"),
        ("", "run: docker compose up -d --wait"),
        ("", "run: rustup run nightly cargo test"),
        ("", "run: conda run -n x pytest"),
        ("", "run: npm publish --dry-run --tag $T"),
        ("", "run: kubectl apply --dry-run=server -f x"),
        ("", "run: ansible-playbook --check x.yml"),
        ("", "run: fastlane ios test"),
        ("", "run: git config --global a.b c && test -f /x"),
        ("", "run: git config --global a.b c && exit 1"),
    ] {
        let run = run.strip_prefix("{ ").map_or(run.to_string(), |r| {
            r.trim_end_matches(" }").replace(", if:", "\n        if:")
        });
        if !step(name, &run) {
            wrong.push(format!("a check: {name} {run}"));
        }
    }
    for (name, run) in [
        ("", "run: git config --global core.autocrlf false"),
        ("", "run: git add tests"),
        ("", "run: git commit -m test"),
        ("", "run: python -m pip install pytest"),
        ("", "run: npx playwright install --with-deps"),
        ("", "run: cargo install cargo-nextest"),
        ("", "run: rustup component add clippy"),
        ("", "run: npm publish"),
        ("", "run: twine upload dist/*"),
        (
            "",
            "run: sudo apt-get update && sudo apt-get install -y -qq jq",
        ),
        ("", "run: brew install cypress"),
        ("", "run: aws s3 cp dist s3://x --recursive"),
        ("", "run: kubectl apply -f x"),
        ("", "run: gh release create v1"),
        ("", "run: curl -fsSLo x https://x.dev/x"),
        ("", "run: cp .env.test .env"),
        ("", "run: echo test > x"),
        ("Install test tools", "run: pip install -r test.txt"),
        ("", "uses: codecov/codecov-action@v5"),
        ("", "uses: docker/login-action@v3"),
    ] {
        if step(name, run) {
            wrong.push(format!("only a step: {name} {run}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// On GitHub the database of a job is empty. Here its address is the user's own. What only reads the
/// source runs all the same, without the address.
#[test]
fn only_linters_of_a_job_with_a_database_run_here() {
    let here = [
        "cargo fmt --all --check",
        "cargo clippy -- -D warnings",
        "prettier --check .",
        "biome ci .",
        "eslint .",
        "tsc --noEmit",
        "ruff check .",
        "python -m mypy src",
        "rubocop",
        "go vet ./...",
        "terraform fmt -check",
        "vendor/bin/phpstan analyse",
        "cargo fmt --check && cargo clippy",
    ];
    let not_here = [
        "cargo test",
        "npm run lint",
        "make lint",
        "npm test",
        "npm run build",
        "npm ci",
        "pytest",
        "go test ./...",
        "cargo clippy && cargo test",
        "bin/rails test",
        "./scripts/lint.sh",
        "echo ok",
    ];
    // They need no database either, but a person is asked.
    let asked = [
        "cargo +nightly clippy -- -D warnings",
        "npx --yes prettier@3 --check .",
        "npx @biomejs/biome ci .",
        "pnpm exec eslint .",
        "uv run ruff check .",
        "bundle exec rubocop",
        "test -z \"$(gofmt -l .)\"",
    ];
    for text in asked {
        let checks = steps_with(&[], "PGHOST: localhost", &[&format!("run: {text}")]);
        assert_eq!(held(&checks[0]).map(|h| h.0), Some(Why::Unclear), "{text}");
    }
    for around in [
        "services: { db: { image: postgres } }",
        "container: node:22",
    ] {
        for (runs, texts) in [(true, &here[..]), (false, &not_here[..])] {
            for text in texts {
                let fx = fixture("empty");
                fx.write(
                    ".github/workflows/ci.yml",
                    &format!("on: push\njobs:\n  a:\n    {around}\n    env: {{ DATABASE_URL: \"postgres://a:b@postgres:5432/x\", PGHOST: postgres, CI: \"1\" }}\n    steps:\n      - run: {text:?}\n"),
                );
                let found = discover(&fx.repo).unwrap();
                let local = found[0].def.r#where == Where::Local;
                assert_eq!(local, runs, "{text}: {:?}", found[0].note);
                if runs {
                    assert_eq!(
                        found[0].def.env.keys().collect::<Vec<_>>(),
                        ["CI"],
                        "{text}"
                    );
                } else {
                    assert!(
                        found[0].is_check() || ["npm ci", "echo ok"].contains(text),
                        "{text}"
                    );
                }
            }
        }
    }
}

/// Copies of this repo's workflows as they were on 2026-12-24.
#[test]
fn this_repos_own_workflows() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/this-repo");
    let read = |file: &str| {
        std::fs::read_to_string(dir.join(file))
            .unwrap()
            .replace("\r\n", "\n")
    };
    let fx = fixture("empty");
    for file in ["ci.yml", "e2e.yml", "release.yml"] {
        fx.write(&format!(".github/workflows/{file}"), &read(file));
    }
    let checks = discover(&fx.repo).unwrap();
    let mut got = String::new();
    for c in &checks {
        got.push_str(&format!("{}\n    {}\n", c.name, verdict(c)));
        if !c.def.depends_on.is_empty() {
            got.push_str(&format!("    after {}\n", c.def.depends_on.join(", ")));
        }
    }
    let test = by_name(&checks, "check/test");
    // Its job has a Postgres.
    assert_eq!(test.def.r#where, Where::Remote);
    assert!(test.is_check());
    assert_eq!(test.def.run, ["cargo test --workspace"]);
    assert_eq!(got, read("expected.txt"), "{got}");
}

/// The checks of a workflow with one job of these steps, in a repo with these files.
fn steps_with(files: &[(&str, &str)], env: &str, steps: &[&str]) -> Vec<DiscoveredCheck> {
    let fx = fixture("empty");
    for (path, text) in files {
        fx.write(path, text);
    }
    let mut text = format!("on: push\njobs:\n  a:\n    env: {{ {env} }}\n    steps:\n");
    for step in steps {
        text.push_str(&format!("      - {step}\n"));
    }
    fx.write(".github/workflows/ci.yml", &text);
    discover(&fx.repo).unwrap()
}

fn held(check: &DiscoveredCheck) -> Option<(Why, Option<&str>)> {
    match &check.note {
        Some(Note::NotHere(n)) => Some((n.why, n.check.as_deref())),
        _ => None,
    }
}

#[test]
fn package_scripts_are_read() {
    let scripts = r#"{"scripts":{
        "lint": "eslint \"src/**/*.ts\" --fix",
        "check": "tsc && npm run lint",
        "pretest": "cross-env CI=1 prettier --write .",
        "test": "vitest run",
        "build": "vite build",
        "postbuild": "npm publish",
        "format:check": "prettier --check .",
        "unit": "node scripts/release-notes.js && jest --testPathIgnorePatterns release publish",
        "types": "wrangler types && tsc",
        "e2e": "npm run e2e"
    }}"#;
    let root = [("package.json", scripts)];
    let web = [("web/package.json", scripts), ("package.json", "{}")];
    let eslint = Some((Why::Rewrites, Some("npx eslint \"src/**/*.ts\"")));
    let no_form = Some((Why::Rewrites, None));
    let pnpm = Some((Why::Rewrites, Some("pnpm exec eslint \"src/**/*.ts\"")));
    let yarn = Some((Why::Rewrites, Some("yarn eslint \"src/**/*.ts\"")));
    for (files, step, want) in [
        (&root[..], "run: npm run lint", eslint),
        (&root, "run: npm run check", eslint),
        (&root, "run: pnpm lint", pnpm),
        (&root, "run: yarn lint", yarn),
        (&root, "run: npx c8 npm run lint", eslint),
        (
            &root,
            "run: npm test",
            Some((Why::Rewrites, Some("npx cross-env CI=1 prettier --check ."))),
        ),
        (&root, "run: npm run build", Some((Why::Publishes, None))),
        (&root, "run: npm run format:check", None),
        // Nobody reads another language here, so the name of the file counts.
        (&root, "run: npm run unit", Some((Why::Publishes, None))),
        (&root, "run: npm run types", Some((Why::Unclear, None))),
        (&root, "run: npm run e2e", Some((Why::EndToEnd, None))),
        // Not found, so nobody knows what it would do.
        (&root, "run: npm run test:unit", Some((Why::Unclear, None))),
        (&[], "run: npm run lint", Some((Why::Unclear, None))),
        (
            &[("web/package.json", "no json")],
            "run: cd web && npm run lint",
            Some((Why::Unclear, None)),
        ),
        // In another folder.
        (&web, "run: npm run lint", Some((Why::Unclear, None))),
        (&web, "run: cd web && npm run lint", no_form),
        (
            &web,
            "run: (cd web && npm ci) && npm run lint",
            Some((Why::Unclear, None)),
        ),
        (&web, "run: npm --prefix web run lint", no_form),
        (
            &web,
            "{ run: npm run lint, working-directory: ./web }",
            eslint,
        ),
    ] {
        let checks = steps_with(files, "", &[step]);
        assert_eq!(held(&checks[0]), want, "{step}: {:?}", checks[0].note);
        assert!(checks[0].is_check(), "{step}");
    }

    // The same without a workflow, and for a script that would be the entry point.
    let fx = fixture("empty");
    fx.write(
        "package.json",
        r#"{"scripts":{"ci":"npm run lint && npm test","lint":"eslint . --fix","test":"jest"}}"#,
    );
    // `npx` would fetch a package that the lock file doesn't have.
    fx.write(
        "package-lock.json",
        r#"{"packages":{"node_modules/eslint":{"version":"9.0.0"}}}"#,
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(names(&checks), ["test", "lint", "ci"]);
    assert_eq!(held(&checks[0]), None);
    // The linter runs without its `--fix`, and the script with it is only offered.
    assert_eq!(held(&checks[1]), None);
    assert_eq!(checks[1].def.run, ["npx eslint ."]);
    assert_eq!(
        held(&checks[2]),
        Some((Why::Rewrites, Some("npx eslint .")))
    );
    assert_eq!(checks[2].def.r#where, Where::Remote);
}

#[test]
fn after_a_step_that_starts_a_database_only_linters_run_here() {
    let url = "DATABASE_URL: \"postgres://u@localhost/x\"";
    for start in [
        "run: docker compose -f ci.yml up -d db",
        "run: docker run --name db -dp 5432:5432 my/image",
        "run: sudo systemctl start postgresql.service",
        "run: |\n          cat <<EOF\n          x\n          EOF\n          docker-compose up -d",
        "uses: acme/setup-redis@v1",
    ] {
        let checks = steps_with(
            &[],
            "",
            &["run: cargo test", start, "run: cargo test", "run: eslint ."],
        );
        let why: Vec<_> = checks.iter().map(|c| held(c).map(|h| h.0)).collect();
        assert_eq!(why[0], None, "before {start}");
        assert_ne!(why[1], None, "{start}");
        assert_ne!(why[1], Some(Why::Services), "{start}");
        assert_eq!(why[2], Some(Why::Services), "after {start}");
        assert_eq!(why[3], None, "a linter after {start}");
    }
    // These start nothing that stays.
    for step in [
        "run: docker run --rm hadolint/hadolint",
        "run: docker build .",
        "uses: acme/setup-foo@v1",
    ] {
        let checks = steps_with(&[], "", &[step, "run: cargo test"]);
        assert_eq!(held(&checks[1]), None, "{step}");
    }

    // Nobody saw it start, but the address says enough.
    for (env, step, why) in [
        (url, "run: cargo test", Some(Why::Services)),
        ("PGHOST: localhost", "run: cargo test", Some(Why::Services)),
        (
            "DSN: \"mysql://root@127.0.0.1/x\"",
            "run: cargo test",
            Some(Why::Services),
        ),
        (
            "",
            "run: REDIS_URL=redis://localhost:6379 cargo test",
            Some(Why::Services),
        ),
        (
            "",
            "run: export MONGO_URL=mongodb://localhost && cargo test",
            Some(Why::Services),
        ),
        (url, "run: tsc --noEmit", None),
        (
            "API_URL: \"http://localhost:3000\"",
            "run: cargo test",
            Some(Why::Unclear),
        ),
        (
            "DATABASE_URL: \"sqlite://test.db\"",
            "run: cargo test",
            Some(Why::Unclear),
        ),
    ] {
        let checks = steps_with(&[], env, &[step]);
        assert_eq!(held(&checks[0]).map(|h| h.0), why, "{env} {step}");
    }
}

#[test]
fn node_env_production_is_for_builds() {
    let env = "NODE_ENV: production";
    for (env, step, why) in [
        (env, "run: npm run build", Why::Unclear),
        (env, "run: npm ci && npm run build", Why::Unclear),
        (env, "run: npx vite build", Why::Unclear),
        (env, "run: pnpm --filter web run build", Why::Unclear),
        (env, "run: npx eslint .", Why::Unclear),
        (env, "run: npm test", Why::RealUsers),
        (env, "run: npm run build && npm test", Why::RealUsers),
        (
            "",
            "run: NODE_ENV=production npm run build && npm test",
            Why::Unclear,
        ),
        (
            "",
            "run: NODE_ENV=production npx jest build",
            Why::RealUsers,
        ),
        (
            "",
            "run: export NODE_ENV=production && npm run e2e",
            Why::RealUsers,
        ),
    ] {
        let checks = steps_with(&[], env, &[step]);
        // A build is offered at most. Only with the tests does the value count as real.
        assert_eq!(held(&checks[0]).map(|h| h.0), Some(why), "{env} {step}");
    }
}

/// The checks for other workflows than the ones here, such as the newest of the default branch.
fn given(here: &[(&str, &str)], workflows: &[(&str, &str)]) -> Vec<DiscoveredCheck> {
    let fx = fixture("empty");
    for (path, text) in here {
        fx.write(path, text);
    }
    let texts = workflows
        .iter()
        .map(|(name, text)| (name.to_string(), text.to_string()));
    preci_discover::discover_with_workflows(&fx.repo, &texts.collect()).unwrap()
}

/// The gate for unknown commands, and what the scripts of the repo add, count here as well.
#[test]
fn given_workflows_are_judged_like_the_ones_in_the_repo() {
    let ci = "on: [push]\njobs:\n  j:\n    runs-on: ubuntu-latest\n    steps:\n      - run: npm test\n      - run: npm run e2e\n";
    let package = r#"{"scripts":{"test":"vitest run","e2e":"node ./deploy.js","lint":"eslint ."}}"#;
    let here = [("package.json", package)];
    let fx = fixture("empty");
    fx.write("package.json", package);
    fx.write(".github/workflows/ci.yml", ci);
    let seen = |checks: Vec<DiscoveredCheck>| -> Vec<String> {
        let line = |c: DiscoveredCheck| format!("{} {:?} {:?}", c.name, c.def.run, c.def.r#where);
        checks.into_iter().map(line).collect()
    };
    let usual = preci_discover::discover_detected(&fx.repo).unwrap();
    assert_eq!(seen(given(&here, &[("ci.yml", ci)])), seen(usual));
}

#[test]
fn a_called_workflow_is_read_from_the_given_ones() {
    let ci = "on: [push]\njobs:\n  call:\n    uses: ./.github/workflows/test.yml\n";
    let test = |run: &str| {
        format!(
            "on: [workflow_call]\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: {run}\n"
        )
    };
    let checks = given(
        &[(".github/workflows/test.yml", &test("cargo fmt --check"))],
        &[("ci.yml", ci), ("test.yml", &test("cargo clippy"))],
    );
    let runs: Vec<String> = checks.iter().map(|c| c.def.run.join(" ")).collect();
    assert_eq!(runs, ["cargo clippy"]);
}
