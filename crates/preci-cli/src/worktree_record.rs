//! Making git forget the worktrees that preci made, and no others.
//!
//! `git worktree prune` is not for this: it drops the record of every worktree whose folder can't
//! be seen right now. One on a drive that is not connected, or made in WSL, loses its index and
//! the name of its commits that way.

use std::path::{Path, PathBuf};

/// Forget the worktree in `folder`, which was removed. While its `.git` file is still there,
/// nothing happens.
pub(crate) fn forget(common_dir: &Path, folder: &Path) {
    if folder.join(".git").exists() {
        return;
    }
    let Some(folder) = placed(folder) else {
        return;
    };
    for (record, of) in records(common_dir) {
        if of == folder {
            let _ = std::fs::remove_dir_all(record);
        }
    }
}

/// Forget the worktrees directly in `home`, a folder of preci's own, that are gone.
pub(crate) fn forget_gone(common_dir: &Path, home: &Path) {
    let Ok(home) = home.canonicalize() else {
        return;
    };
    for (record, of) in records(common_dir) {
        // git locks the record of a worktree that it is just making.
        if of.parent() == Some(&home)
            && !of.join(".git").exists()
            && !record.join("locked").exists()
        {
            let _ = std::fs::remove_dir_all(record);
        }
    }
}

/// git's records of linked worktrees, each with the folder it is for.
fn records(common_dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let entries = std::fs::read_dir(common_dir.join("worktrees"));
    entries
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let record = entry.path();
            let text = std::fs::read_to_string(record.join("gitdir")).ok()?;
            // `<folder>/.git`. With `worktree.useRelativePaths` it starts from the record.
            let folder = record.join(text.trim_end_matches(['\r', '\n']));
            Some((record, placed(folder.parent()?)?))
        })
        .collect()
}

/// `folder` in one spelling, also when it is gone. `None` when the folder it is in is gone too.
fn placed(folder: &Path) -> Option<PathBuf> {
    Some(
        folder
            .parent()?
            .canonicalize()
            .ok()?
            .join(folder.file_name()?),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_core::git::Repo;
    use preci_core::proc::command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = command("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo_with(worktrees: &[&Path]) -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
        for worktree in worktrees {
            let path = worktree.to_string_lossy();
            git(dir.path(), &["worktree", "add", "-q", "--detach", &path]);
        }
        let repo = Repo::discover(dir.path()).unwrap().unwrap();
        (dir, repo)
    }

    fn count(repo: &Repo) -> usize {
        records(&repo.common_dir).len()
    }

    #[test]
    fn only_the_named_worktree_is_forgotten() {
        let home = tempfile::tempdir().unwrap();
        let (ours, theirs) = (home.path().join("ours"), home.path().join("theirs"));
        let (_dir, repo) = repo_with(&[&ours, &theirs]);
        forget(&repo.common_dir, &ours);
        assert_eq!(count(&repo), 2, "it is still there");
        std::fs::remove_dir_all(&ours).unwrap();
        std::fs::remove_dir_all(&theirs).unwrap();
        forget(&repo.common_dir, &ours);
        assert_eq!(count(&repo), 1);
        assert!(records(&repo.common_dir)[0].1.ends_with("theirs"));
    }

    #[test]
    fn worktrees_outside_our_folder_are_kept() {
        let (home, away) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (gone, kept) = (home.path().join("gone"), home.path().join("kept"));
        let (mine, making) = (away.path().join("mine"), home.path().join("making"));
        // One of the user's in a folder below ours, too.
        let deeper = home.path().join("deeper/mine");
        let (_dir, repo) = repo_with(&[&gone, &kept, &mine, &making, &deeper]);
        for folder in [&gone, &mine, &making, &deeper] {
            std::fs::remove_dir_all(folder).unwrap();
        }
        std::fs::write(repo.common_dir.join("worktrees/making/locked"), "").unwrap();
        forget_gone(&repo.common_dir, home.path());
        assert_eq!(count(&repo), 4);
        assert!(!repo.common_dir.join("worktrees/gone").exists());
    }

    #[test]
    fn a_record_with_a_relative_path_is_understood() {
        let (_dir, repo) = repo_with(&[]);
        let ours = repo.root.join("ours");
        git(&repo.root, &["worktree", "add", "-q", "--detach", "ours"]);
        std::fs::remove_dir_all(&ours).unwrap();
        let record = repo.common_dir.join("worktrees/ours");
        std::fs::write(record.join("gitdir"), "../../../ours/.git\n").unwrap();
        forget(&repo.common_dir, &ours);
        assert!(!record.exists());
    }
}
