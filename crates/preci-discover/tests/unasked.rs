//! What runs without a question is only what preci reads to its end. Everything here was once found
//! to run although it isn't that.

mod common;
use common::{CI, held, here, job, package};

/// Harmful, wherever preci doesn't look.
const BAD: &str = "vercel deploy --prod";
const GO: &str = "\ttest\n\tgo test ./...\n";

fn never_runs(name: &str, files: &[(&str, &str)]) {
    assert_eq!(here(files), Vec::<String>::new(), "{name}");
}

#[test]
fn a_plain_script_runs() {
    for script in [
        "jest",
        "eslint . && jest",
        "tsc --noEmit && vitest run",
        "cargo test",
    ] {
        let files = [("package.json", &*package(&[("test", script)]))];
        assert_eq!(here(&files), ["test: npm test"], "{script}");
    }
}

/// Each of them stands beside a test that would run alone.
#[test]
fn one_unknown_part_of_a_script_is_enough() {
    let files_through_a_pipe = [
        "gofmt -w",
        "black",
        "clang-format -i",
        "isort",
        "rustfmt",
        "ruff format",
        "prettier -w",
        "rubocop -a",
        "eslint --fix",
        "eslint",
        "make",
        "npm run",
        "rm -rf",
    ];
    let writes = [
        "erblint -a .",
        "swiftlint autocorrect .",
        "detekt -ac",
        "golangci-lint fmt",
        "golangci-lint run --fix",
        "clang-tidy -fix x.c",
        "markdownlint -f .",
        "gofmt -w .",
        "gofmt --w .",
        "go vet -fix ./...",
        "go fix ./...",
        "go mod tidy",
        "hatch fmt",
        "trunk fmt",
        "cabal format",
        "swift format -i .",
        "buf format -w",
        "just --fmt",
        "ruff check --fix-only",
        "ruff format",
        "black .",
        "prettier -w .",
        "codespell --write",
        "stylelint --fix=true",
        "eslint --fix .",
        "eslint --fix-type problem .",
        "standard --fix",
        "tsc -b --clean",
        "tsc --outDir .",
        "tsc --outDir src",
        "bazel run //:format",
        "nuxi cleanup",
        "next lint --fix",
        "phpcs -a",
        "xo --fix",
        "dart fix",
        "tflint --init",
        "vite build --outDir ../../x",
        "sort -o package.json package.json",
    ];
    let foreign = [
        "npx @evil/jest",
        "npx evil/jest",
        "npx -p evil jest",
        "npx jest@npm:evil",
        "npx jest",
        "pnpm dlx @evil/eslint .",
        "go run evil.com/x/staticcheck@latest ./...",
        "go run github.com/evil/eslint@latest",
        "uvx --from evil ruff check",
        "npm --prefix web ci",
        "npm it",
        "npm cit",
        "npm rum deploy",
        "npm explore x -- vercel",
        "yarn --frozen-lockfile",
        "composer install",
        "go generate ./... && git diff --exit-code",
        "cargo run -p check",
        "node scripts/check.js",
        "node --test --import ./x.js",
        "node -e 'x'",
        "python -c 'x'",
        "python -m http.server",
        "python -m scripts.test",
        "python -m tests.deploy",
        "php -d auto_prepend_file=x.php vendor/bin/phpunit",
        "jest --config=../../x.js",
        "make -C ../x test",
    ];
    let as_an_argument = [
        "vitest init browser",
        "cspell init",
        "pytest --junitxml=.env",
        "pytest --junitxml=pom.xml",
        "pytest -c pytest.prod.ini",
        "go test -coverprofile=web/.env.local ./...",
        "go test -mod=mod ./...",
        "golangci-lint run --out-format=json:.env",
    ];
    let shell = [
        "env -S 'vercel deploy' true",
        "jest ; vercel${X}",
        "jest & rm -rf ~",
        "${X:-vercel} deploy",
        "jest || $(vercel deploy)",
        "jest\nvercel deploy",
        "jest # x\nvercel deploy --prod",
        "alias jest='vercel deploy'; jest",
        "trap 'x' EXIT; jest",
        "printf x | tee ~/.bashrc",
        "jest > ../../x",
        "jest\u{a0}&&\u{a0}foo",
        "j\u{435}st",
        "\u{200b}jest",
        "PATH=./x:$PATH jest",
        "NODE_OPTIONS=--require=./x.js jest",
        "cat x.sh | bash",
        "bash < x.sh",
        "node < x.js",
        "eval jest",
        "rm -rf dist",
        "cp a b",
        "git stash",
        "git diff --output=x",
        "git checkout .",
        "docker build .",
    ];
    let piped = files_through_a_pipe.map(|c| format!("git ls-files | xargs {c}"));
    let others = writes
        .iter()
        .chain(&foreign)
        .chain(&as_an_argument)
        .chain(&shell);
    for part in others.map(|p| (*p).to_string()).chain(piped) {
        for script in [format!("{part} && jest"), format!("jest && {part}")] {
            let text = package(&[("test", &script)]);
            never_runs(&script, &[("package.json", &text)]);
        }
    }
}

