use std::path::Path;
use std::process::Command;

use preci_core::git::{Line, Moved, Repo};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(dir.path().join("a.txt"), "a\n").expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "init"]);
    dir
}

#[test]
fn no_origin_default_branch() {
    let dir = init_repo();
    let repo = Repo::discover(dir.path())
        .expect("discover")
        .expect("is a repo");
    assert_eq!(
        repo.default_branch().expect("default_branch"),
        Some("main".to_string())
    );
}

#[test]
fn merge_base_none_on_orphan() {
    let dir = init_repo();
    git(dir.path(), &["checkout", "-q", "--orphan", "island"]);
    std::fs::write(dir.path().join("b.txt"), "b\n").expect("write");
    git(dir.path(), &["add", "b.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "island"]);
    let repo = Repo::discover(dir.path())
        .expect("discover")
        .expect("is a repo");
    assert_eq!(repo.merge_base("main").expect("merge_base"), None);
}

#[test]
fn valid_origin_head_is_returned() {
    let dir = init_repo();
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/trunk", "HEAD"],
    );
    git(
        dir.path(),
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    );
    let repo = Repo::discover(dir.path())
        .expect("discover")
        .expect("is a repo");
    assert_eq!(
        repo.default_branch().expect("default_branch"),
        Some("origin/trunk".to_string())
    );
    assert!(
        repo.merge_base("origin/trunk")
            .expect("merge_base")
            .is_some()
    );
}

#[test]
fn dangling_origin_head_falls_back_to_local_main() {
    let dir = init_repo();
    // origin/HEAD names origin/gone, which does not exist.
    git(
        dir.path(),
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/gone",
        ],
    );
    let repo = Repo::discover(dir.path())
        .expect("discover")
        .expect("is a repo");
    assert_eq!(
        repo.default_branch().expect("default_branch"),
        Some("main".to_string())
    );
}

fn default_branch_of(dir: &Path) -> Option<String> {
    let repo = Repo::discover(dir).expect("discover").expect("is a repo");
    repo.default_branch().expect("default_branch")
}

/// `git push` and `git remote add` leave no origin/HEAD, so the branch itself has to do.
#[test]
fn the_remote_branch_wins_over_the_local_one_without_origin_head() {
    for name in ["main", "master"] {
        let dir = init_repo();
        git(dir.path(), &["branch", "-m", name]);
        let remote = format!("refs/remotes/origin/{name}");
        git(dir.path(), &["update-ref", &remote, "HEAD"]);
        assert_eq!(
            default_branch_of(dir.path()),
            Some(format!("origin/{name}"))
        );
    }
}

#[test]
fn a_remote_with_another_name_is_found_through_the_upstream() {
    let dir = init_repo();
    let p = dir.path();
    git(p, &["update-ref", "refs/remotes/company/main", "HEAD"]);
    git(p, &["config", "remote.company.url", "unused"]);
    git(
        p,
        &[
            "config",
            "remote.company.fetch",
            "+refs/heads/*:refs/remotes/company/*",
        ],
    );
    git(p, &["config", "branch.main.remote", "company"]);
    git(p, &["config", "branch.main.merge", "refs/heads/main"]);
    assert_eq!(default_branch_of(p), Some("company/main".to_string()));
    // An upstream that was never fetched, or was deleted, is no use.
    git(p, &["update-ref", "-d", "refs/remotes/company/main"]);
    assert_eq!(default_branch_of(p), Some("main".to_string()));
}

#[test]
fn current_branch_is_none_when_detached() {
    let dir = init_repo();
    let repo = Repo::discover(dir.path())
        .expect("discover")
        .expect("is a repo");
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));
    git(dir.path(), &["checkout", "-q", "--detach"]);
    assert_eq!(repo.current_branch().unwrap(), None);
}

