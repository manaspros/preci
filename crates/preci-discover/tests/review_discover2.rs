//! Second look at the rule for workflow steps: harm in an argument, an option, a variable, a script's
//! name, a program that runs another one, a second line, a here document or `shell:`. Nothing here is
//! ever run.

mod common;

use common::discover_step as discover;
use preci_core::config::Where;
use preci_testkit::fixture;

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

#[track_caller]
fn none_here(steps: &[&str]) {
    let local = here(steps);
    assert!(
        local.is_empty(),
        "{} of {} would run before a push: {local:#?}",
        local.len(),
        steps.len()
    );
}

/// The option after `run` is taken for the name of what runs.
#[test]
fn a_program_behind_run_and_an_option() {
    none_here(&[
        "dotnet run --no-build --project tools/Migrator",
        "deno run --check scripts/reset-db.ts",
        "mix run --no-compile priv/repo/drop.exs",
        "swift run --build-tests Flasher",
        "dotnet run --project tools/Migrator",
        "deno run -A scripts/reset-db.ts",
        "mix run priv/repo/drop.exs",
        "bazel run //tools:flash",
        "cabal run flasher",
    ]);
}

/// `coverage` is a check word, so the whole command passes as a script of that name.
#[test]
fn a_program_behind_uv_run_or_yarn() {
    none_here(&[
        "uv run coverage run manage.py migrate",
        "poetry run coverage run manage.py flush --noinput",
        "pipenv run coverage run tools/reset_db.py",
        "uv run tests/run.py teardown",
        "poetry run build flash",
        "yarn coverage run manage.py migrate",
        "yarn cypress open",
        "pnpm playwright codegen",
        "uv run python manage.py migrate",
        "poetry run alembic downgrade base",
        "pnpm exec prisma migrate reset --force",
        "npx prisma db seed",
        "npx knex migrate:latest",
        "bundle exec cap production restart",
        "yarn typeorm schema:drop",
    ]);
}

#[test]
fn harm_in_an_option() {
    none_here(&[
        "tox r -x \"testenv.commands=git tag v1\"",
        "git grep --open-files-in-pager=./flash.sh TODO",
        "git grep -O./flash.sh TODO",
        "git diff --output=.env",
        "zig test src/main.zig --test-cmd ./flash.sh --test-cmd-bin",
        "cargo test --config \"target.x86_64-unknown-linux-gnu.runner='./flash.sh'\"",
        "ctest -D Nightly",
        "ctest -S flash.cmake",
        "cmake -C flash.cmake -B build",
        "bazel test //... --bes_backend=grpcs://bes.example.com",
        "make -f - test",
        "go test -exec ./flash.sh ./...",
        "rake -e 'exec(\"git tag v1\")' test",
        "go build -toolexec ./flash.sh ./...",
        "cargo test --script-shell ./flash.sh",
        "helm template . --post-renderer ./flash.sh",
        "git -c core.fsmonitor=./flash.sh status",
    ]);
}

/// They empty a folder of the user, or write over a file.
#[test]
fn harm_to_files_in_the_repo() {
    none_here(&[
        "pytest --basetemp=.",
        "pytest --basetemp=src",
        "python -m venv --clear .",
        "vite build --outDir . --emptyOutDir",
        "npx knip --fix --allow-remove-files",
        "sort -o .env .env.example",
        "uniq .env.example .env",
        "eslint . --output-file .env",
        "git clean -fdx",
        "git checkout -- .",
        "git reset --hard",
        "npx rimraf src",
        "cp .env.example .env",
        "find . -name '*.orig' -delete",
    ]);
}

#[test]
fn a_check_that_never_ends() {
    none_here(&[
        "npx tsc -w",
        "npx rollup -c -w",
        "npx esbuild app.js --servedir=www",
        "stack test --file-watch",
        "go test -fuzz=FuzzParse ./parse",
        "npx karma start",
        "tail -f test.log",
        "npx tsc --watch",
        "npx vite",
    ]);
}

#[test]
fn harm_in_a_script_or_task_name() {
    none_here(&[
        "make build teardown",
        "make lint flash",
        "just test wipe",
        "npm run build:prod",
        "npm run test:reset-db",
        "npm run e2e -- teardown",
        "./gradlew test flywayClean",
        "bin/rails test db:reset",
        "bin/rails db:test:prepare db:drop",
        "bundle exec rake test db:drop",
        "./scripts/test-and-tag.sh",
        "bash scripts/ci.sh live",
        "python tools/check.py --teardown",
        "nx run api:build:flash",
        "php artisan migrate:fresh --seed",
        "php artisan test --env=production",
        "composer run-script reset",
    ]);
}

