//! What the key of a saved pass covers beside the contents of the files: a pass must not count for a
//! working copy in which the check could come out differently.

use std::collections::BTreeMap;
use std::path::Path;

use preci_core::config::{CheckDef, parse_config};
use preci_core::git::Repo;
use preci_runner::cache::{Snapshot, input_hash};
use preci_testkit::{FixtureRepo, fixture};

fn check(paths: &str) -> CheckDef {
    let yaml = format!("version: 1\nchecks:\n  t:\n    run: [echo, hi]\n{paths}");
    parse_config(&yaml)
        .unwrap()
        .checks
        .swap_remove("t")
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "protocol.file.allow=always"])
        // The git of preci runs in this process, with the settings of whoever runs the tests, and the
        // home of this one is empty. A file with line ends of its own would be an edit for the other.
        .args(["-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn key(repo: &Repo, check: &CheckDef) -> String {
    input_hash(repo, check, &BTreeMap::new()).unwrap()
}

/// A repo with the files `tool.sh` and `src/a.txt`, all committed.
fn repo() -> FixtureRepo {
    let fx = fixture("empty");
    fx.write("tool.sh", "#!/bin/sh\n");
    fx.write("src/a.txt", "a\n");
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "files"]);
    fx
}

/// As [`repo`], with a submodule at `sub` that has the file `a.txt`.
fn with_submodule() -> (FixtureRepo, tempfile::TempDir) {
    let fx = repo();
    let sub = tempfile::tempdir().unwrap();
    git(sub.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(sub.path().join("a.txt"), "a\n").unwrap();
    git(sub.path(), &["add", "-A"]);
    git(sub.path(), &["commit", "-q", "-m", "one"]);
    let url = sub.path().to_string_lossy().replace('\\', "/");
    git(fx.dir.path(), &["submodule", "add", "-q", &url, "sub"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "with a submodule"]);
    (fx, sub)
}

#[test]
fn a_mode_in_a_commit_counts() {
    let fx = repo();
    let all = check("");
    let before = key(&fx.repo, &all);
    let dir = fx.dir.path();
    git(dir, &["config", "core.fileMode", "false"]);
    git(dir, &["update-index", "--chmod=+x", "tool.sh"]);
    let staged = key(&fx.repo, &all);
    assert_ne!(before, staged);
    git(dir, &["commit", "-q", "-m", "may run"]);
    let committed = key(&fx.repo, &all);
    assert_ne!(before, committed);
    git(dir, &["update-index", "--chmod=-x", "tool.sh"]);
    git(dir, &["commit", "-q", "-m", "may not run"]);
    assert_eq!(before, key(&fx.repo, &all), "the same files as at first");
}

/// The contents of the file were edited before, so git calls it changed either way.
#[test]
fn a_mode_of_an_edited_file_counts_also_during_a_run() {
    let fx = repo();
    let dir = fx.dir.path();
    git(dir, &["config", "core.fileMode", "false"]);
    fx.write("tool.sh", "#!/bin/sh\n# edited\n");
    let before = Snapshot::take(&fx.repo).unwrap();
    git(dir, &["update-index", "--chmod=+x", "tool.sh"]);
    let after = Snapshot::take(&fx.repo).unwrap();
    let hash = |s: &Snapshot| s.input_hash(&check(""), &BTreeMap::new()).unwrap();
    assert_ne!(hash(&before), hash(&after));
    assert_eq!(before.changes_to(&after).tracked, ["tool.sh"]);
}

#[cfg(unix)]
#[test]
fn a_mode_on_the_disk_counts() {
    use std::os::unix::fs::PermissionsExt;
    let fx = repo();
    let before = key(&fx.repo, &check(""));
    let tool = fx.dir.path().join("tool.sh");
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(before, key(&fx.repo, &check("")));
}

/// A new file that a check stages has not changed by that.
#[test]
fn to_stage_a_new_file_changes_nothing_during_a_run() {
    let fx = repo();
    fx.write("new.txt", "x\n");
    let before = Snapshot::take(&fx.repo).unwrap();
    git(fx.dir.path(), &["add", "new.txt"]);
    let after = Snapshot::take(&fx.repo).unwrap();
    let changes = before.changes_to(&after);
    assert!(!changes.invalidates(), "{changes:?}");
}

/// `skip-worktree` and `assume-unchanged` hide an edit from git.
#[test]
fn an_edit_that_git_was_told_not_to_look_at_counts() {
    for flag in ["--skip-worktree", "--assume-unchanged"] {
        let fx = repo();
        let watched = check("    paths: ['src/**']\n");
        git(fx.dir.path(), &["update-index", flag, "src/a.txt"]);
        let before = key(&fx.repo, &watched);
        fx.write("src/a.txt", "hidden\n");
        let edited = key(&fx.repo, &watched);
        assert_ne!(before, edited, "{flag}");
        std::fs::remove_file(fx.dir.path().join("src/a.txt")).unwrap();
        let gone = key(&fx.repo, &watched);
        assert!(gone != before && gone != edited, "{flag}");
    }
}

/// The blobs stay the same, but a checkout writes other bytes.
#[test]
fn git_attributes_count_for_a_check_that_does_not_name_them() {
    let fx = repo();
    let watched = check("    paths: ['src/**']\n");
    let before = key(&fx.repo, &watched);
    fx.write(".gitattributes", "*.txt text eol=crlf\n");
    let edited = key(&fx.repo, &watched);
    assert_ne!(before, edited);
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "attributes"]);
    assert_ne!(before, key(&fx.repo, &watched));
}