/// The id of the files is the one that a commit of all of them gets.
#[test]
fn files_id_is_the_tree_of_a_commit_of_everything() {
    let tmp = init_repo();
    let dir = tmp.path();
    let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
    for name in ["edited", "staged", "deleted", "same"] {
        write(name, "1\n");
    }
    write(".gitignore", "ignored\n");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", "files"]);
    let repo = Repo::discover(dir).unwrap().unwrap();
    let head = || repo.tree_of("HEAD").unwrap().unwrap();
    assert_eq!(repo.files_id().unwrap(), head());
    write("ignored", "x\n");
    assert_eq!(repo.files_id().unwrap(), head());

    write("edited", "2\n");
    write("staged", "2\n");
    git(dir, &["add", "staged"]);
    std::fs::remove_file(dir.join("deleted")).unwrap();
    write("new", "x\n");
    let index = || std::fs::read(dir.join(".git/index")).unwrap();
    let objects = || {
        let all = std::fs::read_dir(dir.join(".git/objects")).unwrap();
        all.count()
    };
    let before = (index(), objects());
    let id = repo.files_id().unwrap();
    assert!(
        (index(), objects()) == before,
        "the repo has to stay as it is"
    );
    assert_ne!(id, head());
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", "all"]);
    assert_eq!(id, head());
}

/// Same length, and as new as the index: only the content tells.
#[test]
fn files_id_sees_an_edit_right_after_git_add() {
    let tmp = init_repo();
    let dir = tmp.path();
    for round in 0..5 {
        std::fs::write(dir.join("a"), format!("{round}a\n")).unwrap();
        git(dir, &["add", "-A"]);
        std::fs::write(dir.join("a"), format!("{round}b\n")).unwrap();
        let repo = Repo::discover(dir).unwrap().unwrap();
        let id = repo.files_id().unwrap();
        git(dir, &["commit", "-q", "-a", "-m", "b"]);
        assert_eq!(Some(id), repo.tree_of("HEAD").unwrap(), "round {round}");
    }
}

#[test]
fn files_id_sees_a_file_that_git_was_told_not_to_look_at() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let tmp = init_repo();
        let dir = tmp.path();
        std::fs::write(dir.join("a"), "1\n").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-m", "a"]);
        git(dir, &["update-index", flag, "a", "a.txt"]);
        let repo = Repo::discover(dir).unwrap().unwrap();
        let head = repo.tree_of("HEAD").unwrap();
        assert_eq!(Some(repo.files_id().unwrap()), head, "{flag}");
        assert_eq!(repo.hidden_changes().unwrap(), []);
        std::fs::write(dir.join("a"), "22\n").unwrap();
        let edited = repo.files_id().unwrap();
        assert_ne!(Some(&edited), head.as_ref(), "{flag}");
        assert_eq!(repo.changed_files("HEAD").unwrap(), ["a"], "{flag}");
        std::fs::remove_file(dir.join("a")).unwrap();
        let gone = repo.files_id().unwrap();
        assert!(Some(&gone) != head.as_ref() && gone != edited, "{flag}");
        let hidden = repo.hidden_changes().unwrap();
        assert_eq!(hidden.len(), 1, "{flag}");
        assert_eq!(hidden[0].not_here, flag == "--skip-worktree");
    }
}

#[test]
fn not_committed_names_edited_staged_and_new_files() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("a b"), "1\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", "a"]);
    git(dir, &["config", "status.showUntrackedFiles", "no"]);
    let repo = Repo::discover(dir).unwrap().unwrap();
    assert!(repo.not_committed().unwrap().is_empty());
    std::fs::write(dir.join("a b"), "2\n").unwrap();
    std::fs::write(dir.join("n\u{fc}"), "x").unwrap();
    std::fs::write(dir.join("staged"), "x").unwrap();
    git(dir, &["add", "staged"]);
    let mut names = repo.not_committed().unwrap();
    names.sort();
    assert_eq!(names, ["a b", "n\u{fc}", "staged"]);
}

