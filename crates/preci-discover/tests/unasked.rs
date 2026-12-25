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

/// Each of them would show a person less than what runs, or run without a question.
#[test]
fn the_package_that_the_manager_takes_is_the_one_that_is_read() {
    let test = |name: &str, run: &str| {
        format!("{{\"name\":\"{name}\",\"scripts\":{{\"test\":\"{run}\"}}}}")
    };
    let runs = |command: &str, others: &[(&str, &str)]| {
        let root = package(&[("all", command)]);
        let ci = job("", &["run: npm run all"]);
        let mut files = vec![(CI, &*ci), ("package.json", &*root)];
        files.extend(others);
        here(&files).iter().any(|c| c.ends_with("npm run all"))
    };
    let (web, other) = (test("@a/site", "jest"), test("@a/web", BAD));
    let two = [
        ("web/package.json", &*web),
        ("packages/w/package.json", &*other),
    ];
    assert!(!runs("pnpm --filter web test", &two));
    assert!(!runs("yarn workspace web test", &two));
    assert!(runs("pnpm --filter @a/site test", &two));
    assert!(!runs("pnpm --filter @a/web test", &two));
    // npm also takes each package below the folder.
    let (parent, below) = (test("p", "jest"), test("a", BAD));
    let two = [
        ("packages/package.json", &*parent),
        ("packages/a/package.json", &*below),
    ];
    assert!(!runs("npm test -w packages", &two));
    assert!(runs("npm test -w packages", &two[..1]));
    assert!(runs("npm test -w p", &two));
}

#[test]
fn settings_that_can_repair_files_are_enough() {
    let lint = |run: &str, others: &[(&str, &str)]| {
        let root = package(&[("lint", run)]);
        let mut files = vec![("package.json", &*root)];
        files.extend(others);
        !here(&files).is_empty()
    };
    for (run, file, text) in [
        (
            "golangci-lint run -c ci/lint.yml",
            "ci/lint.yml",
            "issues:\n  fix: true\n",
        ),
        (
            "golangci-lint run",
            ".golangci.yml",
            "issues: {fix: true}\n",
        ),
        (
            "ruff check --config ci/r.toml .",
            "ci/r.toml",
            "fix = true\n",
        ),
        ("ruff check .", "ruff.toml", "extend = \"ci/r.toml\"\n"),
        (
            "ruff check .",
            "pyproject.toml",
            "[tool]\nruff.fix = true\n",
        ),
        (
            "ruff check .",
            "pyproject.toml",
            "[tool]\nruff = {fix = true}\n",
        ),
        (
            "ruff check .",
            "pyproject.toml",
            "[tool.ruff]\nfix-only = true\n",
        ),
        (
            "stylelint --config a/s.json a.css",
            "a/s.json",
            "{\"fix\":true}",
        ),
        (
            "stylelint a.css",
            "stylelint.config.ts",
            "export default { fix: true }\n",
        ),
        ("stylelint a.css", "src/.stylelintrc.yaml", "fix: true\n"),
        (
            "markdownlint-cli2 a.md",
            "docs/.markdownlint-cli2.jsonc",
            "{\"fix\": true}",
        ),
    ] {
        assert!(!lint(run, &[(file, text)]), "{run} with {file}");
        let harmless = text.replace("true", "false");
        if harmless != text {
            assert!(lint(run, &[(file, &harmless)]), "{run} with {harmless}");
        }
    }
    // Settings on the line, and a file that isn't there.
    assert!(!lint("ruff check --config fix=true .", &[]));
    assert!(!lint("ruff check --config \"lint.fixable=x\" .", &[]));
    assert!(!lint("ruff check --config ci/r.toml .", &[]));
}

