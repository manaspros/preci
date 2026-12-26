//! Input-hash pass cache and affected-only selection.
//!
//! A check's *input hash* covers what git knows and what the config says: the tracked files the
//! check watches (by mode and blob id), the uncommitted edits to them (by content hash), the check
//! definition, the values of the environment variables it declares, and the version of preci. Only
//! passes are cached, so a hit means "this input already passed".
//!
//! It does not cover ignored files, installed tools, or anything outside of the repo.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use preci_core::config::CheckDef;
use preci_core::git::{Changed, Repo, Tracked, TreeEntry};
use preci_core::hash::canonical_hash;
use preci_core::paths::PreciPaths;
use preci_core::report::InputChanges;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Compiles `paths`; `None` means "no filter, every file counts".
fn path_filter(check: &CheckDef) -> Result<Option<GlobSet>> {
    if check.paths.is_empty() {
        return Ok(None);
    }
    let mut b = GlobSetBuilder::new();
    for p in &check.paths {
        b.add(Glob::new(p).with_context(|| {
            format!("`paths` entry `{p}` is not a valid glob. Fix it in .preci.yml, then run `preci doctor`.")
        })?);
    }
    Ok(Some(b.build()?))
}

fn matches(filter: &Option<GlobSet>, path: &str) -> bool {
    filter.as_ref().is_none_or(|f| f.is_match(path))
}

/// How git writes the mode of a submodule.
const SUBMODULE: &str = "160000";

/// The files of a working tree at one moment, by mode and content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    head: String,
    /// Mode and blob id of the files in `head`, and the commits its submodules are pinned to.
    blobs: BTreeMap<String, String>,
    /// Mode and content hash of the staged, unstaged and untracked changes relative to `head`.
    dirty: BTreeMap<String, String>,
    /// What a check can see although git calls it no change: the files git was told not to look at,
    /// new files in a submodule, and a submodule that is not checked out. Part of the hash, but not
    /// of [`Snapshot::changes_to`], because a build can leave files in a submodule.
    unlisted: BTreeMap<String, String>,
}

fn ids(entries: Vec<TreeEntry>) -> BTreeMap<String, String> {
    entries
        .into_iter()
        .map(|e| (e.path, format!("{} {}", e.mode, e.id)))
        .collect()
}

#[cfg(unix)]
fn may_run(about: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    about.is_file() && about.permissions().mode() & 0o111 != 0
}

/// Windows has no such right: only the index knows it.
#[cfg(not(unix))]
fn may_run(_: &fs::Metadata) -> bool {
    false
}

/// The mode, the right to run on the disk, and the content of the file at `path`. `staged`: its
/// mode in the index, if it is there.
fn state_of(repo: &Repo, path: &str, staged: Option<&str>) -> String {
    let full = repo.root.join(path);
    let id = match repo.content_id(path) {
        Ok(Some(id)) => id,
        // Deleted: a stable marker that differs from any content hash.
        Ok(None) => return "absent".to_string(),
        // Such as a database that a program keeps open. What can be known about it.
        Err(_) => match fs::symlink_metadata(&full) {
            Ok(about) => format!("unreadable {} {:?}", about.len(), about.modified().ok()),
            Err(_) => "unreadable".to_string(),
        },
    };
    let about = fs::symlink_metadata(&full).ok();
    let runs = about.as_ref().is_some_and(may_run);
    // For a new file, the one that `git add` would give it: to stage it is no change.
    let mode = staged.unwrap_or(match &about {
        Some(about) if about.is_symlink() => "120000",
        _ if runs => "100755",
        _ => "100644",
    });
    format!("{mode}{} {id}", if runs { "+x" } else { "" })
}

fn is_repo(root: &Path) -> bool {
    root.join(".git").exists()
}

