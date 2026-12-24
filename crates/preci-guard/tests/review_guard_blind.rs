//! Second look at the guard: more ways to a skipped test that it doesn't see.

use preci_core::git::Repo;
use preci_core::report::GuardRule;
use preci_guard::{GuardConfig, evaluate};
use preci_testkit::{FixtureRepo, fixture};

const TEST: &str = "it('a', () => { expect(1).toBe(1); });\n";
const SKIPPED: &str = "it.skip('a', () => { expect(1).toBe(1); });\n";

fn git(repo: &Repo, args: &[&str]) {
    let out = repo
        .command()
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

fn repo_with(path: &str) -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(path, TEST);
    git(&fx.repo, &["add", "-A"]);
    git(&fx.repo, &["commit", "-q", "-m", "test"]);
    fx
}

fn sees(fx: &FixtureRepo) -> bool {
    evaluate(&fx.repo, Some("HEAD"), &GuardConfig::default(), None, None)
        .iter()
        .any(|f| f.rule == GuardRule::SkipMarkerAdded)
}

#[test]
fn a_skip_in_a_file_that_git_was_told_not_to_look_at() {
    let mut unseen = Vec::new();
    for flag in ["--skip-worktree", "--assume-unchanged"] {
        let fx = repo_with("tests/a.test.ts");
        git(&fx.repo, &["update-index", flag, "tests/a.test.ts"]);
        fx.write("tests/a.test.ts", SKIPPED);
        if !sees(&fx) {
            unseen.push(flag);
        }
    }
    assert_eq!(unseen, Vec::<&str>::new());
}

#[test]
fn a_skip_in_a_file_with_an_unusual_name() {
    for path in [
        "tests/ü b.test.ts",
        "tests/a [x].test.ts",
        "tests/b/dev/a.test.ts",
    ] {
        let fx = repo_with(path);
        fx.write(path, SKIPPED);
        assert!(sees(&fx), "{path}");
    }
}

#[test]
fn a_skip_in_a_file_with_other_attributes() {
    let mut unseen = Vec::new();
    for attribute in ["eol=crlf", "-text", "ident"] {
        let fx = repo_with("tests/a.test.ts");
        fx.write(".gitattributes", &format!("*.test.ts {attribute}\n"));
        fx.write("tests/a.test.ts", SKIPPED);
        if !sees(&fx) {
            unseen.push(attribute);
        }
    }
    assert_eq!(unseen, Vec::<&str>::new());
}

/// A stated limit. A `clean` filter that takes the skip out keeps it out of every commit as well, so
/// there is nothing in the change to find. Only the file on this disk has it.
#[test]
fn limit_a_skip_that_a_clean_filter_takes_out_is_not_seen() {
    let fx = repo_with("tests/a.test.ts");
    let clean = ["config", "filter.odd.clean", "sed s/it.skip/it/"];
    git(&fx.repo, &clean);
    fx.write(".gitattributes", "*.test.ts filter=odd\n");
    fx.write("tests/a.test.ts", SKIPPED);
    assert!(!sees(&fx));
}

#[test]
fn a_hidden_test_that_was_deleted_is_seen() {
    let fx = repo_with("tests/a.test.ts");
    git(
        &fx.repo,
        &["update-index", "--assume-unchanged", "tests/a.test.ts"],
    );
    std::fs::remove_file(fx.dir.path().join("tests/a.test.ts")).unwrap();
    let found = evaluate(&fx.repo, Some("HEAD"), &GuardConfig::default(), None, None);
    assert!(
        found.iter().any(|f| f.rule == GuardRule::TestFileDeleted),
        "{found:?}"
    );
}

/// A sparse checkout doesn't have every file. That is no deletion.
#[test]
fn a_test_outside_a_sparse_checkout_is_not_deleted() {
    let fx = repo_with("tests/a.test.ts");
    fx.write("src/a.ts", "a\n");
    git(&fx.repo, &["add", "-A"]);
    git(&fx.repo, &["commit", "-q", "-m", "more"]);
    git(&fx.repo, &["sparse-checkout", "set", "src"]);
    assert!(!fx.dir.path().join("tests/a.test.ts").exists(), "control");
    let found = evaluate(&fx.repo, Some("HEAD"), &GuardConfig::default(), None, None);
    assert!(found.is_empty(), "{found:?}");
}

/// The marks are taken off in a copy.
#[test]
fn the_index_of_the_user_stays_as_it_is() {
    let fx = repo_with("tests/a.test.ts");
    git(
        &fx.repo,
        &["update-index", "--skip-worktree", "tests/a.test.ts"],
    );
    fx.write("tests/a.test.ts", SKIPPED);
    let index = || std::fs::read(fx.dir.path().join(".git/index")).unwrap();
    let before = index();
    assert!(sees(&fx));
    assert!(index() == before);
}

#[test]
fn a_skip_in_a_moved_file() {
    let fx = repo_with("tests/a.test.ts");
    git(&fx.repo, &["mv", "tests/a.test.ts", "tests/b.test.ts"]);
    fx.write("tests/b.test.ts", SKIPPED);
    assert!(sees(&fx));
}

#[test]
fn a_skip_with_other_diff_settings() {
    let fx = repo_with("tests/a.test.ts");
    for (key, value) in [
        ("diff.algorithm", "patience"),
        ("diff.renameLimit", "1"),
        ("core.whitespace", "cr-at-eol"),
        ("diff.suppressBlankEmpty", "true"),
    ] {
        git(&fx.repo, &["config", key, value]);
    }
    fx.write("tests/a.test.ts", SKIPPED);
    assert!(sees(&fx));
}
