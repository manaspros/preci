//! A file that can't be read is an error, and never a check less.

mod common;

use common::{CI, job, package};
use preci_discover::{DiscoverError, discover, hosted, typed};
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

/// The folders below the root are opened on other threads. What can't be read there counts as well,
/// in each search of a process: the driver in this file is why the tests don't run unasked.
#[test]
fn a_locked_file_below_the_root_is_an_error_each_time() {
    let mut files = cases().remove(0);
    let driver = r#"{"dependencies": {"pg": "8"}}"#;
    files[4] = ("apps/web/package.json", driver.into());
    let fx = repo_with(&files);
    let open = discover(&fx.repo).unwrap();
    {
        let _held = hold(&fx.dir.path().join("apps/web/package.json"));
        for search in 1..=2 {
            match discover(&fx.repo) {
                Err(DiscoverError::Io { path, .. }) => assert_eq!(path, "apps/web/package.json"),
                other => panic!("search {search}: {other:?}"),
            }
        }
    }
    assert_eq!(discover(&fx.repo).unwrap(), open);
}

/// A command is started again only when nothing speaks against it, and here nobody knows.
#[test]
fn a_test_is_not_repeated_when_a_file_is_locked() {
    let mut files = cases().remove(0);
    files[4] = ("apps/web/package.json", "{}".into());
    let fx = repo_with(&files);
    let words = ["npm".to_string(), "test".to_string()];
    let repeats = || typed::may_repeat(&fx.repo.root, &fx.repo.root, &words);
    assert!(repeats());
    let _held = hold(&fx.dir.path().join("apps/web/package.json"));
    assert!(!repeats());
}

/// What was read without a locked file is not kept for the next question.
#[test]
fn half_an_answer_is_not_used_again() {
    let mut files = cases().remove(0);
    let deploys = package(&[("test", "vercel deploy --prod")]);
    files[4] = ("apps/web/package.json", deploys);
    files.push(("apps/api/package.json", package(&[("test", "jest")])));
    let fx = repo_with(&files);
    let ci = "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: npm run test --workspaces\n";
    let keeps = || hosted::read(&fx.repo.root, "ci.yml", ci).unwrap().keep;
    let deploys = || keeps().is_some_and(|keep| keep.contains("vercel deploy"));
    let locked = || hold(&fx.dir.path().join("apps/web/package.json"));
    {
        let _held = locked();
        assert!(discover(&fx.repo).is_err());
    }
    assert!(deploys(), "after a search: {:?}", keeps());
    discover(&repo_with(&files).repo).unwrap();
    {
        // This one starts with nothing.
        let _held = locked();
        let keep = keeps().expect("nobody knows what it does");
        assert!(keep.contains("apps/web/package.json"), "{keep}");
    }
    assert!(deploys(), "after the same question: {:?}", keeps());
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
