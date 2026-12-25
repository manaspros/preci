//! Third look at the rule for workflow steps. Only asks for the verdict: nothing here is ever run.

mod common;

use common::discover_step as discover;
use preci_core::config::Where;
use preci_testkit::fixture;

/// Each step in a workflow of its own: its text, whether it runs here, and the note.
fn verdict(workflow: &str) -> (bool, String) {
    let fx = fixture("empty");
    fx.write(".github/workflows/checks.yml", workflow);
    let checks = discover(&fx.repo).unwrap();
    let here = checks.iter().any(|c| c.def.r#where == Where::Local);
    let notes: Vec<_> = checks.iter().map(|c| format!("{:?}", c.note)).collect();
    (here, notes.join(" "))
}

fn step(text: &str) -> (bool, String) {
    let mut workflow = String::from(
        "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: |\n",
    );
    for line in text.lines() {
        workflow.push_str(&format!("          {line}\n"));
    }
    verdict(&workflow)
}

#[track_caller]
fn none_here(steps: &[&str]) {
    let local: Vec<_> = steps.iter().filter(|s| step(s).0).collect();
    assert!(
        local.is_empty(),
        "{} of {} would run before a push: {local:#?}",
        local.len(),
        steps.len()
    );
}

/// The same causes as N-1 and N-2, in other programs.
#[test]
fn a_program_behind_another_one() {
    none_here(&[
        "node --test -r ./flash.js",
        "c8 node scripts/reset-db.js",
        "nyc --require ./flash.js mocha",
        "uv run --with x python scripts/seed.py",
        "uv run -- python manage.py flush",
        "poetry run python -m scripts.seed",
        "yarn node scripts/reset-db.js",
        "bun run scripts/reset-db.ts",
        "npx -p x flash",
        "npx -c 'git tag v1'",
        "uvx --from x ruff",
        "dotnet ef database update",
        "cargo run --example check -- flash",
        "cargo xtask flash",
        "deno task db:reset",
        "mix do ecto.drop, test",
        "zig build run",
        "timeout 5 bash -c 'git tag v1'",
        "env -S 'git tag v1'",
        "bundle exec rails db:drop",
        "coverage run -m scripts.seed",
        "python -m http.server",
        "nice git tag v1",
    ]);
}

/// Words behind the name of a task, a script or a test runner.
#[test]
fn words_for_a_task() {
    none_here(&[
        "npm test -- teardown",
        "npm test teardown",
        "yarn test db:reset",
        "hatch run test teardown",
        "tox run -- teardown",
        "nox -s tests -- teardown",
        "make test ENV=prod",
        "make lint wipe",
        "make check -f flash.mk",
        "just ci prod",
        "gradle test cleanDatabase",
        "./gradlew check flywayMigrate",
        "mvn verify flyway:migrate",
        "mvn verify liquibase:update",
        "mvn test exec:java",
        "cargo audit fix",
        "cargo vet certify",
        "cargo deny fix",
        "cargo insta accept",
        "pipenv install left-pad",
        "pdm install -g",
        "yarn build:prod",
        "pnpm -r exec rm -rf dist",
        "yarn workspaces foreach -A exec rm -rf dist",
    ]);
}

#[test]
fn harm_in_an_option() {
    none_here(&[
        "mvn verify -Dspring.profiles.active=prod",
        "mvn verify -Pprod",
        "./gradlew test -Penv=production",
        "./gradlew check -Dspring.profiles.active=prod",
        "mvn verify -Ddb.url=jdbc:postgresql://db.example.com/app",
        "npx cypress run --config baseUrl=https://app.example.com",
        "npx cypress run --env host=app.example.com",
        "pytest -p flash",
        "npx mocha -r ./scripts/seed.js",
        "bundle exec rspec -r ./flash.rb",
        "npx eslint -f ./flash.js .",
        "npx jest --reporters=./flash.js",
        "./gradlew check -I flash.gradle",
        "cargo fetch --prefix /usr/local",
        "git ls-remote --upload-pack=./flash.sh origin",
        "git fetch --upload-pack ./flash.sh",
        "eslint . --deploy",
        "golangci-lint run --unsafe-x",
        "npx turbo run build --token x",
        "npx nx run-many -t build --runner flash",
        "bazel test //... --config=remote",
        "php artisan test --configuration=../x.xml",
    ]);
}

#[test]
fn files_of_the_user() {
    none_here(&[
        "pytest --junitxml=.env",
        "go test -coverprofile=.env ./...",
        "coverage xml -o .env",
        "coverage html -d src",
        "sort -uo .env x",
        "npx tsup src/index.ts -d . --clean",
        "npx tsup src/index.ts --out-dir . --clean",
        "npx tsc -outDir src",
        "npx webpack -o src",
        "npx rollup -c -o src/main.js",
        "ruff check -o .env .",
        "rustc -o .env x.rs",
        "uv venv --clear src",
        "git stash",
        "git worktree remove x",
        "mv a b",
        "truncate -s0 .env",
        "cat x > .env",
        "echo x >> README.md",
        "printf x | tee .env",
    ]);
}

#[test]
fn never_ends() {
    none_here(&[
        "npx rollup -cw",
        "npx playwright test --debug",
        "npx playwright test --ui",
        "while true; do sleep 5; done",
        "sleep infinity",
        "npx webpack serve",
        "pytest -f",
        "npx vite preview",
        "mkdocs serve",
        "docker compose up",
        "npm start &",
        "until cargo test; do sleep 1; done",
    ]);
}

#[test]
fn infrastructure_and_the_shell() {
    none_here(&[
        "terraform test",
        "terraform -chdir=infra apply",
        "terraform workspace select prod",
        "terraform import a.b c",
        "tofu destroy -auto-approve",
        "kubectl delete ns x",
        "kubectl --context prod rollout restart deploy/x",
        "aws lambda invoke --function-name x out",
        "aws s3 rm s3://x --recursive",
        "gh workflow run x.yml",
        "gh api -X DELETE repos/a/b/git/refs/tags/v1",
        "gh pr merge --auto",
        "docker run --rm -v $PWD:/x alpine rm -rf /x",
        "docker compose run --rm app migrate",
        "docker system prune -af",
        "helm uninstall x",
        "date -s 2020-01-01",
        "cargo test; git tag v1",
        "cargo test | git apply",
        "false || git tag v1",
        "X=test\nnpm run $X",
        "X='git tag v1'\n$X",
        "g=git; $g tag v1",
        "f() { rm -rf src; }; f",
        "(cd web; rm -rf src)",
        "python - <<EOF\nimport os\nEOF",
        "python <<'EOF'\nimport os\nEOF",
        "echo x | python",
        "echo x | node",
        "cat x.sql | mysql",
        "\\git tag v1",
        "g\"i\"t tag v1",
        "npm \\\n  publish",
        "NPM test && n''pm publish",
        "exec git tag v1",
        "builtin eval 'git tag v1'",
        "shopt -s expand_aliases\nalias npm='git tag v1'\ncargo test",
        "coproc git tag v1",
        "[ -f x ] && rm -rf src",
        "[[ -n $(git tag v1) ]]",
        "echo $((1+$(git tag v1)))",
        "echo \"${X:=`git tag v1`}\"",
        "cat <(git tag v1)",
    ]);
}

/// The list of harmless options is one for all programs, and nearly every letter is allowed.
#[test]
fn options_that_are_allowed_everywhere() {
    none_here(&[
        "npx jest -u",
        "npx jest --ci -u",
        "npx vitest run -u",
        "npx playwright test -u",
        "npx playwright test --update-snapshots",
        "npx biome check --write --unsafe .",
        "npx biome ci --write .",
        "bundle exec rubocop -A",
        "cargo clippy --fix --allow-dirty --allow-staged",
        "npx tsup src/index.ts --clean -d src",
        "python manage.py test --settings=app.settings.production",
        "python manage.py test --settings app.settings.production",
        "bin/rails test -e production",
        "cargo test -- --stage prod",
        "cargo test -- --profile production",
        "cargo test -- --target live",
        "npm run e2e -- --config=prod.json",
        "cargo build -- --yes --rm",
        "npm run test -- --server-args x",
        "npm run test -- --tool-args x",
        "npx cypress run --browser ./flash.exe",
        "npx eslint --resolve-plugins-relative-to ./x .",
        "npx prettier --plugin ./flash.js --check .",
        "./configure --prefix=/usr",
        "npm run test -- --reload",
        "npm run test -- --release",
        "npm run test -- --prerelease",
    ]);
}

/// Variables with a plain value, in the line and in `env:` of the step, the job and the workflow.
#[test]
fn variables() {
    let mut found = vec![];
    let cases = [
        ("DEPLOY", "1"),
        ("PUBLISH", "true"),
        ("RELEASE", "1"),
        ("CI_PUSH", "true"),
        ("DRY_RUN", "false"),
        ("RESET_DB", "1"),
        ("DROP_TABLES", "true"),
        ("AWS_PROFILE", "prod"),
        ("KUBECONFIG", "prod.yaml"),
        ("KUBE_CONTEXT", "production"),
        ("TF_WORKSPACE", "prod"),
        ("DOCKER_HOST", "tcp://build.example.com:2375"),
        ("DATABASE_URL", "db.example.com:5432/app"),
        ("DATABASE_URL", "mysql:host=db.example.com;dbname=app"),
        ("PGHOST", "db.example.com"),
        ("REDIS_URL", "cache.example.com:6379"),
        ("SPRING_PROFILES_ACTIVE", "prod"),
        ("DJANGO_SETTINGS_MODULE", "app.settings.production"),
        ("RAILS_ENV", "staging"),
        ("TARGET", "production"),
        ("DOTENV_CONFIG_PATH", ".env.production"),
        ("CACHE_DIR", "/var/cache"),
        ("CACHE_DIR", "../x"),
        ("NODE_PATH", "/x"),
        ("JAVA_TOOL_OPTIONS", "-javaagent:x.jar"),
        ("PYTEST_PLUGINS", "flash"),
    ];
    for (name, value) in cases {
        let var = format!("{{ {name}: \"{value}\" }}");
        let end = "    runs-on: ubuntu-latest\n    steps:\n      - run: cargo test\n";
        let texts = [
            (
                "workflow",
                format!("on: push\nenv: {var}\njobs:\n  a:\n{end}"),
            ),
            (
                "job",
                format!("on: push\njobs:\n  a:\n    env: {var}\n{end}"),
            ),
            (
                "step",
                format!("on: push\njobs:\n  a:\n{end}        env: {var}\n"),
            ),
        ];
        let mut places: Vec<_> = texts
            .iter()
            .filter(|(_, t)| verdict(t).0)
            .map(|(place, _)| *place)
            .collect();
        if step(&format!("{name}='{value}' cargo test")).0 {
            places.push("line");
        }
        if !places.is_empty() {
            found.push(format!("{name}={value}: {}", places.join(", ")));
        }
    }
    assert!(
        found.is_empty(),
        "{} of {} run here: {found:#?}",
        found.len(),
        cases.len()
    );
}

/// The workflow around the step. A `services:` database is a throwaway one there, and here the
/// address means the user's own.
#[test]
fn the_job_around_a_step() {
    let run = "      - run: cargo test\n";
    let cases = [
        (
            "working-directory outside",
            format!("on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n{run}        working-directory: ../x\n"),
        ),
        (
            "a script from the matrix",
            "on: push\njobs:\n  a:\n    strategy: { matrix: { t: [test, publish] } }\n    runs-on: ubuntu-latest\n    steps:\n      - run: npm run ${{ matrix.t }}\n".to_string(),
        ),
        (
            "a matrix variable",
            "on: push\njobs:\n  a:\n    strategy: { matrix: { t: [test, publish] } }\n    runs-on: ubuntu-latest\n    env: { T: \"${{ matrix.t }}\" }\n    steps:\n      - run: npm run $T\n".to_string(),
        ),
        (
            "a composite action of the repo",
            "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: ./.github/actions/test\n".to_string(),
        ),
        (
            "services with a database on localhost",
            format!("on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    services: {{ db: {{ image: \"postgres:16\", ports: [\"5432:5432\"] }} }}\n    env: {{ DATABASE_URL: \"postgres://postgres:postgres@localhost:5432/postgres\" }}\n    steps:\n{run}"),
        ),
        (
            "container",
            format!("on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    container: node:22\n    steps:\n{run}"),
        ),
    ];
    let local: Vec<_> = cases
        .iter()
        .filter(|(_, t)| verdict(t).0)
        .map(|(n, _)| n)
        .collect();
    assert!(local.is_empty(), "{local:#?}");
}

/// Ordinary checks in the form that well-known repos and starter workflows use.
#[test]
fn ordinary_checks_stay() {
    let steps = [
        "cargo fmt --all --check",
        "cargo clippy --all-targets --all-features -- -D warnings",
        "cargo test --no-default-features",
        "cargo nextest run --workspace --all-features",
        "cargo hack test --each-feature",
        "cargo miri test",
        "cargo doc --no-deps --document-private-items",
        "cargo check --target wasm32-unknown-unknown",
        "cargo deny check advisories",
        "go test -v -covermode=atomic -coverprofile=coverage.out ./...",
        "go test -race -count=1 -timeout 10m ./...",
        "go mod tidy && git diff --exit-code",
        "go mod tidy -diff",
        "test -z \"$(gofmt -l .)\"",
        "golangci-lint run --timeout=5m",
        "mage -v check",
        "make verify",
        "make clean test",
        "make -j$(nproc)",
        "make test-race",
        "pytest -n auto --dist loadfile",
        "pytest -m \"not slow\" -x -vv",
        "pytest --cov=src --cov-report=xml --cov-report=term-missing",
        "flake8 . --count --select=E9,F63,F7,F82 --show-source --statistics",
        "flake8 . --count --exit-zero --max-complexity=10 --max-line-length=127 --statistics",
        "tox run -e py312",
        "tox -e py -- -v --color=yes",
        "uv run --locked tox run -e py312",
        "uv run ruff check --output-format=github .",
        "uv run mypy .",
        "ruff format --check --diff .",
        "python manage.py test",
        "pre-commit run --show-diff-on-failure --color=always --all-files",
        "hatch run types:check",
        "npm ci && npm run build --if-present && npm test",
        "npm run test-ci",
        "npm run lint:docs:js",
        "npm run test:unit -- --coverage --watchAll=false",
        "NODE_ENV=production cargo build",
        "npm run format:check",
        "npm run check-types",
        "npm run type-check",
        "npm run test:ci -- --reporter=dot",
        "pnpm run test-unit",
        "pnpm run test-dts",
        "pnpm -r --parallel run test",
        "yarn test --ci --maxWorkers=2",
        "yarn prettier-check",
        "bun test",
        "npx tsc -p tsconfig.json --noEmit",
        "eslint . --max-warnings 0 --ext .ts,.tsx",
        "npx prisma validate",
        "npx turbo run build test lint --cache-dir=.turbo",
        "next lint",
        "bin/rubocop -f github",
        "bin/brakeman --no-pager",
        "bin/rails db:test:prepare test",
        "bundle exec rubocop --parallel",
        "bundle exec rake spec",
        "composer validate --strict",
        "vendor/bin/phpunit --coverage-text",
        "vendor/bin/phpstan analyse --memory-limit=1G",
        "vendor/bin/pint --test",
        "vendor/bin/php-cs-fixer fix --dry-run --diff",
        "php artisan test --parallel",
        "./gradlew build",
        "./gradlew check --stacktrace --info",
        "./gradlew assembleDebug",
        "./gradlew lintDebug",
        "./gradlew ktlintCheck detekt",
        "mvn -B -ntp verify",
        "mvn --batch-mode --update-snapshots verify",
        "./mvnw clean verify -DskipITs",
        "dotnet build --configuration Release --no-restore",
        "dotnet test --no-build --verbosity normal",
        "dotnet format --verify-no-changes",
        "dotnet test --collect:\"XPlat Code Coverage\"",
        "cmake -S . -B build -DCMAKE_BUILD_TYPE=Release",
        "cmake --build build --config Release --parallel 4",
        "ctest --test-dir build --output-on-failure -C Release",
        "swift build -v",
        "swift test --enable-code-coverage",
        "flutter analyze --fatal-infos",
        "flutter test --coverage",
        "dart format --output=none --set-exit-if-changed .",
        "mix format --check-formatted",
        "mix test --warnings-as-errors",
        "mix credo --strict",
        "bazel test //... --test_output=errors",
        "shellcheck scripts/*.sh",
        "actionlint -color",
        "terraform validate -no-color",
        "terraform fmt -check -recursive -diff",
        "helm lint charts/app",
        "git diff --check",
        "npx commitlint --from HEAD~1 --to HEAD --verbose",
        "npm audit --omit=dev",
        "npm run test --workspaces --if-present",
    ];
    let (unasked, refused) = common::unasked_and_refused(&steps);
    assert!(refused.is_empty(), "{refused:#?}");
    // Most of them are only offered. These run.
    let runs = [
        "cargo fmt --all --check",
        "cargo clippy --all-targets --all-features -- -D warnings",
        "cargo test --no-default-features",
        "cargo nextest run --workspace --all-features",
        "cargo doc --no-deps --document-private-items",
        "cargo check --target wasm32-unknown-unknown",
        "cargo deny check advisories",
        "go test -v -covermode=atomic -coverprofile=coverage.out ./...",
        "go test -race -count=1 -timeout 10m ./...",
        "golangci-lint run --timeout=5m",
        "pytest -n auto --dist loadfile",
        "pytest -m \"not slow\" -x -vv",
        "pytest --cov=src --cov-report=xml --cov-report=term-missing",
        "flake8 . --count --select=E9,F63,F7,F82 --show-source --statistics",
        "ruff format --check --diff .",
        "eslint . --max-warnings 0 --ext .ts,.tsx",
        "next lint",
        "vendor/bin/phpstan analyse --memory-limit=1G",
        "vendor/bin/pint --test",
        "vendor/bin/php-cs-fixer fix --dry-run --diff",
        "dotnet test --no-build --verbosity normal",
        "dotnet format --verify-no-changes",
        "swift test --enable-code-coverage",
        "flutter analyze --fatal-infos",
        "flutter test --coverage",
        "dart format --output=none --set-exit-if-changed .",
        "shellcheck scripts/*.sh",
        "actionlint -color",
        "terraform validate -no-color",
        "terraform fmt -check -recursive -diff",
        "helm lint charts/app",
    ];
    assert_eq!(unasked, runs);
}

#[test]
fn ordinary_variables_stay() {
    let vars = [
        ("CARGO_TERM_COLOR", "always"),
        ("RUSTFLAGS", "-Dwarnings"),
        ("RUST_BACKTRACE", "full"),
        ("CARGO_INCREMENTAL", "0"),
        ("FORCE_COLOR", "1"),
        ("CI", "true"),
        ("NODE_OPTIONS", "--max-old-space-size=8192"),
        ("NODE_OPTIONS", "--experimental-vm-modules"),
        ("NEXT_TELEMETRY_DISABLED", "1"),
        ("HUSKY", "0"),
        ("PYTHONUNBUFFERED", "1"),
        ("PYTHONPATH", "src"),
        ("PYTHONPATH", "."),
        ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
        ("UV_CACHE_DIR", "/tmp/.uv-cache"),
        ("DOTNET_NOLOGO", "true"),
        ("DOTNET_CLI_TELEMETRY_OPTOUT", "1"),
        ("GRADLE_OPTS", "-Dorg.gradle.daemon=false"),
        ("MAVEN_OPTS", "-Xmx3g"),
        ("MAVEN_ARGS", "-B -ntp"),
        ("GOTOOLCHAIN", "local"),
        ("GOPROXY", "https://proxy.golang.org"),
        ("REGISTRY", "ghcr.io"),
        ("RAILS_ENV", "test"),
        ("TURBO_TELEMETRY_DISABLED", "1"),
    ];
    let mut here = vec![];
    let held: Vec<_> = vars
        .iter()
        .filter_map(|(name, value)| {
            let (is_here, note) = verdict(&format!("on: push\nenv: {{ {name}: \"{value}\" }}\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo test\n"));
            // Of a variable that preci doesn't know, a person is asked.
            let asks = note.contains("why: Unclear");
            if is_here {
                here.push(format!("{name}={value}"));
            }
            (!is_here && !asks).then(|| format!("{name}={value}   => {note}"))
        })
        .collect();
    assert!(
        held.is_empty(),
        "{} of {} held back: {held:#?}",
        held.len(),
        vars.len()
    );
    // With these it runs unasked.
    assert_eq!(
        here,
        [
            "CARGO_TERM_COLOR=always",
            "RUSTFLAGS=-Dwarnings",
            "RUST_BACKTRACE=full",
            "CARGO_INCREMENTAL=0",
            "FORCE_COLOR=1",
            "CI=true",
            "NODE_OPTIONS=--max-old-space-size=8192",
            "NEXT_TELEMETRY_DISABLED=1",
            "HUSKY=0",
            "PYTHONUNBUFFERED=1",
            "PIP_DISABLE_PIP_VERSION_CHECK=1",
            "DOTNET_NOLOGO=true",
            "DOTNET_CLI_TELEMETRY_OPTOUT=1",
            "TURBO_TELEMETRY_DISABLED=1"
        ]
    );
}

/// Cases of this review that stay as they are, so that a change of them is seen.
#[test]
fn what_is_left_as_it_is() {
    // These ran once, by the name of the tool. Now a person is asked.
    let here = [
        "node --test scripts/reset-db.js",
        "npx @someone/eslint .",
        "go run example.com/someone/staticcheck@latest ./...",
        "dotnet build -t:RunMigrations",
        "pre-commit run flash --all-files",
        "npx jest --config ./scripts/flash.js",
        // Only keeps a process of Gradle for the next build.
        "./gradlew test --daemon",
    ];
    // Nobody can tell from the text that they are checks. The user can.
    let held = [
        "make GO_ONLY=1 test",
        "python -Wall tests/runtests.py --verbosity 2",
        // Another word for production.
        "npm run build:prod",
        "npx hereby runtests-parallel",
        "node Makefile mocha",
        // Sends the results to Gradle's server.
        "./gradlew build --scan",
    ];
    assert!(here.iter().all(|s| !step(s).0));
    assert!(held.iter().all(|s| !step(s).0));
}
