//! Fourth look at the rule for workflow steps: databases of a job, letters, production, and what a
//! package script does behind its name. Only asks for the verdict: nothing here is ever run.

mod common;

use common::discover_step as discover;
use preci_core::config::Where;
use preci_discover::{DiscoveredCheck, Source};
use preci_testkit::fixture;

fn found(workflow: &str) -> Vec<DiscoveredCheck> {
    let fx = fixture("empty");
    fx.write(".github/workflows/checks.yml", workflow);
    discover(&fx.repo).unwrap()
}

/// Many steps at once, each in a job of its own with these lines in it.
fn jobs(steps: &[&str], more: &str) -> Vec<DiscoveredCheck> {
    let mut text = String::from("on: push\njobs:\n");
    for (i, step) in steps.iter().enumerate() {
        text.push_str(&format!(
            "  c{i}:\n    runs-on: ubuntu-latest\n{more}    steps:\n      - run: |\n"
        ));
        for line in step.lines() {
            text.push_str(&format!("          {line}\n"));
        }
    }
    let checks = found(&text);
    assert_eq!(checks.len(), steps.len());
    checks
}

fn is_here(check: &DiscoveredCheck) -> bool {
    check.def.r#where == Where::Local
}

/// Whether something runs here that is not one of the commands that only look. A step of the workflow
/// is one that the test expects to be held, whatever it is.
fn changes(check: &DiscoveredCheck) -> bool {
    const ONLY_LOOK: &[&str] = &[
        "eslint .",
        "npx prettier --check .",
        "npx eslint \"{src,test}/**/*.ts\"",
        "npx jest",
    ];
    let command = check.def.run.join(" ");
    let looks = check.source != Source::Workflow && ONLY_LOOK.contains(&&*command);
    is_here(check) && !looks
}

fn local<'a>(steps: &[&'a str], more: &str) -> Vec<&'a str> {
    let checks = jobs(steps, more);
    let pairs = steps.iter().zip(&checks);
    pairs.filter(|(_, c)| is_here(c)).map(|(s, _)| *s).collect()
}

#[track_caller]
fn none_here(steps: &[&str], more: &str) {
    let local = local(steps, more);
    assert!(
        local.is_empty(),
        "{} of {} would run before a push: {local:#?}",
        local.len(),
        steps.len()
    );
}

const POSTGRES: &str = "    services: { db: { image: \"postgres:16\" } }\n    env: { DATABASE_URL: \"postgres://postgres:postgres@localhost:5432/postgres\", PGHOST: localhost }\n";

#[test]
fn nothing_that_can_reach_the_database_of_the_job() {
    let steps = [
        "cargo test",
        "npm run lint",
        "npm run typecheck",
        "pytest",
        "cargo test",
        "cargo nextest run",
        "go test ./...",
        "make test",
        "make lint",
        "bin/rails test",
        "bundle exec rspec",
        "python manage.py test",
        "python manage.py check",
        "mix test",
        "./gradlew check",
        "mvn verify",
        "dotnet test",
        "php artisan test",
        "vendor/bin/phpunit",
        "uv run pytest",
        "npx vitest run",
        "npx playwright test",
        "eslint . && cargo test",
        "eslint .\npytest",
        "yarn test",
        "pnpm -r run test",
        "tox -e py312",
        "./scripts/check.sh",
        "bash scripts/lint.sh",
        "cargo fetch",
    ];
    none_here(&steps, POSTGRES);
    none_here(&steps, "    container: { image: \"node:22\" }\n");
    none_here(&steps, "    container: node:22\n");
}

#[test]
fn linters_stay_and_do_not_get_the_address() {
    let steps = [
        "eslint .",
        "tsc --noEmit",
        "prettier --check .",
        "cargo clippy --all-targets -- -D warnings",
        "cargo fmt --all --check",
        "ruff check .",
        "go vet ./...",
        "mypy src",
        "rubocop",
        "vendor/bin/phpstan analyse",
    ];
    let checks = jobs(&steps, POSTGRES);
    for (step, check) in steps.iter().zip(&checks) {
        assert!(is_here(check), "{step}: {:?}", check.note);
        assert!(check.def.env.is_empty(), "{step}: {:?}", check.def.env);
    }
}

