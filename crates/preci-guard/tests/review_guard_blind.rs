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

/// A base that is there and can't be read is not one that is missing.
#[test]
// git writes its objects read-only, and this one is a throwaway.
#[allow(clippy::permissions_set_readonly_false)]
fn a_base_that_git_cannot_read_is_said() {
    let fx = repo_with("a.test.js");
    git(&fx.repo, &["branch", "base"]);
    let id = fx.repo.head().unwrap();
    git(&fx.repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
    let object = fx
        .repo
        .common_dir
        .join("objects")
        .join(&id[..2])
        .join(&id[2..]);
    let mut may = std::fs::metadata(&object).unwrap().permissions();
    may.set_readonly(false);
    std::fs::set_permissions(&object, may).unwrap();
    std::fs::write(&object, "broken").unwrap();
    let flags = evaluate(&fx.repo, Some("base"), &GuardConfig::default(), None, None);
    let blind = flags.iter().any(|f| f.rule == GuardRule::CouldNotLook);
    assert!(blind, "{flags:?}");
}

/// A git that never starts when the guard asks for the new files. The test hooks are set by
/// environment, so this test program runs itself again as the guard.
#[cfg(debug_assertions)] // the freeze hook is for debug builds only (R7)
#[test]
fn new_files_that_git_does_not_name_are_said() {
    if std::env::var_os("PRECI_GUARD_ROLE").is_some() {
        let repo = Repo::discover(std::path::Path::new(".")).unwrap().unwrap();
        let flags = evaluate(&repo, Some("HEAD"), &GuardConfig::default(), None, None);
        println!("{flags:?}");
        return;
    }
    let fx = repo_with("a.test.js");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["new_files_that_git", "--nocapture"])
        .current_dir(fx.dir.path())
        .env("PRECI_GUARD_ROLE", "guard")
        .env("PRECI_TEST_FREEZE_GIT", "ls-files --others:2")
        .env("PRECI_TEST_FROZEN_MS", "500")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("CouldNotLook"), "{said}");
}

fn blind(flags: &[preci_core::report::GuardFlag]) -> bool {
    flags.iter().any(|f| f.rule == GuardRule::CouldNotLook)
}

/// Without a commit there is nothing to compare with. git has nothing to answer, which is not the
/// same as giving no answer.
#[test]
fn a_repo_without_a_commit_is_not_one_that_git_cannot_read() {
    let fx = fixture("empty");
    git(&fx.repo, &["checkout", "-q", "--orphan", "unborn"]);
    fx.write("a.test.js", SKIPPED);
    fx.write("pyproject.toml", "[tool.pytest]\naddopts = \"-q\"\n");
    git(&fx.repo, &["add", "pyproject.toml"]);
    for base in [None, Some("HEAD"), Some("no-such-branch")] {
        let flags = evaluate(&fx.repo, base, &GuardConfig::default(), None, None);
        assert!(!blind(&flags), "{base:?}: {flags:?}");
    }
}

#[test]
fn a_file_that_this_change_adds_has_no_older_form_and_that_is_an_answer() {
    let fx = repo_with("a.test.js");
    fx.write("pyproject.toml", "[tool.pytest]\naddopts = \"-q\"\n");
    git(&fx.repo, &["add", "pyproject.toml"]);
    fx.write("b.test.js", TEST);
    let flags = evaluate(&fx.repo, Some("HEAD"), &GuardConfig::default(), None, None);
    assert!(!blind(&flags), "{flags:?}");
}