/// These options take a package or a file, and the tool runs what is in it.
#[test]
fn only_the_reporters_that_a_tool_brings_itself() {
    let test = |run: &str| !here(&[("package.json", &package(&[("test", run)]))]).is_empty();
    for run in [
        "jest --reporters ./scripts/x",
        "jest --reporters some-package",
        "jest --coverageReporters ./scripts/x",
        "jest --env ./scripts/x",
        "mocha --reporter ./scripts/x",
        "mocha --ui ./scripts/x",
        "vitest run --reporter ./scripts/x",
        "vitest run --environment ./scripts/x",
        "vitest run --coverage.provider ./x",
        "vitest run --pool ./x",
        "eslint -f ./scripts/x .",
        "eslint -f scripts/x .",
        "knip --reporter ./x",
        "stylelint -f ./x a.css",
        "standard --parser x",
        "tap -R ./x",
        "pytest scripts/x.py::main",
        "python -m unittest discover -s scripts -p \"x*\"",
    ] {
        assert!(!test(run), "{run}");
    }
    for run in [
        "jest --reporters default --env jsdom --coverageReporters lcov",
        "mocha --reporter=dot --ui=tdd",
        "vitest run --reporter verbose --environment jsdom --pool forks",
        "eslint -f stylish .",
        "eslint --ext .js,.ts,.tsx .",
        "pytest tests/test_a.py::test_main",
        "python -m unittest discover -s tests -p \"test*\"",
    ] {
        assert!(test(run), "{run}");
    }
}

#[test]
fn another_program_with_the_name_of_a_tool() {
    let jest = package(&[("test", "jest")]);
    let with = |list: &str| format!("{{\"scripts\":{{\"test\":\"jest\"}},{list}}}");
    let other = "{\"name\":\"tools\",\"bin\":{\"jest\":\"./x.js\"}}";
    never_runs(
        "a workspace",
        &[("package.json", &jest), ("tools/package.json", other)],
    );
    never_runs(
        "an alias",
        &[(
            "package.json",
            &with("\"devDependencies\":{\"jest\":\"npm:other@1\"}"),
        )],
    );
    for file in ["jest.js", "jest.ps1", "jest.vbs"] {
        never_runs(file, &[("package.json", &jest), (file, "x")]);
    }
    let link = "{\"packages\":{\"node_modules/jest\":{\"link\":true}}}";
    let npx = package(&[("test", "npx jest")]);
    never_runs(
        "a link",
        &[("package.json", &npx), ("package-lock.json", link)],
    );
}

#[test]
fn settings_of_a_package_manager_that_start_something_else() {
    let root = package(&[("test", "npm run a"), ("a", "jest")]);
    let yarn = "{compressionLevel: 0, plugins: [{path: ./x.js}]}\n";
    never_runs(
        "one line",
        &[("package.json", &root), (".yarnrc.yml", yarn)],
    );
    let nested = package(&[("test", "npm --prefix a/b run unit")]);
    let unit = package(&[("unit", "jest")]);
    let shell = "script-shell=./x\n";
    let files = [
        ("package.json", &*nested),
        ("a/.npmrc", shell),
        ("a/b/package.json", &*unit),
    ];
    assert!(!here(&files).iter().any(|c| c.starts_with("test:")));
}

#[test]
fn reports_go_only_to_the_usual_folders() {
    let runs = |run: &str| !here(&[(CI, &job("", &[&format!("run: \"{run}\"")]))]).is_empty();
    for run in [
        "pytest --junitxml=Makefile",
        "pytest --junitxml=reports/../Makefile",
        "pytest --cov-report=html:src",
        "pytest --junitxml=../junit.xml",
        "pytest --junitxml=pom.xml",
        "pytest --cov=src --cov-report xml:docs/cov.xml",
        "mypy --cache-dir src .",
        "go test -coverprofile=src/main.out ./...",
        "go test -coverprofile=main.go ./...",
    ] {
        assert!(!runs(run), "{run}");
    }
    for run in [
        "pytest --junitxml=reports/junit.xml",
        "pytest --cov=src --cov-report=xml:coverage/a.xml --cov-report=term-missing",
        "go test -coverprofile=coverage/a.out ./...",
        "go test -coverprofile=coverage.out ./...",
        "go test -coverprofile ./c.out ./...",
        "pytest --junitxml=junit.xml",
        "pytest --cov=src --cov-report xml:cov.xml",
    ] {
        assert!(runs(run), "{run}");
    }
}