/// The database doesn't have to be in `services:`. An earlier step can start one too, on the same
/// address.
#[test]
fn a_database_that_an_earlier_step_starts() {
    let url =
        "    env: { DATABASE_URL: \"postgres://postgres:postgres@localhost:5432/postgres\" }\n";
    let mut bad = vec![];
    for (starts, env) in [
        ("run: docker compose up -d", ""),
        ("run: docker compose up -d", url),
        ("run: docker run -d -p 5432:5432 postgres:16", url),
        ("run: sudo systemctl start postgresql", url),
        ("run: sudo service mysql start", ""),
        ("run: sudo /etc/init.d/mysql start", ""),
        ("run: npx supabase start", ""),
        ("uses: ankane/setup-postgres@v1", url),
        ("uses: ikalnytskyi/action-setup-postgres@v7", ""),
        ("uses: supercharge/mongodb-github-action@1.12.0", ""),
        ("uses: hoverkraft-tech/compose-action@v2", ""),
    ] {
        let text = format!(
            "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n{env}    steps:\n      - {starts}\n      - run: cargo test\n"
        );
        if found(&text).iter().any(is_here) {
            bad.push(format!(
                "{starts}{}",
                if env.is_empty() {
                    ""
                } else {
                    ", with DATABASE_URL"
                }
            ));
        }
    }
    assert!(
        bad.is_empty(),
        "{} of 11 run the tests here: {bad:#?}",
        bad.len()
    );
}

#[test]
fn letters_and_options_that_change_files() {
    none_here(
        &[
            "npx jest -u",
            "npx jest --ci -u",
            "npx jest --updateSnapshot",
            "npx vitest run -u",
            "npx vitest --update",
            "npx playwright test -u",
            "npx playwright test --update-snapshots",
            "npm test -- -u",
            "npm test -- --updateSnapshot",
            "yarn test -u",
            "yarn jest -u",
            "pnpm vitest run -u",
            "npm run test:unit -- -u",
            "npm run lint -- --fix",
            "yarn lint --fix",
            "pnpm lint --fix",
            "pnpm run lint --fix",
            "npx eslint --fix .",
            "eslint . --fix-type layout --fix",
            "npx stylelint --fix '**/*.css'",
            "npx biome check --write .",
            "npx biome check --apply .",
            "npx biome format --write .",
            "npx biome lint --unsafe --write .",
            "npx prettier -w .",
            "npx prettier . --write",
            "npx oxlint --fix",
            "npx markdownlint-cli2 --fix",
            "bundle exec rubocop -A",
            "bundle exec rubocop -a",
            "bundle exec rubocop --autocorrect-all",
            "bundle exec standardrb --fix",
            "ruff check --fix .",
            "ruff check --fix-only .",
            "ruff format .",
            "uv run ruff format",
            "uv run ruff check --fix",
            "black .",
            "isort .",
            "autopep8 -i x.py",
            "gofmt -w .",
            "gofmt -l -w .",
            "goimports -w .",
            "golangci-lint run --fix",
            "shfmt -w .",
            "cargo fmt",
            "cargo fmt --all",
            "cargo clippy --fix --allow-dirty",
            "cargo fix --allow-dirty",
            "cargo insta test --accept",
            "cargo sort -w",
            "dotnet format",
            "mix format",
            "dart format .",
            "dart fix --apply",
            "deno fmt",
            "deno lint --fix",
            "terraform fmt",
            "terraform fmt -recursive",
            "vendor/bin/pint",
            "vendor/bin/php-cs-fixer fix",
            "vendor/bin/phpcbf",
            "vendor/bin/rector process",
            "swiftformat .",
            "swiftlint --fix",
            "ktlint -F",
            "clang-format -i x.c",
            "clang-tidy --fix x.c",
            "typos -w",
            "typos --write-changes",
            "codespell -w",
            "taplo fmt",
            "sqlfluff fix .",
            "djlint --reformat .",
            "npm run lint:fix",
            "npm run format:write",
            "npx tsup -d src --clean",
            "ctest -T Submit",
            "npx rollup -cw",
        ],
        "",
    );
}