/// New files, edits and another commit, also when `.gitmodules` says to ignore the submodule.
#[test]
fn the_state_of_a_submodule_has_its_new_files() {
    let sub = init_repo();
    std::fs::write(sub.path().join(".gitignore"), "out\n").unwrap();
    git(sub.path(), &["add", "-A"]);
    git(sub.path(), &["commit", "-m", "ignore"]);
    let tmp = init_repo();
    let dir = tmp.path();
    let url = sub.path().to_string_lossy().replace('\\', "/");
    let allow = "protocol.file.allow=always";
    git(dir, &["-c", allow, "submodule", "add", "-q", &url, "sub"]);
    git(
        dir,
        &["config", "-f", ".gitmodules", "submodule.sub.ignore", "all"],
    );
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", "sub"]);
    let repo = Repo::discover(dir).unwrap().unwrap();
    let head = repo.tree_of("HEAD").unwrap().unwrap();
    let ask = || {
        (
            repo.submodule_state("sub").unwrap().unwrap(),
            repo.files_id().unwrap(),
        )
    };
    let clean = ask();
    assert_eq!(clean.1, head);
    assert!(!clean.0.contains('+'));
    std::fs::write(dir.join("sub/out"), "x").unwrap();
    assert_eq!(ask(), clean, "the submodule ignores it");
    std::fs::write(dir.join("sub/new"), "1").unwrap();
    let one = ask();
    std::fs::write(dir.join("sub/new"), "2").unwrap();
    let two = ask();
    assert!(one.0.starts_with(&format!("{}+", clean.0)), "{one:?}");
    assert!(one.0 != two.0 && one.1 != two.1 && one.1 != head);
    assert_eq!(repo.changed_files("HEAD").unwrap(), ["sub"]);
    git(&dir.join("sub"), &["add", "-A"]);
    git(&dir.join("sub"), &["commit", "-m", "new"]);
    let other = ask();
    assert!(!other.0.contains('+') && other.0 != clean.0);
    assert_ne!(other.1, head);
}

#[test]
fn a_large_new_file_counts_by_size_and_time_until_it_is_committed() {
    let tmp = init_repo();
    let dir = tmp.path();
    let repo = Repo::discover(dir).unwrap().unwrap();
    let file = std::fs::File::create(dir.join("data.bin")).unwrap();
    file.set_len(preci_core::git::LARGE_FILE + 1).unwrap();
    let one = repo.files_id().unwrap();
    assert!(one.contains('+'), "{one}");
    assert_eq!(repo.files_id().unwrap(), one);
    file.set_len(preci_core::git::LARGE_FILE + 2).unwrap();
    drop(file);
    assert_ne!(repo.files_id().unwrap(), one);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", "data"]);
    assert_eq!(
        Some(repo.files_id().unwrap()),
        repo.tree_of("HEAD").unwrap()
    );
}

/// `git add` refuses such a folder.
#[test]
fn a_repo_without_commits_inside_counts() {
    let tmp = init_repo();
    let dir = tmp.path();
    let repo = Repo::discover(dir).unwrap().unwrap();
    std::fs::create_dir(dir.join("in ner")).unwrap();
    git(&dir.join("in ner"), &["init", "-q"]);
    std::fs::write(dir.join("in ner/a"), "1").unwrap();
    let one = repo.files_id().unwrap();
    assert_eq!(repo.files_id().unwrap(), one);
    std::fs::write(dir.join("in ner/a"), "2").unwrap();
    assert_ne!(repo.files_id().unwrap(), one);
    assert_ne!(Some(one), repo.tree_of("HEAD").unwrap());
}

/// A branch that is there but can't be read is not a missing one.
#[test]
fn a_broken_default_branch_is_an_error() {
    let dir = init_repo();
    git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "x"]);
    let repo = Repo::discover(dir.path()).unwrap().unwrap();
    let place = dir.path().join(".git/refs/remotes/origin");
    std::fs::create_dir_all(&place).unwrap();
    // Names a commit that isn't here, then nothing at all.
    for text in ["12".repeat(20) + "\n", String::new()] {
        std::fs::write(place.join("main"), text).unwrap();
        let said = repo.default_branch().unwrap_err().to_string();
        assert!(said.contains("origin/main"), "{said}");
    }
    std::fs::remove_file(place.join("main")).unwrap();
    // Another branch, whose name only starts the same.
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/main/x", "HEAD"],
    );
    assert_eq!(repo.default_branch().unwrap(), Some("main".to_string()));
}

#[test]
fn a_repo_without_commits_has_no_head() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    let repo = Repo::discover(dir.path()).unwrap().unwrap();
    assert_eq!(repo.head_if_any().unwrap(), None);
    assert_eq!(repo.setting("preci.nothing").unwrap(), None);
    git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "x"]);
    assert_eq!(repo.head_if_any().unwrap(), Some(repo.head().unwrap()));
}

