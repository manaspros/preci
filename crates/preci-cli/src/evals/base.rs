//! The checkout that the base's trials run in.
//!
//! It is in the user's cache folder, not under `.git`: some tools skip every path with a `.git`
//! folder in it, and finding nothing to do can look like a pass.

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use preci_core::git::Repo;

use crate::probe::{BaseWorktree, sweep_stale};
use crate::verify::worktree::folder_of;

/// Checkouts older than this were left by a run that was killed.
const STALE: Duration = Duration::from_secs(24 * 60 * 60);
const REMOVE_ATTEMPTS: u32 = 7;

/// Removed when dropped.
pub(super) struct BaseTree(BaseWorktree);

impl BaseTree {
    /// Check `commit` out. `node_modules` of the main checkout is linked in unless the check has a
    /// `setup`: that installs its own, and `npm ci` would empty the real folder through the link.
    pub fn create(
        repo: &Repo,
        trees: Option<&Path>,
        commit: &str,
        has_setup: bool,
    ) -> Result<BaseTree> {
        let home = match trees {
            Some(dir) => std::path::absolute(dir)?,
            None => folder_of(repo)?,
        };
        sweep_stale(repo, &home, STALE);
        let tree = BaseTree(BaseWorktree::create(repo, &home, &name()?, commit)?);
        let modules = tree.root().join("node_modules");
        if has_setup && is_link(&modules) && !unlink(&modules) {
            bail!("could not remove the link {}", modules.display());
        }
        Ok(tree)
    }

    pub fn root(&self) -> &Path {
        self.0.root()
    }

    /// The files that are no longer as in the commit, submodules included. Empty when all are.
    pub fn changed(&self) -> Result<Vec<String>> {
        let changes = self.0.changes()?;
        let moved = changes.head.map(|_| "another commit".to_string());
        Ok(moved.into_iter().chain(changes.tracked).collect())
    }

    /// Show that this checkout is in use: others are cleaned up by the age of the folder.
    pub fn touch(&self) {
        let file = self.root().join(".preci-in-use");
        let _ = std::fs::write(&file, "");
        let _ = std::fs::remove_file(&file);
    }
}

impl Drop for BaseTree {
    fn drop(&mut self) {
        // `BaseWorktree` keeps a checkout as long as its `node_modules` is there, taking it for
        // the link. After a `setup` it is a real folder, so the checkout goes here.
        let modules = self.root().join("node_modules");
        if !is_link(&modules) || unlink(&modules) {
            remove_tree(self.root());
        }
    }
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink())
}

/// Remove a link to a folder, never what it points to.
fn unlink(link: &Path) -> bool {
    if std::fs::remove_dir(link).is_err() {
        let _ = std::fs::remove_file(link);
    }
    std::fs::symlink_metadata(link).is_err()
}

/// Remove a folder without following links. On Windows a file that was just in use can't be
/// deleted for a moment, so this tries for about a second.
pub(super) fn remove_tree(dir: &Path) -> bool {
    let mut wait = Duration::from_millis(20);
    for attempt in 1..=REMOVE_ATTEMPTS {
        let _ = std::fs::remove_dir_all(dir);
        if !dir.exists() {
            return true;
        }
        if attempt < REMOVE_ATTEMPTS {
            std::thread::sleep(wait);
            wait *= 2;
        }
    }
    false
}

/// `base-` is how [`sweep_stale`] and `preci verify` know these from other checkouts.
fn name() -> Result<String> {
    let mut random = [0; 4];
    getrandom::fill(&mut random).map_err(|e| anyhow!("no random numbers: {e}"))?;
    Ok(format!("base-{}", hex::encode(random)))
}