impl Snapshot {
    pub fn take(repo: &Repo) -> Result<Snapshot> {
        let head = repo.head()?;
        let entries = repo.tree_entries(&head)?;
        let submodules: BTreeSet<String> = entries
            .iter()
            .filter(|e| e.submodule)
            .map(|e| e.path.clone())
            .collect();
        let blobs = ids(entries);
        let index: BTreeMap<String, Tracked> = repo
            .tracked()?
            .into_iter()
            .map(|t| (t.path.clone(), t))
            .collect();
        let staged = |path: &str| index.get(path).map(|t| t.mode.as_str());
        let mut dirty = BTreeMap::new();
        let mut unlisted = BTreeMap::new();
        for path in repo.changed_files("HEAD")? {
            if !submodules.contains(&path) {
                let state = state_of(repo, &path, staged(&path));
                dirty.insert(path, state);
                continue;
            }
            let state = match repo.submodule_edits(&path)? {
                Some(state) => format!("{SUBMODULE} {state}"),
                None => "absent".to_string(),
            };
            let root = repo.root.join(&path);
            if is_repo(&root) {
                // One without a commit has nothing that could be read here.
                let inside = Snapshot::take(&repo.linked_worktree(root));
                let inside = inside.map_or_else(|_| "empty".to_string(), |s| s.whole());
                unlisted.insert(path.clone(), inside);
            }
            // git also lists one that only has new files in it, such as build output.
            if blobs.get(&path) != Some(&state) {
                dirty.insert(path, state);
            }
        }
        for path in &submodules {
            if !is_repo(&repo.root.join(path)) {
                unlisted.insert(path.clone(), "absent".to_string());
            }
        }
        for file in index.values().filter(|t| t.hidden) {
            let state = state_of(repo, &file.path, Some(&file.mode));
            unlisted.insert(file.path.clone(), format!("hidden {state}"));
        }
        Ok(Snapshot {
            head,
            blobs,
            dirty,
            unlisted,
        })
    }

    /// The hash of all of it.
    fn whole(&self) -> String {
        canonical_hash(&serde_json::json!([self.blobs, self.dirty, self.unlisted]))
    }

    /// The files of `commit`, as a clean checkout of it has them.
    pub fn of_commit(repo: &Repo, commit: &str) -> Result<Snapshot> {
        Ok(Snapshot {
            head: commit.to_string(),
            blobs: ids(repo.tree_entries(commit)?),
            dirty: BTreeMap::new(),
            unlisted: BTreeMap::new(),
        })
    }

    /// True when the working tree is exactly the commit.
    pub fn is_clean(&self) -> bool {
        self.dirty.is_empty()
    }

    /// Whether a file of the commit is not as it has it, also when git was told not to look at it.
    /// `apart` are files that don't count. `ask`: whether git may be asked about line ends. Without
    /// that the answer is `None` when it may be only those that differ.
    pub fn is_edited(
        &self,
        repo: &Repo,
        apart: impl Fn(&str) -> bool,
        ask: bool,
    ) -> Result<Option<bool>> {
        let counts = |path: &&String| self.blobs.contains_key(*path) && !apart(path);
        let edited: Vec<(&String, &String)> =
            self.dirty.iter().filter(|(path, _)| counts(path)).collect();
        // Without a sparse checkout a person marked the file, and then deleted it.
        let gone = |(path, state): &(&String, &String)| {
            *state == "hidden absent" && !self.dirty.contains_key(*path)
        };
        if self.unlisted.iter().any(|file| gone(&file))
            && repo.setting("core.sparseCheckout")?.as_deref() != Some("true")
        {
            return Ok(Some(true));
        }
        if edited.is_empty() {
            return Ok(Some(false));
        }
        // git also names a file whose line ends it would write in another way, and nobody can commit
        // that away. Only the bytes tell, and only for a file that is one here and in the commit.
        let id_of = |(path, state): &(&String, &String)| {
            let is_file = state.starts_with("100") && !state.contains(" unreadable");
            let id = self
                .blobs
                .get(*path)?
                .strip_prefix("100")?
                .split_once(' ')?;
            is_file.then_some(id.1)
        };
        let Some(ids) = edited.iter().map(id_of).collect::<Option<Vec<&str>>>() else {
            return Ok(Some(true));
        };
        if !ask {
            return Ok(None);
        }
        let paths: Vec<&str> = edited.iter().map(|(path, _)| path.as_str()).collect();
        Ok(Some(repo.blob_ids(&paths)? != ids))
    }