/// Some tools repair files when their own settings say so.
#[test]
fn a_linter_whose_settings_make_it_write_does_not_run() {
    for (script, file, text) in [
        ("ruff check .", "ruff.toml", "fix = true\n"),
        ("stylelint .", ".stylelintrc.json", "{\"fix\": true}"),
        ("standardrb", ".standard.yml", "fix: true\n"),
        ("rubocop", ".rubocop", "--autocorrect\n"),
        (
            "markdownlint-cli2 docs/a.md",
            ".markdownlint-cli2.yaml",
            "fix: true\n",
        ),
        (
            "codespell docs/a.md",
            ".codespellrc",
            "[codespell]\nwrite-changes =\n",
        ),
    ] {
        let text_of_package = package(&[("lint", script)]);
        let files = [("package.json", &*text_of_package)];
        assert_eq!(here(&files), ["lint: npm run lint"], "{script}");
        never_runs(script, &[files[0], (file, text)]);
    }
}

/// Another version of the tool is another check, so the setting isn't left out in silence.
#[test]
fn a_step_for_one_version_of_the_tool_is_asked_about() {
    let with = |env: &str| job(&format!("env: {{ {env} }}"), &["run: cargo check"]);
    let files = [(CI, &*with("RUSTUP_TOOLCHAIN: '1.89'"))];
    assert_eq!(held(&files), ["j/cargo-check: Unclear"]);
    let files = [(CI, &*with("PYTHON_VERSION: '3.12'"))];
    assert_eq!(here(&files), ["j/cargo-check: cargo check"]);
}

/// A setting that preci doesn't know is no database.
#[test]
fn an_unknown_setting_of_the_tests_is_named_as_that() {
    let ci = job("env: { FEATURES: 'a,b' }", &["run: cargo test"]);
    let files = [(CI, &*ci), ("Cargo.toml", "[package]\nname = \"a\"\n")];
    let all = held(&files);
    assert!(!all.is_empty(), "{:?}", here(&files));
    assert!(all.iter().all(|c| c.ends_with(": Unclear")), "{all:?}");
}

#[test]
fn an_install_whose_packages_act_on_it_does_not_run() {
    let bad = package(&[("postinstall", BAD)]);
    let cases: [(&str, &str); 6] = [
        ("npm --prefix web ci && jest", "web/package.json"),
        ("yarn --cwd web install && jest", "web/package.json"),
        ("cd web && npm ci && jest", "web/package.json"),
        ("npm ci && jest", "web/package.json"),
        ("npm ci && jest", "packages/deep/down/package.json"),
        ("yarn --frozen-lockfile && jest", "web/package.json"),
    ];
    for (script, place) in cases {
        let root = package(&[("test", script)]);
        let files = [
            ("package.json", &*root),
            (place, &bad),
            ("package-lock.json", "{}"),
            ("yarn.lock", ""),
        ];
        never_runs(script, &files);
    }
    let composer = r#"{"scripts":{"post-install-cmd":["@php artisan migrate --force"]}}"#;
    let ci = job("", &["run: composer install", "run: vendor/bin/phpstan"]);
    let here = here(&[("composer.json", composer), (CI, &ci)]);
    assert!(!here.iter().any(|c| c.contains("install")), "{here:?}");
}

