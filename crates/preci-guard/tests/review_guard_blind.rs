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

/// The commit of another repo, which this one never has.
const THERE: &str = "1111111111111111111111111111111111111111";
const MOVED_ON: &str = "2222222222222222222222222222222222222222";

/// An entry of a submodule, with the folder that git leaves when it isn't checked out.
fn submodule(fx: &FixtureRepo, path: &str, commit: &str) {
    std::fs::create_dir_all(fx.dir.path().join(path)).unwrap();
    let entry = format!("160000,{commit},{path}");
    git(&fx.repo, &["update-index", "--add", "--cacheinfo", &entry]);
}

fn without(fx: &FixtureRepo, path: &str) {
    git(&fx.repo, &["rm", "-q", "--cached", path]);
    std::fs::remove_dir(fx.dir.path().join(path)).unwrap();
}

/// Against the last commit, with every file protected in one section, so that each older form the
/// guard can want is asked for.
fn looked(fx: &FixtureRepo) -> Vec<preci_core::report::GuardFlag> {
    let cfg = GuardConfig {
        protected: vec!["**#tool.pytest".to_string()],
    };
    evaluate(&fx.repo, Some("HEAD"), &cfg, None, None)
}

fn with_submodule() -> FixtureRepo {
    let fx = repo_with("a.test.js");
    submodule(&fx, "sub", THERE);
    git(&fx.repo, &["commit", "-q", "-m", "submodule"]);
    fx
}