/// git names only the submodule, never the files in it, so a glob for those can't match.
#[test]
fn another_commit_of_a_submodule_counts_for_a_check_of_its_files() {
    let (fx, _sub) = with_submodule();
    let watched = check("    paths: ['sub/**']\n");
    let before = key(&fx.repo, &watched);
    let inside = fx.dir.path().join("sub");
    git(
        &inside,
        &["commit", "-q", "--allow-empty", "-m", "another one"],
    );
    let moved = key(&fx.repo, &watched);
    assert_ne!(before, moved);
    git(fx.dir.path(), &["commit", "-q", "-a", "-m", "moved"]);
    assert_ne!(before, key(&fx.repo, &watched));
}

#[test]
fn a_new_file_in_a_submodule_counts_but_does_not_stop_a_run() {
    let (fx, _sub) = with_submodule();
    let before = Snapshot::take(&fx.repo).unwrap();
    fx.write("sub/new.txt", "x\n");
    let after = Snapshot::take(&fx.repo).unwrap();
    let hash = |s: &Snapshot| s.input_hash(&check(""), &BTreeMap::new()).unwrap();
    assert_ne!(hash(&before), hash(&after));
    // Such as what a build leaves there.
    assert!(!before.changes_to(&after).invalidates());
    fx.write("sub/new.txt", "y\n");
    assert_ne!(hash(&after), key(&fx.repo, &check("")));
}

/// A new worktree has an empty folder there until `git submodule update --init`.
#[test]
fn a_submodule_that_is_not_checked_out_counts() {
    let (fx, _sub) = with_submodule();
    let trees = tempfile::tempdir().unwrap();
    let tree = trees.path().join("second");
    let path = tree.to_string_lossy().into_owned();
    git(fx.dir.path(), &["worktree", "add", "-q", "--detach", &path]);
    let second = Repo::discover(&tree).unwrap().unwrap();
    let all = check("");
    assert_ne!(key(&fx.repo, &all), key(&second, &all));
    git(&tree, &["submodule", "update", "-q", "--init"]);
    // A new time makes git read the file again, instead of only when it was written in the same moment
    // as the index.
    let file = tree.join("sub/a.txt");
    std::fs::write(&file, std::fs::read(&file).unwrap()).unwrap();
    let (one, two) = (
        Snapshot::take(&fx.repo).unwrap(),
        Snapshot::take(&second).unwrap(),
    );
    assert!(
        one.is_clean() && two.is_clean(),
        "ONE {one:#?}\nTWO {two:#?}"
    );
    let h = |s: &Snapshot| s.input_hash(&all, &BTreeMap::new()).unwrap();
    assert_eq!(h(&one), h(&two), "ONE {one:#?}\nTWO {two:#?}");
}

/// `ignore = all` hides a submodule from `git status` and `git diff`.
#[test]
fn a_submodule_that_git_was_told_to_ignore_counts() {
    let (fx, _sub) = with_submodule();
    let dir = fx.dir.path();
    let ignore = ["config", "-f", ".gitmodules", "submodule.sub.ignore", "all"];
    git(dir, &ignore);
    git(dir, &["commit", "-q", "-a", "-m", "ignore it"]);
    let before = key(&fx.repo, &check(""));
    git(
        &dir.join("sub"),
        &["commit", "-q", "--allow-empty", "-m", "another one"],
    );
    assert_ne!(before, key(&fx.repo, &check("")));
}