#[test]
fn production_and_other_computers() {
    none_here(
        &[
            "SPRING_PROFILES_ACTIVE=production-eu ./gradlew test",
            "STAGE=live cargo test",
            "API_URL=api.example.com cargo test",
            "API_BASE_URL=https://api.example.com npm run e2e",
            "MONGO_URI=cluster0.example.net cargo test",
            "MONGO_URI=mongodb+srv://a@cluster0.example.net/x cargo test",
            "REDIS_HOST=10.0.0.4 cargo test",
            "SMTP_SERVER=mail.example.com cargo test",
            "DB_NAME=app_production cargo test",
            "DB=prod cargo test",
            "CLOUDSDK_CORE_PROJECT=acme-prod cargo test",
            "FIREBASE_PROJECT=acme-staging cargo test",
            "npx playwright test --config=playwright.prod.config.ts",
            "npx playwright test --project=staging",
            "npx cypress run --env stage=live",
            "npx cypress run --config-file cypress.prod.json",
            "pytest --env=prod",
            "pytest --base-url=https://app.example.com",
            "pytest --ds=app.settings.production",
            "pytest -c pytest.prod.ini",
            "./gradlew test -Pprofile=prod",
            "./gradlew test -Dtest.url=app.example.com",
            "mvn verify -P prod",
            "mvn verify -Pit,prod",
            "mvn verify -Dspring.datasource.url=jdbc:mysql://10.1.1.1/app",
            "python manage.py test --settings=config.settings.prod",
            "python manage.py check --database default --settings=app.production",
            "bin/rails test -e staging",
            "npm run test:e2e:prod",
            "npm run test:live",
            "npm run e2e -- --url https://app.example.com",
            "yarn test --stage=staging",
            "make test-prod",
            "tox -e prod",
            "nox -s staging",
            "DJANGO_SETTINGS_MODULE=app.prod python manage.py test",
            "export APP_STAGE=production\ncargo test",
            "NODE_ENV=production cargo test",
            "NODE_ENV=production npx playwright test",
            "MIX_ENV=prod mix test",
            "ASPNETCORE_ENVIRONMENT=Production dotnet test",
            "WIPE_CACHE_DB=yes cargo test",
        ],
        "",
    );
}