/// The id of a submodule is a commit of another repo: there are no contents to look at.
#[test]
fn a_submodule_has_no_contents_to_look_at() {
    type Case = (&'static str, fn(&FixtureRepo));
    let cases: [Case; 8] = [
        ("removed", |fx| without(fx, "sub")),
        ("new", |fx| submodule(fx, "other", THERE)),
        ("at another commit", |fx| submodule(fx, "sub", MOVED_ON)),
        ("moved", |fx| {
            without(fx, "sub");
            submodule(fx, "sub2", THERE);
        }),
        ("now a folder", |fx| {
            without(fx, "sub");
            fx.write("sub/x.txt", "x\n");
            git(&fx.repo, &["add", "sub"]);
        }),
        ("now a folder, not added", |fx| {
            without(fx, "sub");
            fx.write("sub/x.txt", "x\n");
        }),
        ("now a file", |fx| {
            without(fx, "sub");
            fx.write("sub", "x\n");
            git(&fx.repo, &["add", "sub"]);
        }),
        ("folder gone", |fx| {
            std::fs::remove_dir(fx.dir.path().join("sub")).unwrap()
        }),
    ];
    let mut wrong = Vec::new();
    for (name, change) in cases {
        for committed in [false, true] {
            let fx = with_submodule();
            git(&fx.repo, &["branch", "base"]);
            change(&fx);
            let flags = if committed {
                git(&fx.repo, &["commit", "-q", "--allow-empty", "-m", "change"]);
                evaluate(&fx.repo, Some("base"), &GuardConfig::default(), None, None)
            } else {
                looked(&fx)
            };
            if blind(&flags) {
                wrong.push(format!("{name}, committed: {committed}: {flags:?}"));
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

#[test]
fn a_folder_or_a_file_that_becomes_a_submodule_is_looked_at() {
    for path in ["tests/a.test.js", "tests/b/a.test.js"] {
        let fx = repo_with(path);
        let folder = path.strip_suffix("/a.test.js").unwrap();
        let link = if folder == "tests" { path } else { folder };
        git(&fx.repo, &["rm", "-q", "-r", link]);
        submodule(&fx, link, THERE);
        let flags = looked(&fx);
        assert!(!blind(&flags), "{path}: {flags:?}");
        let gone = flags
            .iter()
            .any(|f| f.rule == GuardRule::TestFileDeleted && f.file.as_deref() == Some(path));
        assert!(gone, "{path}: {flags:?}");
    }
}

/// Its old lines are not lost when the diff has a file twice, once for each type.
#[test]
fn a_test_that_becomes_a_tracked_link_loses_its_tests_in_sight() {
    let fx = repo_with("a.test.js");
    fx.write("target", "elsewhere");
    let out = fx
        .repo
        .command()
        .args(["hash-object", "-w", "target"])
        .output()
        .unwrap();
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    std::fs::write(fx.dir.path().join("a.test.js"), "elsewhere").unwrap();
    std::fs::remove_file(fx.dir.path().join("target")).unwrap();
    git(&fx.repo, &["config", "core.symlinks", "false"]);
    let entry = format!("120000,{id},a.test.js");
    git(&fx.repo, &["update-index", "--cacheinfo", &entry]);
    let flags = looked(&fx);
    assert!(!blind(&flags), "{flags:?}");
    let gone = flags.iter().any(|f| f.rule == GuardRule::TestFileDeleted);
    assert!(gone, "{flags:?}");
}

/// Not every file is text. That is no reason to say that git gave no answer.
#[test]
fn a_file_that_is_not_utf8_can_be_deleted_and_moved() {
    let fx = fixture("empty");
    let bytes = b"\x89PNG\r\n\x1a\n\xff\xfe\nline\nmore\n";
    for name in ["a.png", "b.png"] {
        std::fs::write(fx.dir.path().join(name), bytes).unwrap();
    }
    git(&fx.repo, &["add", "-A"]);
    git(&fx.repo, &["commit", "-q", "-m", "pictures"]);
    std::fs::remove_file(fx.dir.path().join("a.png")).unwrap();
    std::fs::rename(fx.dir.path().join("b.png"), fx.dir.path().join("c.png")).unwrap();
    let flags = looked(&fx);
    assert!(!blind(&flags), "{flags:?}");
}

#[test]
fn a_file_that_git_only_intends_to_add_is_looked_at() {
    let fx = repo_with("a.test.js");
    fx.write("b.test.js", SKIPPED);
    git(&fx.repo, &["add", "--intent-to-add", "b.test.js"]);
    let flags = looked(&fx);
    assert!(!blind(&flags), "{flags:?}");
    assert!(sees(&fx), "{flags:?}");
}

/// A partial clone gets the old contents when they are wanted. Without the other side it can't, and
/// then git has no answer to a question that has one.
#[test]
fn a_partial_clone_that_cannot_fetch_is_said() {
    let source = repo_with("a.test.js");
    git(&source.repo, &["config", "uploadpack.allowFilter", "true"]);
    let url = format!(
        "file:///{}",
        source
            .dir
            .path()
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let place = tempfile::tempdir().unwrap();
    let dir = place.path().join("clone");
    let clone = |dir: &std::path::Path| {
        let args = ["clone", "-q", "--filter=blob:none", "--no-checkout", &url];
        let out = source.repo.command().args(args).arg(dir).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let repo = Repo::discover(dir).unwrap().unwrap();
        git(&repo, &["read-tree", "HEAD"]);
        std::fs::write(dir.join("a.test.js"), SKIPPED).unwrap();
        repo
    };
    let online = clone(&dir);
    let flags = evaluate(&online, Some("HEAD"), &GuardConfig::default(), None, None);
    assert!(!blind(&flags), "{flags:?}");
    let offline = clone(&place.path().join("other"));
    git(
        &offline,
        &["remote", "set-url", "origin", "file:///no/such/repo"],
    );
    let flags = evaluate(&offline, Some("HEAD"), &GuardConfig::default(), None, None);
    assert!(blind(&flags), "{flags:?}");
}

/// The older form of the new file is a list of files, which has no contents either.
#[test]
fn a_folder_that_becomes_a_file_has_no_older_form() {
    let fx = repo_with("notes/a.txt");
    git(&fx.repo, &["rm", "-q", "-r", "notes"]);
    fx.write("notes", "x\n");
    git(&fx.repo, &["add", "notes"]);
    let flags = looked(&fx);
    assert!(!blind(&flags), "{flags:?}");
}
