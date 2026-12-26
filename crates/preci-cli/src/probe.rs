//! A temporary `git worktree` at the base commit, used to ask "does this test fail on base too?".

use preci_core::proc::{Held, Input};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use preci_core::git::Repo;
#[cfg(windows)]
use preci_core::proc::command;
use preci_core::report::InputChanges;

use crate::verify::worktree::{as_committed, changes, check_out};
use crate::worktree_record;

/// A checkout of the base commit that is removed when this value is dropped, including when the
/// code using it fails or panics.
pub struct BaseWorktree {
    repo: Repo,
    dir: PathBuf,
    links: Vec<PathBuf>,
    commit: String,
    odd: BTreeMap<String, String>,
}

fn git(repo: &Repo) -> Command {
    let mut cmd = repo.command();
    cmd.env("LC_ALL", "C").env("LANG", "C");
    cmd
}

/// Whether `commit` has the file `path`, seen from the root of the repo.
pub fn has_file(repo: &Repo, commit: &str, path: &str) -> Result<bool> {
    let out = git(repo)
        .args(["ls-tree", "--full-tree", "--name-only", commit, "--"])
        .arg(path)
        .held_output(Input::Nothing)
        .context("could not start git")?;
    if !out.status.success() {
        bail!("git could not read {commit}");
    }
    Ok(!out.stdout.is_empty())
}

/// Whether git tracks the file `path` in the checkout, seen from the root of the repo.
pub fn is_tracked(repo: &Repo, path: &str) -> bool {
    let out = git(repo)
        .args(["--literal-pathspecs", "ls-files", "--error-unmatch", "--"])
        .arg(path)
        .held_output(Input::Nothing);
    out.is_ok_and(|o| o.status.success())
}