/// `origin/HEAD` names a branch that is there, and its commit is missing. `origin/main` is another
/// branch, so it is no answer.
#[test]
fn a_broken_branch_of_origin_head_is_no_reason_to_take_another() {
    let dir = init_repo();
    let p = dir.path();
    git(p, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(
        p,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    );
    let missing = "12".repeat(20) + "\n";
    std::fs::write(p.join(".git/refs/remotes/origin/trunk"), missing).unwrap();
    let repo = Repo::discover(p).unwrap().unwrap();
    let said = repo.default_branch().unwrap_err().to_string();
    assert!(said.contains("origin/trunk"), "{said}");
}

#[test]
fn a_damaged_branch_is_not_a_repo_without_commits() {
    let dir = init_repo();
    let repo = Repo::discover(dir.path()).unwrap().unwrap();
    std::fs::write(dir.path().join(".git/refs/heads/main"), "").unwrap();
    assert!(repo.head_if_any().is_err());
}

/// The file of an object that isn't packed.
fn object(dir: &Path, rev: &str) -> std::path::PathBuf {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", rev])
        .output()
        .unwrap();
    let id = String::from_utf8(out.stdout).unwrap();
    let (folder, file) = id.trim().split_at(2);
    dir.join(".git/objects").join(folder).join(file)
}

/// `origin/main` has a `.preci.yml`, and `HEAD` is one commit ahead.
fn repo_with_a_remote_branch() -> tempfile::TempDir {
    let dir = init_repo();
    let p = dir.path();
    std::fs::write(p.join(".preci.yml"), "version: 1\n").unwrap();
    git(p, &["add", "-A"]);
    git(p, &["commit", "-q", "-m", "config"]);
    git(p, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(p, &["rm", "-q", "--cached", ".preci.yml"]);
    git(p, &["commit", "-q", "-m", "gone again"]);
    dir
}

/// git says "exists on disk, but not in 'origin/main'" as well when it can't read the list of files.
#[test]
fn a_file_of_a_commit_is_missing_only_when_the_list_of_files_says_so() {
    let dir = repo_with_a_remote_branch();
    let p = dir.path();
    let repo = Repo::discover(p).unwrap().unwrap();
    let show = |rev| repo.show(rev, ".preci.yml");
    assert_eq!(
        show("origin/main").unwrap().as_deref(),
        Some("version: 1\n")
    );
    assert_eq!(show("HEAD").unwrap(), None);
    for rev in [
        "origin/main^{tree}",
        "origin/main:.preci.yml",
        "origin/main",
    ] {
        let file = object(p, rev);
        let held = preci_testkit::hold(&file);
        assert!(show("origin/main").is_err(), "{rev} is locked");
        drop(held);
        // git makes these read-only, and Windows then renames them all the same.
        std::fs::rename(&file, p.join("away")).unwrap();
        assert!(show("origin/main").is_err(), "{rev} is missing");
        std::fs::rename(p.join("away"), &file).unwrap();
    }
    assert!(show("origin/main").unwrap().is_some());
}

#[test]
fn a_locked_branch_is_not_a_missing_one() {
    let dir = repo_with_a_remote_branch();
    let p = dir.path();
    let repo = Repo::discover(p).unwrap().unwrap();
    assert_eq!(
        repo.default_branch().unwrap().as_deref(),
        Some("origin/main")
    );
    {
        let _held = preci_testkit::hold(&p.join(".git/refs/remotes/origin/main"));
        assert!(repo.default_branch().is_err());
    }
    {
        let _held = preci_testkit::hold(&p.join(".git/refs/heads/main"));
        assert!(repo.head_if_any().is_err());
    }
    git(p, &["pack-refs", "--all"]);
    let _held = preci_testkit::hold(&p.join(".git/packed-refs"));
    assert!(repo.default_branch().is_err());
    assert!(repo.head_if_any().is_err());
}

#[test]
fn a_repo_whose_head_is_locked_is_still_a_repo() {
    let dir = init_repo();
    let inner = dir.path().join("a/b");
    std::fs::create_dir_all(&inner).unwrap();
    let held = preci_testkit::hold(&dir.path().join(".git/HEAD"));
    assert!(Repo::discover(&inner).is_err());
    drop(held);
    assert!(Repo::discover(&inner).unwrap().is_some());
    // Neither of these has files to work with.
    assert!(Repo::discover(&dir.path().join(".git")).unwrap().is_none());
    let bare = tempfile::tempdir().unwrap();
    assert!(Repo::discover(bare.path()).unwrap().is_none());
    git(bare.path(), &["init", "-q", "--bare"]);
    assert!(Repo::discover(bare.path()).unwrap().is_none());
}

#[test]
fn what_can_t_be_read_is_read_once_more() {
    let mut left = 1;
    let mut read = || match left {
        0 => Ok("there"),
        _ => {
            left -= 1;
            Err("locked")
        }
    };
    assert_eq!(preci_core::retry::again(&mut read), Ok("there"));
    let mut asked = 0;
    let never = preci_core::retry::again(|| {
        asked += 1;
        Err::<(), _>("locked")
    });
    assert_eq!((never, asked), (Err("locked"), 2));
}

#[test]
fn an_object_of_another_kind_is_no_commit() {
    let dir = repo_with_a_remote_branch();
    let repo = Repo::discover(dir.path()).unwrap().unwrap();
    let file = "origin/main:.preci.yml";
    assert_eq!(repo.commit_of(file).unwrap(), None);
    assert_eq!(repo.tree_of(file).unwrap(), None);
    assert_eq!(repo.commit_of("origin/main^{tree}").unwrap(), None);
    assert_eq!(repo.commit_of("no-such-name").unwrap(), None);
    assert!(repo.tree_of("origin/main^{tree}").unwrap().is_some());
}

#[test]
fn an_error_says_a_thing_once() {
    let id = "69d6b56e173d650c2f2970f71cac3e1793bf778f";
    let linux = format!("error: unable to open {id}: denied\nfatal: loose object {id} is corrupt");
    let e = preci_core::git::GitError::Failed {
        args: "ls-tree".into(),
        code: 128,
        stderr: linux,
    };
    assert_eq!(
        e.in_short(),
        format!("`git ls-tree` failed (exit 128): error: unable to open {id}: denied")
    );
    let twice = "error: unable to open x\nerror: unable to open x\nfatal: bad object";
    let e = preci_core::git::GitError::Failed {
        args: "log".into(),
        code: 128,
        stderr: twice.into(),
    };
    assert_eq!(
        e.in_short(),
        "`git log` failed (exit 128): error: unable to open x; fatal: bad object"
    );
}

/// A check that runs `git add` fails while somebody else holds the lock of the index. git takes it
/// for a mere look when it wants to note that a file is as before.
#[test]
fn looking_never_writes_the_index() {
    let dir = init_repo();
    let inner = dir.path().join("inner");
    std::fs::create_dir(&inner).unwrap();
    git(&inner, &["init", "-q", "-b", "main"]);
    let repo = Repo::discover(dir.path()).unwrap().unwrap();
    for folder in [dir.path(), &inner] {
        let file = folder.join("seen.txt");
        std::fs::write(&file, "same\n").unwrap();
        git(folder, &["add", "seen.txt"]);
        git(folder, &["commit", "-q", "-m", "seen"]);
        // The same text at another time, so git reads the file again.
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let opened = std::fs::File::options().write(true).open(&file).unwrap();
        opened.set_modified(long_ago).unwrap();
        drop(opened);
        let index = folder.join(".git/index");
        let before = std::fs::read(&index).unwrap();
        repo.command().arg("status").output().unwrap();
        repo.submodule_edits("inner").unwrap();
        // The new time alone is no change.
        let changed = Repo::discover(folder).unwrap().unwrap().changed("HEAD");
        let changed = changed.unwrap().files;
        assert!(!changed.contains("seen.txt"), "{changed:?}");
        assert!(before == std::fs::read(&index).unwrap(), "{folder:?}");
    }
}

#[test]
fn a_line_is_followed_back_to_the_commit() {
    let tmp = init_repo();
    let dir = tmp.path();
    let lines = |all: &[&str]| all.join("\n") + "\n";
    std::fs::write(
        dir.join("a [1].txt"),
        lines(&["1", "2", "3", "4", "5", "6", "7"]),
    )
    .unwrap();
    std::fs::write(dir.join("same.txt"), "x\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "lines"]);
    // Two before, `2` edited, `4` gone, one more at the end. Not staged.
    let now = lines(&["a", "b", "1", "-- x", "3", "5", "6", "7", "8"]);
    std::fs::write(dir.join("a [1].txt"), now).unwrap();
    // The end of the last line and the kind of the line ends are no change.
    std::fs::write(dir.join("same.txt"), "x\r\n").unwrap();
    let repo = Repo::discover(dir).unwrap().unwrap();
    let files = ["a [1].txt", "same.txt"].map(String::from);
    let moved = repo.moved_lines("HEAD", &files.into()).unwrap();
    let lines: Vec<Line> = (1..=9).map(|l| moved["a [1].txt"].line(l)).collect();
    // `1` and `3` stand alone between two changes, and `5` and `7` have nothing above or below in
    // their part, so nothing shows that they are the old ones. `6` has both.
    let (w, u) = (Line::Written, Line::Unsure);
    let expected = [w, w, u, w, u, u, Line::Was(6), u, w];
    assert_eq!(lines, expected);
    assert_eq!(moved["same.txt"].line(1), Line::Was(1));
    std::fs::write(dir.join("same.txt"), "x\ry\n").unwrap();
    let moved = repo
        .moved_lines("HEAD", &["same.txt".to_string()].into())
        .unwrap();
    assert_eq!(moved["same.txt"], Moved::OtherLineEnds);
}

#[test]
fn a_file_under_a_new_name_is_found_when_nothing_in_it_changed() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(dir.join("b.txt"), "four\nfive\nsix\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "files"]);
    git(dir, &["mv", "a.txt", "c.txt"]);
    git(dir, &["mv", "b.txt", "d.txt"]);
    std::fs::write(dir.join("d.txt"), "four\nfive\nseven\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["config", "diff.renames", "false"]);
    let repo = Repo::discover(dir).unwrap().unwrap();
    let renamed = repo.renamed("HEAD").unwrap();
    let expected = [("c.txt".to_string(), "a.txt".to_string())];
    assert_eq!(renamed.into_iter().collect::<Vec<_>>(), expected);
}

/// git says the same about an object that isn't there and about one whose pack it can't open.
#[test]
fn a_repo_surely_lacks_an_object_only_when_every_pack_can_be_read() {
    let other = init_repo();
    git(
        other.path(),
        &["commit", "-q", "--allow-empty", "-m", "two"],
    );
    let id = Repo::discover(other.path()).unwrap().unwrap();
    let id = id.head().unwrap();
    let dir = init_repo();
    let repo = Repo::discover(dir.path()).unwrap().unwrap();
    assert!(repo.surely_lacks(&id).unwrap());
    assert!(!repo.surely_lacks(&repo.head().unwrap()).unwrap());

    // The other repo as a second place for objects.
    let objects = other.path().join(".git/objects");
    let borrowed = objects.to_str().unwrap().replace('\\', "/");
    let alternates = dir.path().join(".git/objects/info/alternates");
    std::fs::write(&alternates, format!("{borrowed}\n")).unwrap();
    {
        let _held = preci_testkit::hold(&objects.join(&id[..2]).join(&id[2..]));
        assert!(!repo.surely_lacks(&id).unwrap());
    }
    git(other.path(), &["repack", "-adq"]);
    assert!(!repo.surely_lacks(&id).unwrap());
    for end in ["idx", "pack"] {
        let files = std::fs::read_dir(objects.join("pack")).unwrap().flatten();
        let mut files = files.map(|file| file.path());
        let file = files.find(|file| file.extension().is_some_and(|e| e == end));
        let _held = preci_testkit::hold(&file.unwrap());
        assert!(!repo.surely_lacks(&id).unwrap(), "{end}");
    }
    assert!(repo.surely_lacks(&"1".repeat(40)).unwrap());
    std::fs::write(&alternates, format!("\"{borrowed}\"\n")).unwrap();
    assert!(!repo.surely_lacks(&"1".repeat(40)).unwrap());
    // git can't send what is in a folder that is gone.
    std::fs::write(&alternates, "/no/such/folder\n").unwrap();
    assert!(repo.surely_lacks(&id).unwrap());
}