    /// Whether there are files that the commit doesn't have, also staged ones. `apart`: see
    /// [`Snapshot::is_edited`].
    pub fn has_new_files(&self, apart: impl Fn(&str) -> bool) -> bool {
        let is_new = |path: &String| !self.blobs.contains_key(path) && !apart(path);
        self.dirty.keys().any(is_new)
    }

    /// See [`input_hash`].
    pub fn input_hash(&self, check: &CheckDef, env: &BTreeMap<String, String>) -> Result<String> {
        self.hash_for(check, env, env!("CARGO_PKG_VERSION"))
    }

    /// `version`: that of preci. Another one can read the same output differently.
    fn hash_for(
        &self,
        check: &CheckDef,
        env: &BTreeMap<String, String>,
        version: &str,
    ) -> Result<String> {
        let filter = path_filter(check)?;
        // git names a submodule and not the files in it, so a glob for those would not match.
        let is_submodule = |path: &String| {
            let in_head = self.blobs.get(path).or_else(|| self.dirty.get(path));
            in_head.is_some_and(|state| state.starts_with(SUBMODULE))
        };
        // It decides which bytes a checkout writes for every file.
        let is_attributes = |path: &str| path.rsplit('/').next() == Some(".gitattributes");
        let watched = |files: &BTreeMap<String, String>| -> Vec<(String, String)> {
            files
                .iter()
                .filter(|(p, _)| matches(&filter, p) || is_attributes(p) || is_submodule(p))
                .map(|(p, id)| (p.clone(), id.clone()))
                .collect()
        };
        let declared_env: BTreeMap<&String, Option<&String>> =
            check.env.keys().map(|k| (k, env.get(k))).collect();
        Ok(canonical_hash(&serde_json::json!({
            "blobs": watched(&self.blobs),
            "dirty": watched(&self.dirty),
            "unlisted": watched(&self.unlisted),
            "check": canonical_hash(check),
            "env": declared_env,
            // Linux in WSL can work in the same folder as Windows.
            "preci": [version, std::env::consts::OS, std::env::consts::ARCH],
        })))
    }

    /// What is different in `later`. Contents are compared, so a file that was rewritten with
    /// the same bytes has not changed.
    pub fn changes_to(&self, later: &Snapshot) -> InputChanges {
        let mut changes = InputChanges::default();
        if self.head != later.head {
            changes.head = Some(later.head.clone());
            return changes;
        }
        let id = |s: &Snapshot, p: &String| s.dirty.get(p).or_else(|| s.blobs.get(p)).cloned();
        let mut paths: Vec<&String> = self.dirty.keys().chain(later.dirty.keys()).collect();
        paths.sort();
        paths.dedup();
        for path in paths {
            if id(self, path) == id(later, path) {
                continue;
            }
            if self.blobs.contains_key(path) {
                changes.tracked.push(path.clone());
            } else {
                changes.untracked.push(path.clone());
            }
        }
        changes
    }
}

/// The hash of what `check` reads: tracked modes and blob ids at `HEAD` and the content of dirty
/// files (both limited to `paths` when set), the canonical check definition, and the values
/// the caller's `env` gives for the variables the check declares.
///
/// The result is the same in every worktree of a repo that has the same files.
pub fn input_hash(repo: &Repo, check: &CheckDef, env: &BTreeMap<String, String>) -> Result<String> {
    Snapshot::take(repo)?.input_hash(check, env)
}