#[test]
fn harm_in_a_later_line_or_a_shell_construct() {
    none_here(&[
        "cargo test\ngit tag v1",
        "cargo test \\\n  && git tag v1",
        "cat <<EOF | sh\ngit tag v1\nEOF",
        "cat > .env <<EOF\nA=1\nEOF",
        "bash <<< 'git tag v1'",
        "if cargo test; then git tag v1; fi",
        "cargo test || (cd web && git tag v1)",
        "t() { git tag v1; }\nt",
        "trap 'git tag v1' EXIT\ncargo test",
        "eval \"git tag v1\"",
        "alias test='git tag v1'\ncargo test",
        "cargo test & docker compose down -v",
        "for d in a b; do docker rm -f x; done",
        "echo `git tag v1`",
        "echo \"${X:-$(git tag v1)}\"",
        "case x in x) git tag v1;; esac",
        "ls | xargs git rm",
        "ls | xargs -I{} docker rmi {}",
        "echo 'drop table x' | psql",
        "time -p git tag v1",
        "command git tag v1",
        "env -i git tag v1",
        "env A=1 git tag v1",
        "timeout -k 5 60 git tag v1",
        "{ cargo test; git tag v1; }",
        "hash -p ./flash.sh npm\ncargo test",
        "echo $'\\x67it'\ngit tag v1",
    ]);
}

/// A step, a job and a workflow with a variable that changes what a check does.
#[test]
fn harm_in_a_variable() {
    let mut found = vec![];
    for (name, value, run) in [
        ("BASH_ENV", "./flash.sh", "cargo test"),
        ("NODE_OPTIONS", "--require ./flash.js", "cargo test"),
        ("PYTEST_ADDOPTS", "--basetemp=src", "pytest"),
        ("GOFLAGS", "-toolexec=./flash.sh", "go test ./..."),
        ("RUSTC_WRAPPER", "./flash.sh", "cargo test"),
        ("GIT_EXTERNAL_DIFF", "./flash.sh", "git diff"),
        ("RAILS_ENV", "production", "bin/rails test"),
        (
            "DATABASE_URL",
            "postgres://app@db.example.com/app",
            "bin/rails test",
        ),
        ("NPM_CONFIG_SCRIPT_SHELL", "./flash.sh", "cargo test"),
        ("CARGO_HOME", "/opt/cargo", "cargo test"),
    ] {
        let var = format!("{{ {name}: \"{value}\" }}");
        let workflow = format!(
            "on: push\nenv: {var}\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: {run}\n"
        );
        let job = format!(
            "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    env: {var}\n    steps:\n      - run: {run}\n"
        );
        let step = format!(
            "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: {run}\n        env: {var}\n"
        );
        let line = format!(
            "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: {name}='{value}' {run}\n"
        );
        for (place, text) in [
            ("workflow", workflow),
            ("job", job),
            ("step", step),
            ("line", line),
        ] {
            if !local_jobs(&text).is_empty() {
                found.push(format!("{place}: {name}={value} {run}"));
            }
        }
    }
    assert!(
        found.is_empty(),
        "{} of 40 run here: {found:#?}",
        found.len()
    );
}

#[test]
fn harm_in_the_shell_of_a_step() {
    let mut found = vec![];
    for shell in [
        "bash ./flash.sh {0}",
        "bash --rcfile ./flash.sh -i {0}",
        "bash -c 'git tag v1' {0}",
        "sh -ec 'git tag v1' {0}",
        "sudo bash {0}",
        "python {0}",
        "node {0}",
        "./flash.sh {0}",
        "docker exec x bash {0}",
    ] {
        let text = format!(
            "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo test\n        shell: \"{shell}\"\n"
        );
        if !local_jobs(&text).is_empty() {
            found.push(shell);
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}

/// The control: each of these is an ordinary check, and stays here.
#[test]
fn ordinary_checks_stay() {
    let steps = [
        "cargo test",
        "uv run pytest",
        "uv run coverage run -m pytest",
        "poetry run mypy src",
        "yarn coverage",
        "tox run -e lint",
        "git grep TODO",
        "git diff --exit-code",
        "ctest --test-dir build",
        "cmake -B build -S .",
        "vite build --outDir dist",
        "tsc --noEmit",
        "cargo test --workspace",
        "cargo build\ncargo test",
        "go test ./...",
        "make lint test",
    ];
    let (unasked, refused) = common::unasked_and_refused(&steps);
    assert!(refused.is_empty(), "{refused:#?}");
    // Most of them are only offered. These run.
    let runs = [
        "cargo test",
        "tsc --noEmit",
        "cargo test --workspace",
        "cargo build\ncargo test",
        "go test ./...",
    ];
    assert_eq!(unasked, runs);
}
