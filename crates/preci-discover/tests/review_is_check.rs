//! `preci init` leaves steps out of `.preci.yml` that are no checks. A check that only hosted CI runs
//! has to stay in it: without it, signoff takes the commit for fully checked.

mod common;

use common::discover_step as discover;
use preci_core::config::Where;
use preci_testkit::fixture;

#[test]
fn a_hosted_check_is_not_left_out() {
    let steps = [
        "run: tox -e ${{ matrix.toxenv }}",
        "run: nox -s ${{ matrix.session }}",
        "run: ./gradlew ${{ matrix.task }}",
        "run: make ${{ matrix.target }}",
        "run: mvn -B ${{ matrix.goal }}",
        "run: make -j$(nproc)",
        "run: npm run ${{ matrix.script }}",
        "run: npm run test:${{ matrix.part }}",
        "run: cargo test --features ${{ matrix.features }}",
        "run: bin/rails db:test:prepare test",
        "run: ./script/cibuild",
        "run: trivy fs --exit-code 1 .",
        "run: gitleaks detect",
        "run: terraform plan",
        "run: docker build .",
        "run: npx hereby runtests-parallel",
        "run: npx prisma validate",
        "run: cmake --build build --config Release",
        "uses: gitleaks/gitleaks-action@v2",
        "uses: aquasecurity/trivy-action@master",
        "uses: github/codeql-action/analyze@v3",
        "uses: super-linter/super-linter@v7",
        "uses: cypress-io/github-action@v6",
        "uses: ./.github/actions/ci",
    ];
    let jobs = [
        "uses: ./.github/workflows/ci.yml",
        "uses: ./.github/workflows/build.yml",
        "uses: acme/shared/.github/workflows/node-ci.yml@v1",
        "uses: acme/shared/.github/workflows/tests.yml@v1",
    ];
    let mut text = String::from("on: push\njobs:\n");
    for (i, step) in steps.iter().enumerate() {
        text.push_str(&format!(
            "  c{i}:\n    runs-on: ubuntu-latest\n    steps:\n      - {step}\n"
        ));
    }
    for (i, job) in jobs.iter().enumerate() {
        text.push_str(&format!("  c{}:\n    {job}\n", steps.len() + i));
    }
    let fx = fixture("empty");
    fx.write(".github/workflows/checks.yml", &text);
    let checks = discover(&fx.repo).unwrap();
    let all = [&steps[..], &jobs[..]].concat();
    assert_eq!(checks.len(), all.len());
    let lost: Vec<_> = checks
        .iter()
        .zip(&all)
        .filter(|(c, _)| c.def.r#where == Where::Remote && !c.is_check())
        .map(|(_, step)| step)
        .collect();
    assert!(
        lost.is_empty(),
        "{} of {} left out: {lost:#?}",
        lost.len(),
        all.len()
    );
}

/// Checks behind words that sound like an install, a download or a release.
#[test]
fn a_check_that_looks_like_something_else_is_not_left_out() {
    let steps = [
        "curl -fsS -o /dev/null http://localhost:3000/healthz",
        "curl --fail --output /dev/null https://localhost/health",
        "goreleaser release --snapshot --clean",
        "goreleaser release --skip=publish",
        "goreleaser check",
        "cargo install --path . --locked",
        "go install ./...",
        "pip install .",
        "npm install -g .",
        "kubectl apply --dry-run=server -f k8s",
        "helm upgrade --install x ./chart --dry-run",
        "wrangler deploy --dry-run",
        "cdk deploy --no-execute",
        "twine check dist/*",
        "npm publish --dry-run",
        "npm audit",
        "pip check",
        "uv lock --check",
        "uv sync --check",
        "conda run -n x pytest",
        "nix-shell --run pytest",
        "sudo pytest",
        "sudo -u postgres pytest",
        "env -i pytest",
        "time -p pytest",
        "if pytest; then echo ok; fi",
        "x=$(pytest)",
        "echo \"$(pytest)\"",
        "cat <(pytest)",
        "echo x | sh",
        "cargo fetch && $CMD",
        "cargo fetch || exit 1",
        "cargo fetch; ./x",
        "git fetch\ntest -z \"$(git log --oneline origin/main..HEAD --grep fixup)\"",
        "git diff --exit-code",
        "git diff --quiet || exit 1",
        "git submodule foreach pytest",
        "git submodule foreach 'cargo test'",
        "echo ok\npython - <<PY\nassert 1\nPY",
        "docker compose up --exit-code-from tests",
        "docker run x pytest",
        "ansible-playbook deploy --syntax-check",
        "brew test x",
        "brew install --build-from-source ./x.rb",
        "gh pr checks",
        "source ./tests.sh",
        "eval \"$T\"",
        "xargs -n1 pytest",
        "${{ matrix.cmd }}",
        "sudo ${{ matrix.cmd }}",
        "npm ${{ matrix.cmd }}",
        "npm install-ci-test",
        "npm it",
        "mount x && ./y",
        "terraform apply -auto-approve && ./smoke",
    ];
    let mut text = String::from("on: push\njobs:\n");
    for (i, step) in steps.iter().enumerate() {
        text.push_str(&format!(
            "  c{i}:\n    runs-on: ubuntu-latest\n    steps:\n      - run: |\n"
        ));
        for line in step.lines() {
            text.push_str(&format!("          {line}\n"));
        }
    }
    let fx = fixture("empty");
    fx.write(".github/workflows/checks.yml", &text);
    let checks = discover(&fx.repo).unwrap();
    let names: Vec<_> = checks.iter().map(|c| &c.name).collect();
    assert_eq!(checks.len(), steps.len(), "{names:?}");
    let lost: Vec<_> = checks
        .iter()
        .zip(&steps)
        .filter(|(c, _)| c.def.r#where == Where::Remote && !c.is_check())
        .map(|(_, step)| step)
        .collect();
    assert!(
        lost.is_empty(),
        "{} of {} left out: {lost:#?}",
        lost.len(),
        steps.len()
    );
}

/// An action whose name starts with `setup-` is taken for the setup of a tool and isn't even listed.
#[test]
fn an_action_that_sets_up_and_tests_is_listed() {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/checks.yml",
        "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: acme/setup-and-test@v1\n      - uses: ./.github/actions/setup-and-test\n",
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(checks.len(), 2);
}