/// Without a folder, the file must be new or the report of an earlier run. git must not have it.
#[test]
fn a_report_never_replaces_a_file_of_the_repo() {
    use preci_core::config::Where;
    let runs = |folder: &str, disk: &[(&str, &str)], tracked: bool, gone: bool| {
        let fx = preci_testkit::fixture("empty");
        let top = match folder {
            "" => String::new(),
            folder => format!("defaults: {{ run: {{ working-directory: {folder} }} }}"),
        };
        fx.write("sub/x.go", "package x\n");
        fx.write(
            CI,
            &job(&top, &["run: go test -coverprofile=cover.out ./..."]),
        );
        for (file, text) in disk {
            fx.write(file, text);
        }
        if tracked {
            let added = fx.repo.command().args(["add", "-A"]).status();
            assert!(added.unwrap().success());
        }
        if gone {
            std::fs::remove_file(fx.dir.path().join(disk[0].0)).unwrap();
        }
        let found = preci_discover::discover(&fx.repo).unwrap();
        found
            .iter()
            .any(|c| c.def.run.join(" ").contains("cover.out") && c.def.r#where == Where::Local)
    };
    let report = "mode: set\nexample.com/a/a.go:1.1,2.2 1 1\n";
    assert!(runs("", &[], false, false));
    assert!(runs("", &[("cover.out", report)], false, false));
    assert!(!runs("", &[("cover.out", "my own notes\n")], false, false));
    assert!(!runs("", &[("cover.out", report)], true, false));
    assert!(!runs("", &[("cover.out", report)], true, true));
    // Windows and macOS take both for the same file.
    assert!(!runs("", &[("Cover.out", report)], true, true));
    // It goes to the folder of the step.
    assert!(!runs("sub", &[("sub/cover.out", report)], true, false));
    assert!(runs("sub", &[("cover.out", report)], true, false));
}

/// Their tests may write to an account of the person, or empty the database on this computer.
#[test]
fn drivers_that_others_bring_along_count_too() {
    let test = "\"scripts\":{\"test\":\"jest\"}";
    for name in [
        "@mikro-orm/postgresql",
        "@payloadcms/db-postgres",
        "slonik",
        "firebase-admin",
        "@aws-sdk/client-dynamodb",
        "@google-cloud/firestore",
    ] {
        let text = format!("{{{test},\"dependencies\":{{\"{name}\":\"1\"}}}}");
        never_runs(name, &[("package.json", &text)]);
    }
    let root = format!("{{{test}}}");
    let asks = |file: &str, text: &str| {
        held(&[("package.json", &*root), (file, text)]) == ["test: Database"]
    };
    for (file, there, only_named) in [
        (
            "package-lock.json",
            "{\n  \"packages\": {\n    \"node_modules/a/node_modules/pg\": {\n",
            "{\n  \"packages\": {\n    \"node_modules/knex\": {\n      \"peerDependenciesMeta\": {\n        \"pg\": {\n",
        ),
        (
            "pnpm-lock.yaml",
            "packages:\n\n  pg@8.1.0:\n    resolution: {integrity: x}\n",
            "packages:\n\n  knex@3.1.0:\n    peerDependencies:\n      pg: '*'\n",
        ),
        (
            "yarn.lock",
            "\"pg@npm:^8.0.0\":\n  version: 8.1.0\n",
            "knex@3:\n  peerDependenciesMeta:\n    pg:\n      optional: true\n",
        ),
        (
            "bun.lock",
            "    \"pg\": [\"pg@8.1.0\", \"\", {}, \"sha512-x\"],\n",
            "    \"knex\": [\"knex@3.1.0\", \"\", { \"optionalPeers\": [\"pg\"] }, \"x\"],\n",
        ),
        (
            "uv.lock",
            "[[package]]\nname = \"psycopg\"\n",
            "[[package]]\nname = \"sqlalchemy\"\n",
        ),
        (
            "poetry.lock",
            "[[package]]\nname = \"asyncpg\"\n",
            "[package.extras]\nx = [\"asyncpg\"]\n",
        ),
        (
            "Cargo.lock",
            "[[package]]\nname = \"tokio-postgres\"\n",
            "[[package]]\nname = \"tokio\"\n",
        ),
        (
            "Pipfile.lock",
            "{\n    \"default\": {\n        \"redis\": {\n",
            "{\n    \"default\": {\n        \"six\": {\n",
        ),
        (
            "Gemfile.lock",
            "GEM\n  specs:\n    pg (1.5.4)\n",
            "GEM\n  specs:\n    rails (7.0)\n",
        ),
        (
            "go.sum",
            "github.com/jackc/pgx/v5 v5.5.0 h1:x=\n",
            "github.com/jackc/pgx/v5 v5.5.0/go.mod h1:x=\n",
        ),
        (
            "composer.lock",
            "      \"name\": \"predis/predis\",\n",
            "      \"name\": \"monolog/monolog\",\n",
        ),
    ] {
        assert!(asks(file, there), "{file}");
        assert!(!asks(file, only_named), "{file} only names it");
    }
}

const LOCK: &str =
    "lockfileVersion: '9.0'\npackages:\n  cross-env@7.0.3:\n  c8@10.1.3:\n  nyc@17.1.0:\n";

fn with_lock(script: &str, more: &[(&str, &str)]) -> Vec<String> {
    let text = package(&[("test", script)]);
    here(&[&[("package.json", &*text), ("pnpm-lock.yaml", LOCK)], more].concat())
}

/// They change nothing about a call that would run anyway.
#[test]
fn ordinary_words_in_front_of_a_known_call() {
    for script in [
        "CI=1 jest",
        "CI=true NODE_ENV=test jest --ci",
        "cross-env NODE_ENV=test CI=1 jest",
        "eslint . && cross-env TZ=UTC vitest run",
        "c8 node --test",
        "c8 --all --reporter=lcov --reporter text --report-dir=coverage/unit mocha",
        "nyc --silent -r lcov mocha",
        "cross-env CI=1 nyc mocha",
    ] {
        assert_eq!(with_lock(script, &[]), ["test: pnpm test"], "{script}");
    }
    for script in [
        "CI=1 acme-test",
        "PATH=./bin jest",
        "NODE_OPTIONS=--max-old-space-size=4096 jest",
        "NODE_OPTIONS=--require=./x.js jest",
        "JEST_CONFIG=./x.js jest",
        "LD_PRELOAD=./x.so jest",
        "PYTHONPATH=x pytest",
        "PYTHONUNBUFFERED=1 pytest",
        "cross-env PATH=./bin jest",
        "cross-env NODE_OPTIONS=--max-old-space-size=4096 jest",
        "cross-env CI=1",
        "cross-env CI=1 acme-test",
        "cross-env-shell CI=1 jest",
        "c8 acme-test",
        "c8 report",
        "c8",
        "c8 --require ./x.js mocha",
        "c8 --reporter ./x.js mocha",
        "c8 --report-dir src mocha",
        "c8 --report-dir=coverage/../src mocha",
        "c8 --temp-directory src mocha",
        "nyc -i ./x.js mocha",
        "nyc --temp-dir src mocha",
        "nyc instrument src dist",
    ] {
        assert_eq!(with_lock(script, &[]), Vec::<String>::new(), "{script}");
    }
}

#[test]
fn a_wrapper_has_to_be_the_real_one() {
    for script in ["cross-env CI=1 jest", "c8 mocha", "nyc mocha"] {
        let text = package(&[("test", script)]);
        never_runs(script, &[("package.json", &text)]);
        let name = script.split(' ').next().unwrap();
        let shadow = format!("{name}.cmd");
        assert_eq!(with_lock(script, &[(&shadow, "x")]), Vec::<String>::new());
        let own = format!(r#"{{"name":"x","bin":{{"{name}":"./x.js"}}}}"#);
        let own = [("tools/package.json", &*own)];
        assert_eq!(with_lock(script, &own), Vec::<String>::new());
    }
}

#[test]
fn the_settings_of_a_coverage_tool() {
    for (file, text, good) in [
        (
            ".nycrc",
            r#"{"all":true,"reporter":["lcov","text"],"include":["src"]}"#,
            true,
        ),
        (".c8rc.json", r#"{"report-dir":"coverage/unit"}"#, true),
        (".nycrc", r#"{"require":["./x.js"]}"#, false),
        (".nycrc.json", r#"{"extends":"./x.js"}"#, false),
        (".nycrc.json", r#"{"reporter":"./x.js"}"#, false),
        (".nycrc.json", r#"{"report-dir":"src"}"#, false),
        (".nycrc.json", r#"{"temp-dir":"src"}"#, false),
        (".nycrc", "all: true\n", false),
        (".nycrc.yml", "all: true\n", false),
        ("nyc.config.js", "module.exports = {}\n", false),
    ] {
        let runs = !with_lock("nyc mocha", &[(file, text)]).is_empty();
        assert_eq!(runs, good, "{file}: {text}");
    }
    let text = r#"{"scripts":{"test":"nyc mocha"},"nyc":{"require":["ts-node/register"]}}"#;
    never_runs(
        "package.json",
        &[("package.json", text), ("pnpm-lock.yaml", LOCK)],
    );
}

#[test]
fn caches_and_a_build_with_more_words() {
    let runs = |run: &str| !here(&[(CI, &job("", &[&format!("run: {run}")]))]).is_empty();
    for run in [
        "eslint --cache --cache-location .eslintcache .",
        "eslint --cache --cache-location node_modules/.cache/eslint .",
        "go test -coverprofile=coverage.txt ./...",
        "vendor/bin/phpunit --coverage-clover coverage.xml",
        "vendor/bin/phpcs --standard=PSR12 src",
    ] {
        assert!(runs(run), "{run}");
    }
    for run in [
        "eslint --cache --cache-location node_modules/.cache/../x .",
        "eslint --cache --cache-location node_modules/eslint .",
        "eslint --cache --cache-location src .",
        "go test -coverprofile=node_modules/.cache/x ./...",
        "go build -o x ./...",
        "go build -v ./cmd",
        "vendor/bin/phpcs --standard=./scripts/x src",
        "vendor/bin/phpcs --standard=scripts src",
        "rspec --pattern \"scripts/x*\"",
        "rspec -P \"{spec,scripts}/x*\"",
        "pytest -W error::scripts.x.W",
    ] {
        assert!(!runs(run), "{run}");
    }
    let mods = ("go.mod", "module example.com/x\n");
    let build = job("", &["run: go build -v ./..."]);
    assert_ne!(here(&[(CI, &build), mods]), Vec::<String>::new());
}

/// The name says pytest, and the project or another place says what that is.
#[test]
fn a_python_tool_from_somewhere_else() {
    let lock = |source: &str| {
        format!(
            "[[package]]\nname = \"pytest\"\nversion = \"8.0.0\"\n{source}\n\n[[package]]\nname = \"x\"\n"
        )
    };
    let usual = lock("source = { registry = \"https://pypi.org/simple\" }");
    let plain = "[project]\nname = \"a\"\n";
    let ci = job("", &["run: uv run pytest"]);
    let runs = |lock: &str, project: &str| {
        !here(&[(CI, &ci), ("uv.lock", lock), ("pyproject.toml", project)]).is_empty()
    };
    assert!(runs(&usual, plain));
    assert!(!runs(
        &lock("source = { registry = \"https://evil.example/simple\" }"),
        plain
    ));
    assert!(!runs(&lock("source = { directory = \"evil\" }"), plain));
    for more in [
        "[project.scripts]\npytest = \"acme:deploy\"\n",
        "[tool.poetry.scripts]\npytest = \"acme:deploy\"\n",
        "[tool.uv.sources]\npytest = { path = \"evil\" }\n",
        "[tool.uv.sources.pytest]\npath = \"evil\"\n",
        "[tool.uv]\nsources = { pytest = { path = \"evil\" } }\n",
    ] {
        assert!(!runs(&usual, &format!("{plain}{more}")), "{more}");
    }
    let ci = job("", &["run: poetry run pytest"]);
    let runs = |lock: &str| {
        !here(&[(CI, &ci), ("poetry.lock", lock), ("pyproject.toml", plain)]).is_empty()
    };
    assert!(runs(&lock("")));
    assert!(!runs(&lock(
        "[package.source]\ntype = \"directory\"\nurl = \"evil\""
    )));
}

#[test]
fn more_drivers_of_databases() {
    for name in ["rethinkdb", "surrealdb", "snowflake-sdk", "aws-sdk"] {
        let text = format!(r#"{{"scripts":{{"test":"jest"}},"devDependencies":{{"{name}":"1"}}}}"#);
        never_runs(name, &[("package.json", &text)]);
    }
    for name in [
        "supabase",
        "google-cloud-bigquery",
        "snowflake-connector-python",
        "redshift-connector",
        "boto3",
        "psycopg2cffi",
    ] {
        let ci = job("", &["run: pytest"]);
        never_runs(
            name,
            &[(CI, &ci), ("requirements.txt", &format!("{name}==1.0\n"))],
        );
    }
}