impl BaseWorktree {
    /// Check out `base` into `<tmp_root>/<name>`, exactly as it was committed: no hook runs and no
    /// setting hides a file. `node_modules` of the main checkout is linked in, since it is ignored
    /// by git and a test run needs it.
    pub fn create(repo: &Repo, tmp_root: &Path, name: &str, base: &str) -> Result<BaseWorktree> {
        std::fs::create_dir_all(tmp_root)
            .with_context(|| format!("could not create {}", tmp_root.display()))?;
        // By its real path: a tool that is started there answers with that one.
        let real = tmp_root.canonicalize().ok().map(|real| {
            let short = real
                .to_string_lossy()
                .strip_prefix(r"\\?\")
                .map(PathBuf::from);
            // A network path keeps its long form.
            short
                .filter(|short| !short.starts_with("UNC"))
                .unwrap_or(real)
        });
        let dir = real.as_deref().unwrap_or(tmp_root).join(name);
        let out = as_committed(git(repo))
            .args(["worktree", "add", "--detach", "--quiet"])
            .arg(&dir)
            .arg(base)
            .held_output(Input::Nothing)
            .context("could not start git")?;
        if !out.status.success() {
            bail!(
                "git could not check out the base commit: {}",
                preci_core::git::said(&String::from_utf8_lossy(&out.stderr))
            );
        }
        let mut wt = BaseWorktree {
            repo: repo.clone(),
            dir,
            links: Vec::new(),
            commit: base.to_string(),
            odd: BTreeMap::new(),
        };
        wt.odd = check_out(&wt.dir, base)?;
        let source = repo.root.join("node_modules");
        let link = wt.dir.join("node_modules");
        if source.is_dir() && !link.exists() && link_dir(&source, &link).is_ok() {
            wt.links.push(link);
        }
        Ok(wt)
    }

    pub fn root(&self) -> &Path {
        &self.dir
    }

    /// What is no longer as in the commit, submodules included.
    pub fn changes(&self) -> Result<InputChanges> {
        changes(&self.dir, &self.commit, &self.odd)
    }
}

impl Drop for BaseWorktree {
    fn drop(&mut self) {
        // On Windows a file the check (or a virus scanner) just had open cannot be deleted for
        // a moment, and a failed removal would leak the folder and its git registration. Try
        // again with a growing pause, for about a second and a half in all.
        // The links go first: removing the worktree must never follow one into the real
        // checkout, so while a link is still there nothing else is touched.
        let mut wait = std::time::Duration::from_millis(20);
        for attempt in 1..=REMOVE_ATTEMPTS {
            // Every link is tried, even when an earlier one stays.
            let stuck = self.links.iter().filter(|l| !unlink(l)).count();
            if stuck == 0 {
                // Not `git worktree remove`: on Windows it follows links to folders, such as those
                // that a check made, and empties them.
                let _ = std::fs::remove_dir_all(&self.dir);
            }
            if !self.dir.exists() || attempt == REMOVE_ATTEMPTS {
                break;
            }
            std::thread::sleep(wait);
            wait *= 2;
        }
        worktree_record::forget(&self.repo.common_dir, &self.dir);
    }
}

/// Remove a link to a folder, never what it points to. False when it is still there.
fn unlink(link: &Path) -> bool {
    if std::fs::remove_dir(link).is_err() {
        let _ = std::fs::remove_file(link);
    }
    std::fs::symlink_metadata(link).is_err()
}

/// Removal attempts when a base worktree is dropped: pauses of 20, 40, ... 1280 ms between them.
const REMOVE_ATTEMPTS: u32 = 7;

/// Remove `base-*` folders under `tmp_root` that a crashed run left behind (older than
/// `older_than`), and tell git to forget their worktrees.
pub fn sweep_stale(repo: &Repo, tmp_root: &Path, older_than: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(tmp_root) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.filter_map(Result::ok) {
        let stale = entry.file_name().to_string_lossy().starts_with("base-")
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age >= older_than);
        if stale {
            // A link to the real node_modules must go first, never be followed. A real folder
            // (the base commit may track one) is not a link and is safe to remove.
            let nm = entry.path().join("node_modules");
            let real_folder = std::fs::symlink_metadata(&nm).is_ok_and(|m| m.is_dir());
            if real_folder || unlink(&nm) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    worktree_record::forget_gone(&repo.common_dir, tmp_root);
}

#[cfg(unix)]
fn link_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Directory junctions need no privilege; symlinks on Windows do.
#[cfg(windows)]
fn link_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    // `mklink` rejects forward slashes, which git prints. Rebuild the paths with `\`.
    let native = |p: &Path| -> PathBuf { p.components().collect() };
    let out = command("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(native(link))
        .arg(native(target))
        .held_output(Input::Nothing)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("mklink failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    #[cfg(windows)]
    fn age_dir(dir: &Path, to: std::time::SystemTime) {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES, and FILE_FLAG_BACKUP_SEMANTICS to open a directory.
        let f = std::fs::OpenOptions::new()
            .access_mode(0x100)
            .custom_flags(0x0200_0000)
            .open(dir)
            .unwrap();
        f.set_modified(to).unwrap();
    }

    #[cfg(not(windows))]
    fn age_dir(dir: &Path, to: std::time::SystemTime) {
        std::fs::File::open(dir).unwrap().set_modified(to).unwrap();
    }

    fn repo() -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        run_git(dir.path(), &["add", "-A"]);
        run_git(dir.path(), &["commit", "-q", "-m", "one"]);
        let repo = Repo::discover(dir.path()).unwrap().unwrap();
        (dir, repo)
    }

    fn worktrees(repo: &Repo) -> usize {
        let out = git(repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count()
    }

    #[test]
    fn has_file_asks_the_commit_and_not_the_folder() {
        let (dir, repo) = repo();
        std::fs::write(dir.path().join("b.txt"), "b").unwrap();
        assert!(has_file(&repo, "HEAD", "a.txt").unwrap());
        assert!(!has_file(&repo, "HEAD", "b.txt").unwrap());
        assert!(has_file(&repo, "no-such-commit", "a.txt").is_err());
        assert!(is_tracked(&repo, "a.txt") && !is_tracked(&repo, "b.txt"));
        assert!(!is_tracked(&repo, "[a].txt"));
    }

    #[test]
    fn worktree_is_removed_on_drop() {
        let (_dir, repo) = repo();
        let tmp = repo.common_dir.join("preci").join("tmp");
        let wt = BaseWorktree::create(&repo, &tmp, "base-x", "HEAD").unwrap();
        assert!(wt.root().join("a.txt").is_file());
        assert_eq!(worktrees(&repo), 2);
        let root = wt.root().to_path_buf();
        drop(wt);
        assert!(!root.exists());
        assert_eq!(worktrees(&repo), 1);
    }

    /// A file in the worktree that a virus scanner (or the check's own just-exited child) still
    /// has open, without `FILE_SHARE_DELETE`, blocks deleting it for a moment. Removal must wait
    /// that out instead of leaking the worktree and its git registration.
    #[cfg(windows)]
    #[test]
    fn worktree_removal_outlasts_a_briefly_held_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_dir, repo) = repo();
        let tmp = repo.common_dir.join("preci").join("tmp");
        let wt = BaseWorktree::create(&repo, &tmp, "base-held", "HEAD").unwrap();
        let root = wt.root().to_path_buf();
        // FILE_SHARE_READ | FILE_SHARE_WRITE, deliberately without FILE_SHARE_DELETE.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(root.join("a.txt"))
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            drop(holder);
        });
        drop(wt);
        release.join().unwrap();
        assert!(!root.exists(), "the base worktree folder was leaked");
        assert_eq!(worktrees(&repo), 1, "git still lists the base worktree");
    }

    /// A handle on the link itself, without `FILE_SHARE_DELETE`, so it cannot be removed.
    #[cfg(windows)]
    fn hold_link(link: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT; share read and write only.
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .open(link)
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn nothing_is_removed_while_the_node_modules_link_remains() {
        let (dir, repo) = repo();
        std::fs::create_dir(dir.path().join("node_modules")).unwrap();
        std::fs::write(dir.path().join("node_modules/keep.txt"), "x").unwrap();
        let tmp = repo.common_dir.join("preci").join("tmp");

        // Held for good: the worktree stays, for the sweep of a later run.
        let wt = BaseWorktree::create(&repo, &tmp, "base-stuck", "HEAD").unwrap();
        let stuck = wt.root().to_path_buf();
        let holder = hold_link(&stuck.join("node_modules"));
        drop(wt);
        assert!(stuck.join("a.txt").is_file(), "removed around a live link");
        sweep_stale(&repo, &tmp, std::time::Duration::ZERO);
        assert!(stuck.join("a.txt").is_file(), "swept around a live link");
        drop(holder);
        sweep_stale(&repo, &tmp, std::time::Duration::ZERO);
        assert!(!stuck.exists());

        // Held for a moment: the removal waits for it.
        let wt = BaseWorktree::create(&repo, &tmp, "base-brief", "HEAD").unwrap();
        let brief = wt.root().to_path_buf();
        let holder = hold_link(&brief.join("node_modules"));
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(holder);
        });
        drop(wt);
        release.join().unwrap();
        assert!(!brief.exists(), "the base worktree folder was leaked");
        assert_eq!(worktrees(&repo), 1);
        assert!(dir.path().join("node_modules/keep.txt").is_file());
    }

    /// A check on the base commit can make links of its own.
    #[test]
    fn a_link_that_a_check_made_is_not_followed() {
        let (_dir, repo) = repo();
        let store = tempfile::tempdir().unwrap();
        std::fs::write(store.path().join("keep.txt"), "x").unwrap();
        let tmp = repo.common_dir.join("preci").join("tmp");
        let wt = BaseWorktree::create(&repo, &tmp, "base-link", "HEAD").unwrap();
        let root = wt.root().to_path_buf();
        link_dir(store.path(), &root.join("linked")).unwrap();
        drop(wt);
        assert!(!root.exists());
        assert!(store.path().join("keep.txt").is_file());
        assert_eq!(worktrees(&repo), 1);
    }

    #[test]
    fn worktree_is_removed_when_the_caller_panics() {
        let (_dir, repo) = repo();
        let tmp = repo.common_dir.join("preci").join("tmp");
        let result = std::panic::catch_unwind(|| {
            let _wt = BaseWorktree::create(&repo, &tmp, "base-y", "HEAD").unwrap();
            panic!("boom");
        });
        assert!(result.is_err());
        assert!(!tmp.join("base-y").exists());
        assert_eq!(worktrees(&repo), 1);
    }

    #[test]
    fn stale_base_folders_are_swept_and_pruned() {
        let (_dir, repo) = repo();
        let tmp = repo.common_dir.join("preci").join("tmp");
        // A crashed run: the folder is gone from view of git's registry only after the sweep.
        let old = BaseWorktree::create(&repo, &tmp, "base-old", "HEAD").unwrap();
        let old_dir = old.root().to_path_buf();
        std::mem::forget(old);
        let fresh = BaseWorktree::create(&repo, &tmp, "base-fresh", "HEAD").unwrap();
        let aged = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
        age_dir(&old_dir, aged);
        if std::fs::metadata(&old_dir).unwrap().modified().unwrap() > aged {
            // This platform will not let us age a folder; nothing to assert.
            return;
        }
        sweep_stale(&repo, &tmp, std::time::Duration::from_secs(60 * 60));
        assert!(!old_dir.exists());
        assert!(fresh.root().exists(), "a recent folder must be kept");
        assert_eq!(worktrees(&repo), 2, "the stale worktree is pruned");
    }

    #[test]
    fn a_missing_base_is_an_error_not_a_leftover() {
        let (_dir, repo) = repo();
        let tmp = repo.common_dir.join("preci").join("tmp");
        let err = BaseWorktree::create(&repo, &tmp, "base-z", "no-such-ref").err();
        assert!(err.is_some());
        assert_eq!(worktrees(&repo), 1);
    }

    #[test]
    fn node_modules_is_linked_and_never_deleted_with_the_worktree() {
        let (dir, repo) = repo();
        std::fs::create_dir(dir.path().join("node_modules")).unwrap();
        std::fs::write(dir.path().join("node_modules/keep.txt"), "x").unwrap();
        let tmp = repo.common_dir.join("preci").join("tmp");
        let wt = BaseWorktree::create(&repo, &tmp, "base-n", "HEAD").unwrap();
        assert!(wt.root().join("node_modules/keep.txt").is_file());
        drop(wt);
        assert!(dir.path().join("node_modules/keep.txt").is_file());
    }
}