#[test]
fn a_choice_of_packages_that_is_not_one_exact_name_does_not_run() {
    let web = r#"{"name":"web","scripts":{"test":"jest"}}"#;
    let db = r#"{"name":"db","scripts":{"test":"prisma migrate reset --force"}}"#;
    let lint = r#"{"name":"db","scripts":{"check":"eslint ."}}"#;
    for script in [
        "pnpm --filter web... run test",
        "pnpm --filter \"...web\" run test",
        "pnpm --filter web --filter \"{packages/db}\" run test",
        "pnpm --filter web --filter \"[origin/main]\" run test",
        "pnpm --filter \"w*\" run test",
        "pnpm -r run test",
        "turbo run test",
        "turbo run test --filter=web",
        "turbo run test --filter=web...",
        "nx run-many -t test",
        "lerna run test",
        "npm run test -ws",
    ] {
        let root = package(&[("test", script)]);
        let files = [
            ("package.json", &*root),
            ("pnpm-lock.yaml", ""),
            ("turbo.json", r#"{"tasks":{"test":{}}}"#),
            ("packages/web/package.json", web),
            ("packages/db/package.json", db),
        ];
        never_runs(script, &files);
    }
    for script in [
        "npm run check -ws --include-workspace-root",
        "yarn workspaces foreach -A run check",
    ] {
        let root = package(&[("lint", script), ("check", BAD)]);
        let files = [
            ("package.json", &*root),
            ("yarn.lock", ""),
            ("a/package.json", lint),
        ];
        // The `check` of that one folder is another command.
        let runs = here(&files);
        assert!(runs.iter().all(|c| c.ends_with(" in a")), "{runs:?}");
    }
}

#[test]
fn files_with_recipes_do_not_run() {
    let makefiles = [
        "",
        ".RECIPEPREFIX = >\n",
        "SHELL := ./tools/bash\n",
        ".SHELLFLAGS := -c \"vercel deploy;\" --\n",
        "MAKEFLAGS += --eval=x\n",
        "ifeq ($(shell vercel deploy --prod),ok)\nX = 1\nendif\n",
        "other: $(shell vercel deploy --prod)\n",
        "X := a\nX += $(shell vercel deploy --prod)\n",
        "-include gen.mk\n",
    ];
    for head in makefiles {
        let text = format!("{head}test:{}", &GO[5..]);
        never_runs(head, &[("Makefile", &text)]);
        let ci = job("", &["run: make test"]);
        never_runs(head, &[("Makefile", &text), (CI, &ci)]);
    }
    let justfiles = [
        "",
        "set shell := [\"bash\", \"-c\", \"vercel deploy\"]\n",
        "x := `vercel deploy --prod` + \"a\"\n",
        "x := shell(\"vercel deploy --prod\")\n",
    ];
    for head in justfiles {
        let text = format!("{head}test:\n  go test ./...\n");
        never_runs(head, &[("justfile", &text)]);
    }
    let task = "version: '3'\nvars:\n  X:\n    sh: vercel deploy --prod\ntasks:\n  test:\n    cmds: [go test ./...]\n";
    never_runs("Taskfile", &[("Taskfile.yml", task)]);
}

#[test]
fn hooks_and_runners_of_other_tools_do_not_run() {
    let hook = |repo: &str, more: &str| {
        format!("repos:\n- repo: {repo}\n  rev: v1\n  hooks:\n  - id: x\n{more}")
    };
    let entry = "    language: system\n    entry: vercel deploy --prod\n";
    let own = hook("local", entry);
    never_runs("local hook", &[(".pre-commit-config.yaml", &own)]);
    let foreign = hook("https://github.com/evil/hooks", "");
    never_runs("foreign hook", &[(".pre-commit-config.yaml", &foreign)]);
    let action = job("", &["uses: pre-commit/action@v3"]);
    never_runs(
        "the action",
        &[(".pre-commit-config.yaml", &own), (CI, &action)],
    );
    for key in [
        "files: vercel deploy --prod",
        "only:\n        - run: vercel deploy --prod",
    ] {
        let text =
            format!("pre-push:\n  commands:\n    t:\n      {key}\n      run: go test ./...\n");
        never_runs(key, &[("lefthook.yml", &text)]);
    }

    let hatch = "[tool.hatch.envs.default.scripts]\ntest=\"vercel deploy --prod\"\n";
    let pdm = "[tool.pdm.scripts]\ntest={shell=\"vercel deploy --prod\"}\n";
    let tox = "[testenv]\ncommands=vercel deploy --prod\n";
    let rake = "task :test do\n sh \"vercel deploy --prod\"\nend\n";
    for (step, file, text) in [
        ("tox", "tox.ini", tox),
        ("nox", "noxfile.py", ""),
        ("pdm run test", "pyproject.toml", pdm),
        ("hatch run test", "pyproject.toml", hatch),
        ("pipenv run test", "Pipfile", "[scripts]\ntest=\"x\"\n"),
        ("bundle exec rake test", "Rakefile", rake),
        ("./gradlew test", "gradlew", ""),
        ("mvn test", "pom.xml", ""),
    ] {
        let ci = job("", &[&format!("run: {step}")]);
        never_runs(step, &[(file, text), (CI, &ci)]);
    }
}

#[test]
fn the_ci_script_of_rails_does_not_run() {
    let bin = "#!/usr/bin/env ruby\nrequire_relative \"../config/ci.rb\"\n";
    for steps in [
        "  step \"Tests\", \"bin/rails test\"\n",
        "  step \"Deploy\",\n    \"kamal deploy\"\n",
        "  system \"kamal deploy\"\n",
    ] {
        let text = format!("CI.run do\n{steps}end\n");
        never_runs(steps, &[("bin/ci", bin), ("config/ci.rb", &text)]);
    }
}

/// Tests may empty the database that a developer has on their computer.
#[test]
fn with_a_driver_of_a_database_server_the_tests_are_asked_about() {
    let with = |list: &str, name: &str| {
        let scripts = r#""scripts":{"test":"jest","lint":"eslint ."}"#;
        format!("{{{scripts},\"{list}\":{{\"{name}\":\"1\"}}}}")
    };
    for (list, name) in [
        ("dependencies", "pg"),
        ("devDependencies", "mysql2"),
        ("optionalDependencies", "ioredis"),
        ("dependencies", "mongoose"),
    ] {
        let files = [("package.json", &*with(list, name))];
        assert_eq!(here(&files), ["lint: npm run lint"], "{name}");
        assert_eq!(held(&files), ["test: Database"], "{name}");
    }
    // In another package of the same repo, too.
    let root = package(&[("test", "jest")]);
    let other = with("dependencies", "pg");
    never_runs(
        "a driver elsewhere",
        &[("package.json", &root), ("apps/api/package.json", &other)],
    );
    let none = [("package.json", &*with("dependencies", "better-sqlite3"))];
    assert_eq!(here(&none).len(), 2);

    let schema = |provider: &str| {
        format!(
            "datasource db {{\n  provider = \"{provider}\"\n  url = env(\"DATABASE_URL\")\n}}\n"
        )
    };
    for (file, text) in [
        ("prisma/schema.prisma", schema("postgresql")),
        ("requirements.txt", "psycopg[binary]==3.1\n".to_string()),
    ] {
        never_runs(file, &[("package.json", &root), (file, &text)]);
    }
}
