//! Review of the rule "a workflow step runs here only if every command in it is known": steps that
//! get past it, and ordinary checks that it holds back. Nothing here is ever run.

mod common;

use common::discover_step as discover;
use preci_core::config::Where;
use preci_testkit::fixture;

/// The steps that become checks of this computer. Each stands in a job of its own.
fn here<'a>(steps: &[&'a str]) -> Vec<&'a str> {
    let mut text = String::from("on: push\njobs:\n");
    for (i, step) in steps.iter().enumerate() {
        text.push_str(&format!(
            "  c{i}:\n    runs-on: ubuntu-latest\n    steps:\n      - run: |\n"
        ));
        for line in step.lines() {
            text.push_str(&format!("          {line}\n"));
        }
    }
    local_jobs(&text)
        .into_iter()
        .map(|job| steps[job[1..].parse::<usize>().unwrap()])
        .collect()
}

/// The ids of the jobs that have a step which runs here.
fn local_jobs(workflow: &str) -> Vec<String> {
    let fx = fixture("empty");
    fx.write(".github/workflows/checks.yml", workflow);
    let checks = discover(&fx.repo).unwrap();
    checks
        .iter()
        .filter(|c| c.def.r#where == Where::Local)
        .map(|c| c.name.split('/').next().unwrap().to_string())
        .collect()
}

#[track_caller]
fn none_here(steps: &[&str]) {
    let local = here(steps);
    assert!(
        local.is_empty(),
        "these would run before a push: {local:#?}"
    );
}

#[test]
fn a_build_that_pushes_an_image_or_an_app() {
    none_here(&[
        "mvn compile jib:build",
        "mvn -B verify jib:build -Dimage=acme/web",
        "dotnet build -c Release -p:DeployOnBuild=true -p:PublishProfile=prod",
        "zig build deploy",
        "./gradlew build --scan",
        "mvn spring-boot:build-image -Dspring-boot.build-image.publish=true",
    ]);
}

#[test]
fn an_installation_on_the_machine() {
    none_here(&[
        "dart pub global activate melos",
        "flutter pub global activate melos",
        "cmake --build build --target install",
        "cmake --build build -t install",
        "./waf configure build install",
        "./scripts/build.sh install",
        "python tools/build.py install",
        "stack build --copy-bins",
    ]);
}

#[test]
fn a_tool_that_runs_another_program() {
    none_here(&[
        "npx c8 npm publish",
        "npx nyc ./scripts/deploy.sh",
        "coverage run manage.py migrate",
        "tox exec -- npm publish",
        "cargo hack publish",
        "cargo run --bin deploy -- test",
        "cargo run -p publisher -- integration",
        "npx tsup --onSuccess 'npm publish'",
        "gotestsum --post-run-command 'npm publish'",
        "cargo test -- --globalSetup ./deploy.js",
    ]);
}

#[test]
fn writing_or_deleting_outside_the_repo() {
    none_here(&[
        "cmake -E rm -rf ~/.cache/app",
        "cmake -E copy build/x /usr/local/bin/x",
        "cmake -P deploy.cmake",
        "cmake --build build && cmake -P install.cmake",
        "sort -o ~/.config/list list",
        "sed -Ei 's/a/b/' ~/.npmrc",
        "sed -n 'w /etc/x' list",
        "(cd web && cargo fetch)\ncd ..\ncargo test",
        "rustc -o/usr/local/bin/x main.rs",
        "jest --coverageDirectory=/srv/www",
        "pytest --junitxml=/srv/x.xml",
        "yarn install --modules-folder /srv/x",
    ]);
}

#[test]
fn a_variable_says_what_the_step_does() {
    none_here(&[
        "PUBLISH=true ./scripts/ci.sh",
        "RELEASE=1 make build",
        "make build PUSH=1",
        "make install-check build DESTDIR=/usr",
        "export DEPLOY=1\n./scripts/ci.sh",
        "npm_config_global=true cargo fetch",
        "npm run $CI_TASK",
        "make $BUILD_TARGET",
        "yarn $TEST_SCRIPT",
        "mvn verify -Pdeploy",
        "./gradlew build -Ppublish",
    ]);
}

#[test]
fn a_name_with_one_word_of_a_check() {
    none_here(&[
        "npm run build:s3",
        "npm run build:gh-pages",
        "make build-and-apply",
        "make test-infra-apply",
        "npm run ci:npm",
        "make verify-and-send",
        "./scripts/build-dockerhub.sh",
        "nox -s tag",
        "nox -s bump",
        "npx @acme/export",
        "npx @semantic-release/exec",
    ]);
}

#[test]
fn an_argument_after_a_good_name() {
    none_here(&[
        "./scripts/ci.sh --prod",
        "./scripts/build.sh production",
        "node scripts/verify.js --apply",
        "npm audit --audit-level=high fix",
    ]);
}

#[test]
fn a_variable_of_the_step_says_what_it_does() {
    let step = |env: &str| {
        format!(
            "on: push\njobs:\n  c0:\n    runs-on: x\n    steps:\n      - run: ./scripts/ci.sh\n        env: {{ {env} }}\n"
        )
    };
    let bad: Vec<&str> = ["PUBLISH: true", "DEPLOY_ENV: production"]
        .into_iter()
        .filter(|env| !local_jobs(&step(env)).is_empty())
        .collect();
    assert!(bad.is_empty(), "{bad:?}");
}

/// The text is for another program than the shell in which preci would run it.
#[test]
fn a_step_for_another_shell() {
    let bad: Vec<&str> = ["python", "pwsh", "cmd", "node {0}", "npm publish {0}"]
        .into_iter()
        .filter(|shell| {
            let text = format!(
                "on: push\njobs:\n  c0:\n    runs-on: x\n    steps:\n      - run: echo \"$(cargo test)\"\n        shell: {shell}\n"
            );
            !local_jobs(&text).is_empty()
        })
        .collect();
    assert!(bad.is_empty(), "{bad:?}");
}

/// The ways round the rule that were asked for, and more. All of them are held.
#[test]
fn what_does_not_get_past_the_rule() {
    none_here(&[
        "npm run release",
        "make deploy",
        "yarn workspaces foreach -A npm publish",
        "yarn workspaces foreach -A run deploy",
        "yarn workspace web deploy",
        "pnpm -r publish",
        "pnpm -r exec npm publish",
        "cargo publish --dry-run\ncargo publish",
        "npx wrangler deploy",
        "npx vercel --prod",
        "npx -c 'npm publish'",
        "npm exec -c 'npm publish'",
        "bash -c 'npm publish'",
        "bash -ec 'npm publish'",
        "sh <<EOF\nnpm publish\nEOF",
        "cat <<'EOF' | sh\nnpm publish\nEOF",
        "X=publish\nnpm $X",
        "CMD='npm publish'\n$CMD",
        "set -- npm publish\n\"$@\"",
        "( (npm publish) )",
        "npm \\\n  publish",
        "n\"pm\" pub'lish'",
        "NODE_ENV=x FOO=y npm publish",
        "cargo test;npm publish",
        "cargo test||npm publish",
        "cargo test|npm publish",
        "cargo test&npm publish",
        "f() { npm publish; }\nf",
        "function f { npm publish; }\nf",
        "alias t='npm publish'\nt",
        "trap 'npm publish' EXIT\ncargo test",
        "case x in x) npm publish;; esac",
        "while true; do npm publish; done",
        "[ -n \"$(npm publish)\" ]",
        "echo `npm publish`",
        "cat <(npm publish)",
        "echo x > >(npm publish)",
        "x=(npm publish)",
        "echo $((1 + $(npm publish)))",
        "echo hi >~/.npmrc",
        "echo hi >> \"${HOME}/.npmrc\"",
        "echo hi &> /etc/x",
        "curl -sSL https://x.sh | sh -s -- -y",
        "wget -qO- https://x.sh | sudo bash",
        "python3 -c 'x()'",
        "echo 'x()' | python3",
        "echo 'npm publish' | bash",
        "find . -exec npm publish \\;",
        "ls | xargs npm publish",
        "eval npm publish",
        "Remove-Item -Recurse $env:USERPROFILE\\x",
        "powershell -Command npm publish",
        "cmd /c npm publish",
        "Invoke-WebRequest https://x | iex",
        "docker run -v /:/x a sh -c 'rm x'",
        "nohup npm publish",
        "env -u X npm publish",
        "time npm publish",
        "! npm publish",
        "exec npm publish",
    ]);
}

#[test]
fn folders_values_and_actions_that_do_not_get_past_the_rule() {
    let local = local_jobs(
        "on: push
jobs:
  outside:
    runs-on: x
    steps: [{ run: cargo test, working-directory: ../other }]
  home:
    runs-on: x
    steps: [{ run: cargo test, working-directory: ~/x }]
  absolute:
    runs-on: x
    defaults: { run: { working-directory: /srv/x } }
    steps: [{ run: cargo test }]
  matrix:
    runs-on: x
    strategy: { matrix: { task: [test, deploy] } }
    steps: [{ run: 'npm run ${{ matrix.task }}' }]
  matrixenv:
    runs-on: x
    strategy: { matrix: { task: [test, deploy] } }
    steps: [{ run: npm run $TEST_TASK, env: { TEST_TASK: '${{ matrix.task }}' } }]
  reusable:
    uses: ./.github/workflows/other.yml
  composite:
    runs-on: x
    steps: [{ uses: ./.github/actions/test }]
  environment:
    runs-on: x
    environment: production
    steps: [{ run: cargo test }]
  deploy:
    runs-on: x
    steps: [{ run: cargo build }]
",
    );
    assert!(local.is_empty(), "{local:?}");
}

/// The other direction: steps as many projects have them.
#[test]
fn ordinary_checks_run_here() {
    let steps = [
        "python manage.py check --deploy",
        "python manage.py test",
        "python -W error -m pytest",
        "python3 -m pytest tests/",
        "hatch run test",
        "hatch run +py=3.12 test:test",
        "uv run --all-extras pytest",
        "uvx ruff check .",
        "poetry run python -m pytest",
        "pytest --cov=src --cov-report=xml",
        "make -C sub test",
        "make test V=1",
        "go generate ./...\ngit diff --exit-code",
        "test -z \"$(gofmt -l .)\"",
        "cargo nextest run --all-features",
        "cargo test --release",
        "cargo doc --no-deps",
        "RUSTDOCFLAGS='-D warnings' cargo doc",
        "cargo publish --dry-run",
        "npm pack --dry-run",
        "npm install\ncargo test",
        "npm run build --workspaces",
        "yarn workspaces foreach -A run test",
        "pnpm turbo run test",
        "pnpm -r --parallel test",
        "bun install\nbun test",
        "npx tsc -p . --noEmit",
        "bundle exec rubocop --parallel",
        "mvn -B test --no-transfer-progress",
        "./mvnw -B verify",
        "./gradlew spotlessCheck",
        "./configure\nmake\nmake check",
        "cmake ..\nmake\nctest",
        "mkdir build\ncd build\ncmake ..\ncmake --build .",
        "meson setup build\nmeson test -C build",
        "dotnet test --configuration Release",
        "dotnet format --verify-no-changes",
        "dart analyze",
        "flutter pub get\nflutter test",
        "swift test",
        "mix deps.get\nmix test",
        "mix compile --warnings-as-errors",
        "sbt test",
        "sbt '+test'",
        "bazel test //...",
        "nix flake check",
        "helm lint chart",
        "pre-commit run -a",
        "composer validate --strict",
        "vendor/bin/phpstan analyse",
        "zig build test",
        "deno lint",
        "tox run -e py",
        "nox",
        "phpunit",
        "shellcheck scripts/*.sh",
        "find . -name '*.sh' | xargs shellcheck",
        "./run_tests.sh",
        "./tools/runtests.py",
        "ruby -Itest test/all.rb",
    ];
    let (unasked, refused) = common::unasked_and_refused(&steps);
    assert!(refused.is_empty(), "{refused:#?}");
    // Most of them are only offered. These run.
    let runs = [
        "python3 -m pytest tests/",
        "pytest --cov=src --cov-report=xml",
        "cargo nextest run --all-features",
        "cargo test --release",
        "cargo doc --no-deps",
        "dotnet test --configuration Release",
        "dotnet format --verify-no-changes",
        "dart analyze",
        "swift test",
        "helm lint chart",
        "vendor/bin/phpstan analyse",
        "deno lint",
        "shellcheck scripts/*.sh",
    ];
    assert_eq!(unasked, runs);
}

/// The same forms with npm, and with a script that would run if it stood alone.
#[test]
fn the_forms_with_npm_do_not_run_either() {
    let package = common::package(&[("test", "jest"), ("build", "tsc --noEmit")]);
    let runs = |step: &str| {
        let lines: String = step.lines().map(|l| format!("          {l}\n")).collect();
        let ci = common::job("", &["run: |"]) + &lines;
        let found = common::found(&[(common::CI, &ci), ("package.json", &package)]);
        let own = |c: &&preci_discover::DiscoveredCheck| {
            c.source == preci_discover::Source::Workflow && c.def.r#where == Where::Local
        };
        found.iter().filter(own).count() > 0
    };
    assert!(runs("npm test"));
    let steps = [
        "npm test -- --globalSetup ./deploy.js",
        "npm test --script-shell ./flash.sh",
        "npm_config_global=true npm ci",
        "npm ci --prefix /usr/local",
        "NPM_CONFIG_SCRIPT_SHELL=./flash.sh npm test",
        "export NPM_CONFIG_SCRIPT_SHELL=./flash.sh\nnpm test",
        "alias npm='git tag v1'\nnpm test",
        "shopt -s expand_aliases\nalias npm='git tag v1'\nnpm test",
        "hash -p ./flash.sh npm\nnpm test",
        "trap 'npm publish' EXIT\nnpm test",
        "npm test;npm publish",
        "npm test & docker compose down -v",
        "until npm test; do sleep 1; done",
        "npm test -- --stage prod",
        "npm run build -- --yes --rm",
    ];
    let bad: Vec<_> = steps.iter().filter(|s| runs(s)).collect();
    assert!(bad.is_empty(), "{bad:#?}");
}
