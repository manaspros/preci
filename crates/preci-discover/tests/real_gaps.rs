//! When the workflows give no lint, no types or no unit test that runs here, the repo's own scripts
//! and tools do.

mod common;

use common::{CI, found, held, here, job};
use preci_core::config::CheckKind;

const PACKAGE: &str = r#"{"scripts":{"lint":"eslint .","type-check":"tsc --noEmit","test:unit":"vitest run","test:e2e":"playwright test","build":"next build"}}"#;

/// The path and the text of each.
type Files<'a> = &'a [(&'a str, &'a str)];

fn names(files: &[(&str, &str)]) -> Vec<String> {
    let mut names: Vec<_> = here(files)
        .iter()
        .map(|c| c.split_once(": ").unwrap().1.to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn scripts_fill_what_the_workflow_does_not_check_here() {
    let deploys = job("", &["run: npx vercel deploy"]);
    let files = [
        (CI, &*deploys),
        ("package.json", PACKAGE),
        ("pnpm-lock.yaml", ""),
    ];
    assert_eq!(
        names(&files),
        ["pnpm run lint", "pnpm run test:unit", "pnpm run type-check"]
    );
    // It has a lint and types already, whatever the step is called.
    let ci = job("", &["{ name: Quality, run: eslint . && tsc --noEmit }"]);
    let files = [(CI, &*ci), ("package.json", PACKAGE)];
    assert_eq!(
        names(&files),
        ["eslint . && tsc --noEmit", "npm run test:unit"]
    );
}

#[test]
fn a_repo_without_a_workflow_gets_the_same() {
    assert_eq!(
        names(&[("package.json", PACKAGE)]),
        ["npm run lint", "npm run test:unit", "npm run type-check"]
    );
}

/// The workflow starts a database for these tests. Here they would find the user's own.
#[test]
fn a_test_that_gets_a_database_there_is_not_taken_from_the_scripts() {
    let with_db = job(
        "services: { db: { image: 'postgres:16' } }",
        &["run: npm test"],
    );
    let package = r#"{"scripts":{"lint":"eslint .","test":"jest"}}"#;
    assert_eq!(
        names(&[(CI, &with_db), ("package.json", package)]),
        ["npm run lint"]
    );
    // Its name says that this one needs none.
    let package = r#"{"scripts":{"test":"jest","test:unit":"jest unit"}}"#;
    assert_eq!(
        names(&[(CI, &with_db), ("package.json", package)]),
        ["npm run test:unit"]
    );
    let compose = "services:\n  db:\n    image: postgres:16\n";
    let package = r#"{"scripts":{"lint":"eslint .","test":"jest"}}"#;
    assert_eq!(
        names(&[("compose.yaml", compose), ("package.json", package)]),
        ["npm run lint"]
    );
}

#[test]
fn each_language_has_its_own_tools() {
    let cases: &[(Files, &[&str])] = &[
        (
            &[("go.mod", "module x"), ("x_test.go", "")],
            &["go test ./..."],
        ),
        (
            &[
                ("go.mod", "module x"),
                ("x_test.go", ""),
                (".golangci.yml", ""),
            ],
            &["go test ./...", "golangci-lint run"],
        ),
        (
            &[
                ("uv.lock", "name = \"ruff\"\nname = \"pytest\"\n"),
                ("tests/test_a.py", ""),
                (
                    "pyproject.toml",
                    "[dependency-groups]\ndev = [\"pytest\", \"ruff\"]\n[tool.ruff]\nline-length = 99\n",
                ),
            ],
            &["uv run pytest", "uv run ruff check"],
        ),
        (
            &[
                ("poetry.lock", "name = \"pytest\"\n"),
                ("tests/test_a.py", ""),
                (
                    "pyproject.toml",
                    "[tool.poetry.group.dev.dependencies]\npytest = \"*\"\n",
                ),
            ],
            &["poetry run pytest"],
        ),
        (
            &[(
                "composer.json",
                r#"{"scripts":{"test":"phpunit","lint":"pint --test"}}"#,
            )],
            &[],
        ),
        (
            &[
                ("gradlew", ""),
                ("build.gradle.kts", ""),
                ("src/test/java/ATest.java", ""),
            ],
            &[],
        ),
        (
            &[
                ("Gemfile.lock", "    rubocop (1.60)\n"),
                (".rubocop.yml", ""),
            ],
            &["bundle exec rubocop"],
        ),
        (
            &[(
                "deno.json",
                r#"{"tasks":{"test":"deno test","lint":"deno lint"}}"#,
            )],
            &[],
        ),
    ];
    for (files, want) in cases {
        assert_eq!(names(files), *want, "{files:?}");
        // The files of these tools aren't read, so a person is asked.
        assert_eq!(held(files).is_empty(), !want.is_empty(), "{files:?}");
    }
}

/// A web app and its server, each in a folder of its own.
#[test]
fn projects_in_subfolders() {
    let files = [
        ("web/package.json", r#"{"scripts":{"lint":"eslint ."}}"#),
        ("web/pnpm-lock.yaml", ""),
        ("server/go.mod", "module x"),
        ("server/x_test.go", ""),
        (
            "node_modules/a/package.json",
            r#"{"scripts":{"test":"jest"}}"#,
        ),
    ];
    assert_eq!(
        here(&files),
        [
            "server/test: go test ./... in server",
            "web/lint: pnpm run lint in web"
        ]
    );
}

/// Nothing is made up: a check that can't start would block each push.
#[test]
fn a_tool_that_the_repo_does_not_use_is_not_run() {
    assert_eq!(names(&[("go.mod", "module x")]), ["go test ./..."]);
    assert_eq!(
        names(&[("pyproject.toml", "[project]\nname = \"x\"\n")]),
        [""; 0]
    );
    assert_eq!(
        names(&[("package.json", r#"{"scripts":{"dev":"vite"}}"#)]),
        [""; 0]
    );
}

#[test]
fn the_types_in_tox_are_not_taken_for_the_tests() {
    let ci = job("", &["run: uv run --locked tox run -e typing"]);
    let files = [
        (CI, &*ci),
        ("uv.lock", "name = \"pytest\"\n"),
        (
            "pyproject.toml",
            "[dependency-groups]\ndev = [\"pytest\"]\n",
        ),
    ];
    assert!(names(&files).contains(&"uv run pytest".to_string()));
}

#[test]
fn a_look_is_not_taken_for_the_tests() {
    let ci = job(
        "",
        &["run: test -f README.md", "run: 'test -z \"$(gofmt -l .)\"'"],
    );
    let files = [(CI, &*ci), ("go.mod", "module x")];
    assert!(
        names(&files).contains(&"go test ./...".to_string()),
        "{:?}",
        names(&files)
    );
}

#[test]
fn a_project_shares_the_lock_file_of_its_workspace() {
    let project = "[dependency-groups]\ndev = [\"ruff\"]\n";
    let files = [
        ("uv.lock", "name = \"ruff\"\n"),
        ("api/pyproject.toml", project),
    ];
    assert_eq!(names(&files), ["uv run ruff check in api"]);
}

/// A folder with test data can have files that are broken on purpose.
#[test]
fn a_broken_file_in_a_subfolder_stops_nothing() {
    let files = [
        ("package.json", r#"{"scripts":{"test":"jest"}}"#),
        ("web/package.json", "no json"),
    ];
    assert_eq!(names(&files), ["npm test"]);
}

#[test]
fn a_project_fills_what_the_root_can_not_run() {
    let root = r#"{"scripts":{"lint":"biome check --write .","test":"jest"}}"#;
    let api = "[dependency-groups]\ndev = [\"ruff\", \"pytest\"]\n";
    let compose = "services:\n  db:\n    image: postgres:16\n";
    let files = [
        (
            "package.json",
            r#"{"scripts":{"lint":"node scripts/fix.js && eslint . && git push"}}"#,
        ),
        ("uv.lock", "name = \"ruff\"\nname = \"pytest\"\n"),
        ("api/pyproject.toml", api),
    ];
    assert!(
        names(&files).contains(&"uv run ruff check in api".to_string()),
        "{:?}",
        names(&files)
    );
    // What the root can only offer isn't offered again for each project.
    let files = [
        ("package.json", root),
        ("compose.yml", compose),
        ("uv.lock", "name = \"ruff\"\nname = \"pytest\"\n"),
        ("api/pyproject.toml", api),
    ];
    let held = held(&files);
    assert_eq!(
        held.iter().filter(|h| h.contains("test")).count(),
        1,
        "{held:?}"
    );
}

/// A package can be called like a tool, and the shell has a `test` of its own.
#[test]
fn a_name_is_not_taken_for_a_tool() {
    for step in [
        "run: yarn workspace @acme/eslint-plugin build",
        "run: pnpm --filter eslint-config build",
        "run: cargo build --bin ruff",
    ] {
        let files = [(CI, &*job("", &[step])), ("package.json", PACKAGE)];
        assert!(
            names(&files).contains(&"npm run lint".to_string()),
            "{step}"
        );
    }
    let format = job("", &["run: test -z \"$(gofmt -l .)\""]);
    let kinds: Vec<_> = found(&[(CI, &format)]).iter().map(|c| c.def.kind).collect();
    assert_eq!(kinds, [CheckKind::Lint]);
}
