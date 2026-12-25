//! A file that can't be read is an error, and never a check less.

mod common;

use common::{CI, job, package};
use preci_discover::{DiscoverError, discover};
use preci_testkit::{FixtureRepo, fixture, hold};

/// What each case has is read on its way to a check that runs here.
fn cases() -> Vec<Vec<(&'static str, String)>> {
    let lock = r#"{"packages": {"node_modules/jest": {}, "node_modules/eslint": {}}}"#;
    let scripts = package(&[("test", "jest"), ("lint", "eslint .")]);
    vec![
        vec![
            ("package.json", scripts.clone()),
            ("package-lock.json", lock.into()),
            (".npmrc", "save-exact=true\n".into()),
            ("compose.yml", "services: {}\n".into()),
            ("web/package.json", scripts),
        ],
        vec![
            (CI, job("", &["uses: ./.github/actions/test"])),
            (
                ".github/actions/test/action.yml",
                "runs:\n  using: composite\n  steps:\n    - run: cargo test\n      shell: bash\n"
                    .into(),
            ),
            ("Cargo.toml", "[package]\nname = \"a\"\n".into()),
            (".cargo/config.toml", "[build]\njobs = 2\n".into()),
        ],
        vec![
            ("go.mod", "module a\n".into()),
            ("a_test.go", "package a\n".into()),
            (".golangci.yml", "version: \"2\"\n".into()),
        ],
        vec![
            ("App.sln", String::new()),
            (
                "tests/App.Tests.csproj",
                "<PackageReference Include=\"Microsoft.NET.Test.Sdk\" />\n".into(),
            ),
        ],
    ]
}

fn repo_with(files: &[(&str, String)]) -> FixtureRepo {
    let fx = fixture("empty");
    for (path, text) in files {
        fx.write(path, text);
    }
    fx
}

#[test]
fn a_locked_file_is_an_error_and_never_a_check_less() {
    let mut errors = vec![];
    for files in cases() {
        let fx = repo_with(&files);
        let open = discover(&fx.repo).unwrap();
        for (path, _) in &files {
            let _held = hold(&fx.dir.path().join(path));
            match discover(&fx.repo) {
                Err(DiscoverError::Io { path: named, .. }) => {
                    assert_eq!(&named, path);
                    errors.push(*path);
                }
                Ok(found) => assert_eq!(found, open, "{path} is locked"),
                Err(e) => panic!("{path}: {e}"),
            }
        }
    }
    for path in [
        "package.json",
        "package-lock.json",
        ".github/actions/test/action.yml",
        "tests/App.Tests.csproj",
    ] {
        assert!(errors.contains(&path), "{path}: {errors:?}");
    }
}

/// The data of a database can be closed to everybody else.
#[test]
fn a_locked_file_that_git_ignores_stops_nothing() {
    let fx = repo_with(&cases()[0]);
    fx.write(".gitignore", "data/\n");
    fx.write("data/compose.yml", "services: {}\n");
    let _held = hold(&fx.dir.path().join("data/compose.yml"));
    assert!(discover(&fx.repo).is_ok());
}

#[cfg(unix)]
#[test]
fn a_closed_folder_counts_only_when_git_has_something_in_it() {
    let fx = repo_with(&cases()[0]);
    fx.write("data/a.txt", "a");
    let closed = || hold(&fx.dir.path().join("data"));
    {
        let _held = closed();
        assert!(discover(&fx.repo).is_ok());
    }
    let mut git = preci_testkit::sandboxed("git");
    git.current_dir(fx.dir.path()).args(["add", "data/a.txt"]);
    assert!(git.status().unwrap().success());
    let _held = closed();
    let e = discover(&fx.repo).unwrap_err();
    assert!(matches!(e, DiscoverError::Io { .. }), "{e}");
}