/// True when `check` should run for this change: it has no `paths`, or a changed file matches.
/// An invalid glob counts as affected, so a broken filter never hides a check. A submodule or a
/// link matches each glob that can match a file under it, because git doesn't say which of them
/// changed.
pub fn affected(check: &CheckDef, changed: &Changed) -> bool {
    match path_filter(check) {
        Ok(None) | Err(_) => true,
        Ok(filter) => {
            changed.files.iter().any(|p| matches(&filter, p))
                || changed
                    .folders
                    .iter()
                    .any(|dir| check.paths.iter().any(|glob| can_match_in(glob, dir)))
        }
    }
}

/// Whether `glob` can match a file in the folder `dir`. Only what stands before its first special
/// character is compared, because `*` also matches a `/` here. So it can say yes too often.
fn can_match_in(glob: &str, dir: &str) -> bool {
    let dir = format!("{}/", dir.trim_end_matches('/'));
    match glob.find(['*', '?', '[', '{', '\\']) {
        Some(at) => dir.starts_with(&glob[..at]) || glob[..at].starts_with(&dir),
        None => glob.starts_with(&dir),
    }
}

/// What a pass said about its tests, so that the next run, which only looks the pass up, can still
/// tell that some are gone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counted {
    /// `None`: nobody could count them.
    pub tests: Option<u32>,
    /// Why the report that a config names was not read.
    pub uncounted: Option<String>,
    /// That report, from the repo's root, when the check did not write it.
    pub unwritten: Option<String>,
}

/// Remembers which `(check, input hash)` pairs passed. Lives under `PreciPaths.cache`, which is
/// inside the git common dir, so every worktree shares it.
#[derive(Debug, Clone)]
pub struct PassCache {
    dir: PathBuf,
}

impl PassCache {
    pub fn open(paths: &PreciPaths) -> Self {
        PassCache {
            dir: paths.cache.join("pass"),
        }
    }

    /// One file per pair. The check name is hashed so any name is a safe file name.
    fn entry(&self, check: &str, hash: &str) -> Option<PathBuf> {
        // `hash` comes from `input_hash` (hex); refuse anything that could escape the dir.
        if hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        let name = hex::encode(Sha256::digest(check.as_bytes()));
        Some(self.dir.join(format!("{}-{hash}", &name[..16])))
    }

    /// Did `check` already pass with exactly this input hash?
    pub fn hit(&self, check: &str, hash: &str) -> bool {
        self.entry(check, hash).is_some_and(|p| p.is_file())
    }

    /// What that pass said about its tests. `None` for one that preci 0.1.0 saved, which nobody can
    /// ask any more.
    pub fn counted(&self, check: &str, hash: &str) -> Option<Counted> {
        let text = fs::read(self.entry(check, hash)?).ok()?;
        serde_json::from_slice(&text).ok()
    }

    /// Record a pass. This is the only way to write the cache, so failures are never stored.
    /// Best effort: a cache that cannot be written only costs a re-run.
    pub fn record_pass(&self, check: &str, hash: &str, counted: &Counted) {
        let Some(path) = self.entry(check, hash) else {
            return;
        };
        if self.counted(check, hash).is_some() {
            return;
        }
        let _ = serde_json::to_vec(counted).map(|text| preci_core::atomic::write(&path, text));
    }

    /// `check` is about to run, so an earlier pass counts no more: what changed since can be
    /// something the hash doesn't have, such as an ignored file. Before the check and not after it,
    /// so that a run that is stopped leaves no old pass either.
    pub fn forget(&self, check: &str, hash: &str) {
        if let Some(path) = self.entry(check, hash) {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pass_of_another_version_of_preci_does_not_count() {
        let files = Snapshot {
            head: String::new(),
            blobs: BTreeMap::new(),
            dirty: BTreeMap::new(),
            unlisted: BTreeMap::new(),
        };
        let config = "version: 1\nchecks:\n  t:\n    run: [echo]\n";
        let check = &preci_core::config::parse_config(config).unwrap().checks["t"];
        let hash = |version| files.hash_for(check, &BTreeMap::new(), version).unwrap();
        assert_eq!(hash("1.0.0"), hash("1.0.0"));
        assert_ne!(hash("1.0.0"), hash("1.0.1"));
    }
}