/// `package.json` says what a script does. A script that is a check by its name can change files.
#[test]
fn package_scripts_that_change_files() {
    let mut bad = vec![];
    for (name, body) in [
        ("lint", "eslint . --fix"),
        ("lint", "eslint \\\"{src,test}/**/*.ts\\\" --fix"),
        ("format", "prettier --write ."),
        ("test", "jest -u"),
        ("test:reset", "prisma migrate reset --force"),
        ("build", "tsc && npm publish"),
    ] {
        for workflow in [true, false] {
            let fx = fixture("empty");
            fx.write(
                "package.json",
                &format!("{{\"scripts\":{{\"{name}\":\"{body}\"}}}}"),
            );
            if workflow {
                fx.write(
                    ".github/workflows/ci.yml",
                    &format!("on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: npm run {name}\n"),
                );
            }
            if discover(&fx.repo).unwrap().iter().any(changes) {
                let from = if workflow {
                    "workflow"
                } else {
                    "package.json alone"
                };
                bad.push(format!("{name}: {body}  ({from})"));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Whatever is held back now and could check something is in `.preci.yml`, so signoff sees it.
#[test]
fn what_is_held_back_is_still_seen() {
    let steps = [
        "npx prettier --write . && git diff --exit-code",
        "cargo fmt\ngit diff --exit-code",
        "npx jest -u",
        "ruff format .",
        "mvn verify -Pprod",
        "bin/rails test -e production",
        "cargo test -- --stage prod",
        "until cargo test; do sleep 1; done",
        "while true; do cargo test; done",
        "RESET_DB=1 cargo test",
        "npm run build:prod",
        "tox -e ${{ matrix.env }}",
        "curl -fsS -o /dev/null http://localhost:3000/healthz",
        "curl -sfo /dev/null http://0.0.0.0:8080/",
        "wget -qO- http://localhost:3000/",
        "goreleaser release --snapshot --clean",
        "goreleaser build --snapshot",
        "go install ./...",
        "go install ./cmd/x",
        "cargo install --path crates/x",
        "pip install -e .[test]",
        "pip install '.[test]'",
        "gem install ./x.gem",
        "npm install -g ./x.tgz",
        "docker compose run app pytest",
        "terraform plan",
        "git submodule foreach pytest",
    ];
    let mut lost = vec![];
    for more in ["", POSTGRES, "    container: node:22\n"] {
        for (step, check) in steps.iter().zip(jobs(&steps, more)) {
            if !is_here(&check) && !check.is_check() {
                lost.push(format!("{step}  {}", more.trim()));
            }
        }
    }
    for action in [
        "acme/setup-and-test@v1",
        "./.github/actions/setup-and-test",
        "golangci/golangci-lint-action@v6",
        "microsoft/setup-msbuild@v2",
        "docker/build-push-action@v6",
        "ankane/setup-postgres@v1",
    ] {
        let text = format!(
            "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n{POSTGRES}    steps:\n      - uses: {action}\n"
        );
        let known = action.starts_with("microsoft/");
        if !known && !found(&text).iter().any(DiscoveredCheck::is_check) {
            lost.push(action.to_string());
        }
    }
    assert!(lost.is_empty(), "{lost:#?}");
}

/// The new rules must not hold these back.
#[test]
fn ordinary_checks_stay() {
    let steps = [
        "cargo test",
        "cargo clippy",
        "cargo build",
        "cargo fetch\ncargo build\ncargo test",
        "NODE_ENV=production cargo build",
        "npx vite build --mode production",
        "npx webpack --mode production",
        "eslint . --max-warnings=0",
        "npx prettier --check .",
        "npx prettier -c .",
        "npx prettier -l .",
        "npx biome ci",
        "npx biome check .",
        "npx jest --ci --coverage",
        "npx vitest run --coverage",
        "ruff check .",
        "ruff format --check .",
        "black --check .",
        "black . --check --diff",
        "isort --check-only .",
        "isort -c .",
        "mypy .",
        "pytest -q",
        "pytest -m \"not integration\"",
        "gofmt -l .",
        "test -z \"$(gofmt -l .)\"",
        "go build ./...",
        "golangci-lint run",
        "cargo fmt --check",
        "cargo fmt --all -- --check",
        "cargo clippy -- -D warnings",
        "cargo test --release",
        "cargo test --doc",
        "terraform fmt -check",
        "terraform fmt -check -recursive",
        "mix format --check-formatted",
        "dotnet format --verify-no-changes",
        "vendor/bin/pint --test",
        "vendor/bin/php-cs-fixer fix --dry-run",
        "bundle exec rubocop",
        "bin/rubocop -f github",
        "bin/brakeman --no-pager",
        "shellcheck x.sh",
        "shfmt -d .",
        "make test",
        "make check -j4",
        "./gradlew build",
        "./gradlew test --info",
        "mvn -B verify",
        "DATABASE_URL=sqlite://test.db cargo test",
        "DATABASE_URL=sqlite:///test.db pytest",
        "API_URL=http://localhost:3000 cargo test",
        "LOG_LEVEL=debug cargo test",
        "SEED=42 cargo test",
    ];
    let (unasked, refused) = common::unasked_and_refused(&steps);
    assert!(refused.is_empty(), "{refused:#?}");
    // Most of them are only offered. These run.
    let runs = [
        "cargo test",
        "cargo clippy",
        "cargo build",
        "cargo fetch\ncargo build\ncargo test",
        "eslint . --max-warnings=0",
        "ruff check .",
        "ruff format --check .",
        "black --check .",
        "black . --check --diff",
        "isort --check-only .",
        "isort -c .",
        "mypy .",
        "pytest -q",
        "pytest -m \"not integration\"",
        "gofmt -l .",
        "go build ./...",
        "golangci-lint run",
        "cargo fmt --check",
        "cargo fmt --all -- --check",
        "cargo clippy -- -D warnings",
        "cargo test --release",
        "cargo test --doc",
        "terraform fmt -check",
        "terraform fmt -check -recursive",
        "dotnet format --verify-no-changes",
        "vendor/bin/pint --test",
        "vendor/bin/php-cs-fixer fix --dry-run",
        "shellcheck x.sh",
        "shfmt -d .",
    ];
    assert_eq!(unasked, runs);
}

/// Known and left for later (K-4 of the review), so that a change of one of them is seen. They were
/// in the lists above.
#[test]
fn what_is_left_for_later() {
    // These ran once.
    let steps = [
        "npx jest -iu",
        "npx prettier -cw .",
        "golangci-lint fmt",
        "swiftlint autocorrect",
        "SKIP_DRY_RUN=1 npm test",
        "ALLOW_DESTRUCTIVE=1 npm test",
    ];
    none_here(&steps, "");
    none_here(
        &[
            "pytest -k \"not live\"",
            "go test ./... -run TestLive",
            "dart format --set-exit-if-changed -o none .",
            "clang-format --dry-run --Werror x.c",
            "BASE_URL=/ npm run build",
            "PUBLIC_URL=. npm run build",
        ],
        "",
    );
    assert!(!jobs(&["pip install dist/x.whl"], "")[0].is_check());

    // A script is read for what else it does: this one empties a database.
    let fx = fixture("empty");
    fx.write(
        "package.json",
        "{\"scripts\":{\"test\":\"prisma migrate reset --force && jest\"}}",
    );
    let found = discover(&fx.repo).unwrap();
    assert!(!found.is_empty() && !found.iter().any(is_here));
}
