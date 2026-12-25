//! The state of the work before a fix, so that `preci fix --undo` can put it back exactly: the bytes
//! of every file that git doesn't ignore, and git's index with what was staged.
//!
//! It lies under `<git-common-dir>/preci/fix/<key of the worktree>/`: `state.json` says what is
//! where, and `pack-*` files hold the bytes, one after the other. Bytes are written before
//! the `state.json` that names them, and that file is replaced in one step. So whenever preci or the
//! computer stops, the files there describe a state that can still be undone.
//!
//! An undo is a swap. It first saves what it is about to replace, so a second undo brings that back.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use globset::{Glob, GlobSetBuilder};
use preci_core::git::Repo;
use preci_core::lock::LockFile;
use preci_core::paths::{PreciPaths, shown};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const VERSION: u32 = 1;

/// The folder of all worktrees of this repo.
pub(crate) fn home(repo: &Repo) -> PathBuf {
    PreciPaths::for_repo(repo).state.join("fix")
}

/// Tells the worktrees of a repo apart, without saying where they are.
pub(crate) fn key(root: &Path) -> String {
    hex::encode(Sha256::digest(root.to_string_lossy().as_bytes()))[..16].to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    /// A fix is going, or was going when preci stopped. `back` has every file.
    Running,
    /// `back` has what an undo brings back, `now` what should be there until then.
    Done,
    /// An undo is putting `back` in place. `now` has the bytes of what it replaces.
    Undoing,
}

/// One path in the working tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Entry {
    Absent,
    File {
        hash: String,
        len: u64,
        /// Where its bytes start in the pack.
        at: u64,
        /// Permission bits on Unix, else 0.
        mode: u32,
    },
    Link {
        to: String,
    },
}

impl Entry {
    fn same(&self, other: &Entry) -> bool {
        match (self, other) {
            (
                Entry::File { hash, mode, .. },
                Entry::File {
                    hash: h, mode: m, ..
                },
            ) => hash == h && mode == m,
            _ => self == other,
        }
    }
}

/// git's index of one repo: the root (`""`) or a repo inside it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Index {
    file: PathBuf,
    at: u64,
    len: u64,
    /// Of what is staged. The bytes of the file also change when git only refreshes its times.
    hash: String,
    /// Of the bytes.
    sum: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Side {
    pack: Option<String>,
    files: BTreeMap<String, Entry>,
    indexes: BTreeMap<String, Index>,
}

impl Side {
    fn entry(&self, path: &str) -> &Entry {
        self.files.get(path).unwrap_or(&Entry::Absent)
    }

    fn staged(&self, repo: &str) -> Option<&str> {
        self.indexes.get(repo).map(|i| i.hash.as_str())
    }
}

/// Where `HEAD` is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Head {
    pub commit: String,
    pub branch: Option<String>,
}

impl Head {
    pub fn of(repo: &Repo) -> Result<Head> {
        Ok(Head {
            commit: repo.head()?,
            branch: repo.current_branch().ok().flatten(),
        })
    }

    fn show(&self) -> String {
        let short = &self.commit[..self.commit.len().min(7)];
        match &self.branch {
            Some(branch) => format!("`{branch}` at {short}"),
            None => short.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Saved {
    version: u32,
    pub phase: Phase,
    /// The checks whose fixes ran.
    pub checks: Vec<String>,
    pub head: Head,
    back: Side,
    now: Side,
    /// Paths that git ignored before the fix. One that shows up later isn't new.
    ignored: Vec<String>,
    /// Folders that were there before the fix. An undo leaves them alone.
    folders: BTreeSet<String>,
    /// The same for `now`: those that were there when an undo began.
    folders_now: BTreeSet<String>,
    /// The fix before this one, until this one has changed something.
    previous: Option<Box<Saved>>,
    /// Files that changed during the fix, but that somebody else may have written.
    pub outside: Vec<String>,
    /// The last undo took the fix out, and the next one brings it back.
    undone: bool,
    /// What an undo with `--force` replaced although it may be somebody's work. No other fix starts
    /// until it is back or given up.
    pub taken: Vec<String>,
    /// The folder with copies of what the last undo took out.
    copies: Option<String>,
    /// The `paths` of the checks. Empty when one of them has none: then every file is theirs.
    #[serde(default)]
    globs: Vec<String>,
    /// What was staged or unstaged during the fix, but outside `globs`.
    #[serde(default)]
    outside_staged: Vec<String>,
    /// What this fix and the ones before it repaired, until a commit has it.
    #[serde(default)]
    repaired: Repaired,
    /// What `repaired` is after the next undo.
    #[serde(default)]
    repaired_then: Repaired,
    /// The runs that there were before the fix. `None` in a state saved before this field existed.
    #[serde(default)]
    runs_before: Option<Vec<String>>,
    /// Runs about files that an undo has replaced since, so they say nothing about those of now.
    #[serde(default)]
    stale: Vec<String>,
    /// What `stale` was before the fix.
    #[serde(default)]
    stale_before: Vec<String>,
    /// [`Repo::files_id`] before the fix, and after it when nobody else changed a file meanwhile.
    #[serde(default)]
    files_before: Option<String>,
    #[serde(default)]
    files_after: Option<String>,
}

type Repaired = BTreeMap<String, Mended>;

/// A file as a fix left it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Mended {
    /// See [`Blobs`]. `None` when the fix deleted the file.
    is: Option<String>,
    /// `HEAD` at that time.
    since: String,
}

/// Why an undo did nothing. Every message ends with a command.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Refused(pub String);

/// What is in a file, or `None` without one.
type Content = Option<Vec<u8>>;

/// What an undo did.
pub(crate) struct Undone {
    pub files: Vec<String>,
    pub index: bool,
    /// The files that were taken out, and the folder with their copies.
    pub copies: Option<(Vec<String>, PathBuf)>,
}

/// The folders with what an undo took out. The last few stay, whatever other fixes do.
const COPIES: &str = "taken-";
const COPIES_KEPT: usize = 5;

/// The saved state of one worktree. While this lives, no other preci works on it.
pub(crate) struct Store<'a> {
    repo: &'a Repo,
    dir: PathBuf,
    _lock: LockFile,
}

impl<'a> Store<'a> {
    pub fn open(repo: &'a Repo) -> Result<Store<'a>> {
        let home = home(repo);
        let key = key(&repo.root);
        let dir = home.join(&key);
        fs::create_dir_all(&dir)
            .and_then(|()| private(&home))
            .with_context(|| {
                format!(
                    "could not create {}, so nothing was changed. Check that the folder is writable, then run `preci fix`",
                    shown(&dir)
                )
            })?;
        let lock = File::create(home.join(format!("{key}.lock")))
            .map(LockFile::new)
            .context("could not create the lock file of `preci fix`. Run `preci doctor`")?;
        if lock.try_lock().is_err() {
            bail!(
                "another `preci fix` is working in this folder. Wait until it is done, then run `preci fix`"
            );
        }
        Ok(Store {
            repo,
            dir,
            _lock: lock,
        })
    }

    /// Where the output of the fix commands goes.
    pub fn logs(&self) -> PathBuf {
        self.dir.join("out")
    }

    pub fn load(&self) -> Result<Option<Saved>> {
        load(&self.dir)
    }

    fn write(&self, saved: &Saved) -> Result<()> {
        let text = serde_json::to_vec(saved)?;
        let file = self.dir.join("state.json");
        // On the disk before anything that relies on it: files change and old packs go next.
        preci_core::atomic::write(&file, text)
            .and_then(|()| File::options().write(true).open(&file)?.sync_all())
            .with_context(|| format!("could not write to {}", shown(&self.dir)))?;
        self.sweep(saved);
        Ok(())
    }

    /// Delete the packs that `saved` doesn't name.
    fn sweep(&self, saved: &Saved) {
        let mut used = BTreeSet::new();
        let mut next = Some(saved);
        while let Some(s) = next {
            used.extend([&s.back.pack, &s.now.pack].into_iter().flatten().cloned());
            next = s.previous.as_deref();
        }
        for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("pack-") && !used.contains(&name) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Delete what a failed save left behind.
    fn tidy(&self) {
        if let Ok(saved) = self.load() {
            self.sweep(&saved.unwrap_or_else(Saved::nothing));
        }
    }

    /// Save the whole state of the work. Nothing may be changed when this fails.
    /// `globs` are the `paths` of the checks, see [`Saved::globs`].
    pub fn begin(&self, checks: Vec<String>, globs: Vec<String>) -> Result<Saved> {
        let previous = self.load()?.map(Box::new);
        let repaired = previous.as_ref().map(|p| p.repaired.clone());
        let stale = previous.as_ref().map_or(Vec::new(), |p| p.stale.clone());
        let looked = self.look(true).inspect_err(|_| self.tidy());
        let (mut back, ignored, folders) = looked.map_err(|e| {
            anyhow!(
                "could not save the state of your work, so nothing was changed: {e:#}. Fix that, then run `preci fix`"
            )
        })?;
        back.files.retain(|_, entry| *entry != Entry::Absent);
        let saved = Saved {
            version: VERSION,
            phase: Phase::Running,
            checks,
            head: Head::of(self.repo)?,
            back,
            now: Side::default(),
            ignored,
            folders,
            folders_now: BTreeSet::new(),
            previous,
            outside: Vec::new(),
            undone: false,
            taken: Vec::new(),
            copies: None,
            globs,
            outside_staged: Vec::new(),
            repaired: repaired.unwrap_or_default(),
            repaired_then: Repaired::new(),
            runs_before: Some(super::runs_here(self.repo)),
            stale: stale.clone(),
            stale_before: stale,
            files_before: self.repo.files_id().ok(),
            files_after: None,
        };
        self.write(&saved)?;
        Ok(saved)
    }

    /// Everything as it is now, to compare with `saved`.
    fn look_now(&self, saved: &Saved) -> Result<Side> {
        let (mut now, _, _) = self.look(false)?;
        // One that git ignores by now is not in its list, and still there.
        let mut links = Links::default();
        for path in saved.back.files.keys() {
            if !now.files.contains_key(path)
                && let Some(entry) = links.read(&self.repo.root, path, None)?
                && entry != Entry::Absent
            {
                now.files.insert(path.clone(), entry);
            }
        }
        Ok(now)
    }

    /// Compare with the state before the fix, and keep only what changed. `None` when nothing did.
    /// `late` after a fix that was cut short: others may have written any of the files since.
    pub fn finish(&self, mut saved: Saved, late: bool) -> Result<Option<Saved>> {
        let is_ours = saved.is_ours();
        let now = self.look_now(&saved)?;
        let paths = saved.changed(&now);
        let indexes = changed_indexes(&saved.back, &now);
        if paths.is_empty() && indexes.is_empty() {
            self.forget(saved)?;
            return Ok(None);
        }
        let known = saved.known_folders();
        saved.folders = paths.iter().flat_map(|p| parents(p)).collect();
        saved.folders.retain(|f| known.contains(f));
        let mut pack = Pack::create(&self.dir)?;
        let mut back = Side::default();
        for path in &paths {
            let entry = self.carry(&saved.back, saved.back.entry(path), &mut pack)?;
            back.files.insert(path.clone(), entry);
            let entry = now.entry(path).clone();
            saved.now.files.insert(path.clone(), entry);
        }
        for repo in &indexes {
            if let Some(index) = saved.back.indexes.get(repo) {
                let bytes = self.bytes(&saved.back, index.at, index.len)?;
                let at = pack.add(&bytes)?;
                back.indexes.insert(
                    repo.clone(),
                    Index {
                        at,
                        ..index.clone()
                    },
                );
            }
            if let Some(index) = now.indexes.get(repo) {
                saved.now.indexes.insert(repo.clone(), index.clone());
            }
            let staged = self.restaged(&saved.back, repo)?.into_iter();
            saved
                .outside_staged
                .extend(staged.filter(|p| late || !is_ours(p)));
        }
        back.pack = Some(pack.close()?);
        self.verify(&back)?;
        saved.back = back;
        saved.outside = paths.iter().filter(|p| !is_ours(p)).cloned().collect();
        if late {
            saved.outside = paths.clone();
        }
        if saved.outside.is_empty() {
            saved.files_after = self.repo.files_id().ok();
        }
        saved.repaired_then = saved.repaired.clone();
        let ours: Vec<String> = paths.iter().filter(|p| is_ours(p)).cloned().collect();
        let mended = mended(self.repo, &ours)?;
        saved.repaired.extend(mended);
        saved.phase = Phase::Done;
        saved.head = Head::of(self.repo)?;
        saved.previous = None;
        self.write(&saved)?;
        Ok(Some(saved))
    }

    /// The paths that are staged in another way than `back` has it.
    fn restaged(&self, back: &Side, prefix: &str) -> Result<BTreeSet<String>> {
        let Some(repo) = Repo::discover(&self.repo.root.join(prefix))? else {
            return Ok(BTreeSet::new());
        };
        let list = |index: Option<&Path>| -> Result<BTreeSet<Vec<u8>>> {
            let mut cmd = repo.command();
            cmd.args(["ls-files", "-z", "-s", "-v"]);
            if let Some(file) = index {
                cmd.env("GIT_INDEX_FILE", file);
            }
            let out = git_output(cmd, "ls-files")?;
            let entries = out.split(|b| *b == 0).filter(|e| !e.is_empty());
            Ok(entries.map(<[u8]>::to_vec).collect())
        };
        let now = list(None)?;
        let old = match back.indexes.get(prefix) {
            None => BTreeSet::new(),
            Some(index) => {
                let copy = self.dir.join("index-before");
                fs::write(&copy, self.bytes(back, index.at, index.len)?)?;
                let old = list(Some(&copy));
                let _ = fs::remove_file(&copy);
                old?
            }
        };
        let changed = now.symmetric_difference(&old);
        let path = |entry: &Vec<u8>| {
            let text = String::from_utf8_lossy(entry);
            let path = text.split_once('\t').map(|(_, path)| path)?;
            Some(match prefix {
                "" => path.to_string(),
                _ => format!("{prefix}/{path}"),
            })
        };
        Ok(changed.filter_map(path).collect())
    }

    /// Go back to what was saved before `saved`, which changed nothing.
    fn forget(&self, saved: Saved) -> Result<()> {
        match &saved.previous {
            Some(previous) => self.write(previous),
            None => {
                let file = self.dir.join("state.json");
                fs::remove_file(&file)
                    .with_context(|| format!("could not remove {}", shown(&file)))?;
                self.tidy();
                Ok(())
            }
        }
    }

    /// Give up what the last undo replaced.
    pub fn give_up(&self, mut saved: Saved) -> Result<()> {
        saved.taken.clear();
        self.write(&saved)
    }

    /// Put back what was saved. `force` also replaces files that were edited after the fix.
    pub fn undo(&self, force: bool) -> Result<Undone> {
        let Some(mut saved) = self.load()? else {
            return Err(Refused(
                "there is no fix to undo in this folder. To see what changed, run `git status`"
                    .into(),
            )
            .into());
        };
        self.same_head(&saved.head)?;
        let whole = saved.phase == Phase::Running;
        let (now, paths, repos) = if whole {
            let now = self.look_now(&saved)?;
            let paths = saved.changed(&now);
            let repos = changed_indexes(&saved.back, &now);
            (now, paths, repos)
        } else {
            let paths: Vec<String> = saved.back.files.keys().cloned().collect();
            let repos = saved.back.indexes.keys().cloned().collect();
            (self.look_at(&paths, &saved)?, paths, repos)
        };
        if whole && paths.is_empty() && repos.is_empty() {
            self.forget(saved)?;
            return Ok(Undone {
                files: Vec::new(),
                index: false,
                copies: None,
            });
        }

        // A file that is as `back` has it needs nothing. One that is neither was edited since.
        let edited = |is: &Entry, path: &str| {
            !is.same(saved.now.entry(path)) && !is.same(saved.back.entry(path))
        };
        let mut lost: Vec<String> = Vec::new();
        let mut why = "changed after the fix";
        if whole {
            // What the fix did and what came after it look the same here.
            why = "the fix was cut short, so preci can't tell its changes from later ones";
            lost.extend(paths.iter().cloned());
            if !repos.is_empty() {
                lost.push("what is staged".into());
            }
        } else {
            let first = saved.phase == Phase::Done && !saved.undone;
            let other = |p: &&String| {
                first && saved.outside.contains(p) && !now.entry(p).same(saved.back.entry(p))
            };
            let files = paths.iter().filter(|p| edited(now.entry(p), p));
            lost.extend(files.cloned());
            // Whoever agrees to `--force` has to know of all of them.
            let mut others: Vec<String> = paths.iter().filter(other).cloned().collect();
            others.retain(|p| !lost.contains(p));
            if first {
                let staged = saved.outside_staged.iter();
                others.extend(staged.map(|p| format!("{p} (staged)")));
            }
            if !others.is_empty() {
                why = match lost.is_empty() {
                    true => "perhaps not changed by the fix, but by somebody else meanwhile",
                    false => "changed after the fix, or perhaps by somebody else during it",
                };
                lost.extend(others);
            }
            let staged = |r: &&String| {
                now.staged(r) != saved.now.staged(r) && now.staged(r) != saved.back.staged(r)
            };
            if repos.iter().any(|r| staged(&r)) {
                lost.push("what is staged".into());
            }
        }
        if !lost.is_empty() && !force {
            let keep = match whole {
                true => "To keep the files as they are, run `preci fix --keep`. ",
                false => "",
            };
            return Err(Refused(format!(
                "{why}: {}. An undo would replace that, so preci did nothing. {keep}To put everything back all the same, run `preci fix --undo --force`; a second `preci fix --undo` then brings this back",
                name_most(&lost)
            ))
            .into());
        }
        self.can_replace(&saved, &now, &paths, &repos)?;
        if whole {
            // The fix got no chance to say it.
            let is_ours = saved.is_ours();
            let ours: Vec<String> = paths.iter().filter(|p| is_ours(p)).cloned().collect();
            saved.repaired_then = saved.repaired.clone();
            saved.repaired.extend(mended(self.repo, &ours)?);
        }

        // Save what is there now, before anything is replaced.
        let mut pack = Pack::create(&self.dir)?;
        let mut kept = Side::default();
        let mut links = Links::default();
        for path in &paths {
            let restored = now.entry(path).same(saved.back.entry(path));
            let entry = if saved.phase == Phase::Undoing && restored {
                self.carry(&saved.now, saved.now.entry(path), &mut pack)?
            } else {
                links
                    .read(&self.repo.root, path, Some(&mut pack))?
                    .unwrap_or(Entry::Absent)
            };
            kept.files.insert(path.clone(), entry);
        }
        for repo in &repos {
            let restored = now.staged(repo) == saved.back.staged(repo);
            let old = saved.now.indexes.get(repo);
            if let Some(index) = old.filter(|_| saved.phase == Phase::Undoing && restored) {
                let bytes = self.bytes(&saved.now, index.at, index.len)?;
                let at = pack.add(&bytes)?;
                kept.indexes.insert(
                    repo.clone(),
                    Index {
                        at,
                        ..index.clone()
                    },
                );
            } else if let Some(index) = now.indexes.get(repo) {
                let bytes = fs::read(&index.file)?;
                let at = pack.add(&bytes)?;
                kept.indexes.insert(
                    repo.clone(),
                    Index {
                        at,
                        len: bytes.len() as u64,
                        sum: hex::encode(Sha256::digest(&bytes)),
                        ..index.clone()
                    },
                );
            }
        }
        kept.pack = Some(pack.close()?);
        let known = saved.known_folders();
        if whole {
            let whole_back = std::mem::take(&mut saved.back);
            saved.back.pack = whole_back.pack.clone();
            for path in &paths {
                let entry = whole_back.entry(path).clone();
                saved.back.files.insert(path.clone(), entry);
            }
            saved.back.indexes = whole_back.indexes;
            saved.back.indexes.retain(|r, _| repos.contains(r));
        }
        saved.folders = paths.iter().flat_map(|p| parents(p)).collect();
        // An undo that goes on finds the folders half changed.
        if saved.phase != Phase::Undoing {
            let here = |f: &&String| {
                fs::symlink_metadata(self.repo.root.join(f)).is_ok_and(|m| m.is_dir())
            };
            saved.folders_now = saved.folders.iter().filter(here).cloned().collect();
        }
        saved.folders.retain(|f| known.contains(f));
        saved.now = kept;
        saved.previous = None;
        self.verify(&saved.back)?;
        // Nobody can prove that all of it was the fix's own, and the next fix replaces the pack.
        // What brings the fix back only takes out what an undo has put there.
        let mut copies = None;
        if !saved.undone || !lost.is_empty() {
            copies = self.copy_out(&saved)?;
            if let Some((_, folder)) = &copies {
                let name = folder.file_name().map(|n| n.to_string_lossy().into_owned());
                saved.copies = name;
            }
        }
        // An undo that goes on knows from the first try what it took.
        if saved.phase != Phase::Undoing {
            saved.taken = lost;
        } else {
            saved.taken.extend(lost);
            saved.taken.sort();
            saved.taken.dedup();
        }
        saved.phase = Phase::Undoing;
        self.write(&saved)?;

        self.restore(&saved).context(
            "the undo stopped in the middle. Everything it needs is still saved: run `preci fix --undo` to go on",
        )?;

        std::mem::swap(&mut saved.back, &mut saved.now);
        std::mem::swap(&mut saved.folders, &mut saved.folders_now);
        // Everything in the copies is back in its place.
        let back = match saved.undone && saved.taken.is_empty() {
            true => saved.copies.take(),
            false => None,
        };
        std::mem::swap(&mut saved.repaired, &mut saved.repaired_then);
        saved.undone = !saved.undone;
        saved.stale = saved.stale_before.clone();
        if let Some(before) = saved.runs_before.as_ref().filter(|_| saved.undone) {
            let mut since = super::runs_here(self.repo);
            since.retain(|id| !before.contains(id));
            saved.stale.extend(since);
        }
        saved.phase = Phase::Done;
        let index = !repos.is_empty();
        self.write(&saved)?;
        if let Some(name) = back {
            let _ = fs::remove_dir_all(self.dir.join(name));
        }
        Ok(Undone {
            files: paths,
            index,
            copies,
        })
    }

    /// Copy the files that `saved.now` has and an undo replaces to a folder of their own.
    fn copy_out(&self, saved: &Saved) -> Result<Option<(Vec<String>, PathBuf)>> {
        let files = saved.now.files.iter();
        let goes: Vec<(&String, &Entry)> = files
            .filter(|(path, e)| **e != Entry::Absent && !e.same(saved.back.entry(path)))
            .collect();
        if goes.is_empty() {
            return Ok(None);
        }
        let mut old: Vec<u64> = fs::read_dir(&self.dir)?
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.strip_prefix(COPIES)?.parse().ok())
            .collect();
        old.sort_unstable();
        let next = old.last().map_or(1, |n| n + 1);
        let folder = self.dir.join(format!("{COPIES}{next}"));
        let mut names = Vec::new();
        for (path, entry) in goes {
            let bytes = match entry {
                Entry::File { at, len, .. } => self.bytes(&saved.now, *at, *len)?,
                Entry::Link { to } => to.clone().into_bytes(),
                Entry::Absent => continue,
            };
            let dest = folder.join(path);
            preci_core::atomic::write(&dest, bytes)
                .and_then(|()| flush(&dest))
                .with_context(|| {
                    format!(
                        "could not keep a copy of {path} in {}, so the undo changed nothing. Check that there is room on the disk, then run `preci fix --undo`",
                        shown(&folder)
                    )
                })?;
            names.push(path.clone());
        }
        // Only now, so that a copy never goes for one that was not made.
        let extra = (old.len() + 1).saturating_sub(COPIES_KEPT);
        for n in &old[..extra] {
            let _ = fs::remove_dir_all(self.dir.join(format!("{COPIES}{n}")));
        }
        Ok(Some((names, folder)))
    }

    /// Find what would stop an undo half way, or make it write somewhere else.
    fn can_replace(
        &self,
        saved: &Saved,
        now: &Side,
        paths: &[String],
        repos: &[String],
    ) -> Result<()> {
        for path in paths {
            // A link that the undo itself takes away is in nobody's way.
            let goes = |f: &String| {
                paths.contains(f)
                    && !matches!(saved.back.entry(f), Entry::Link { .. })
                    && matches!(now.entry(f), Entry::Link { .. })
            };
            let mut folders = parents(path);
            // Behind the outermost link everything else belongs to the other place.
            folders.reverse();
            let link = folders
                .into_iter()
                .find(|f| self.repo.root.join(f).is_symlink());
            if let Some(link) = link.filter(|f| !goes(f)) {
                return Err(Refused(format!(
                    "{link} is a link to another place now, and preci doesn't write there, so it did nothing. Remove the link, then run `preci fix --undo`"
                ))
                .into());
            }
        }
        for repo in repos {
            let index = saved.back.indexes.get(repo).or(now.indexes.get(repo));
            let Some(lock) = index.map(|i| lock_of(&i.file)).filter(|l| l.exists()) else {
                continue;
            };
            return Err(Refused(locked(&lock)).into());
        }
        Ok(())
    }

    fn same_head(&self, was: &Head) -> Result<()> {
        let now = Head::of(self.repo)?;
        if now == *was {
            return Ok(());
        }
        let back = match &was.branch {
            Some(branch) if now.branch != was.branch => format!("git switch {branch}"),
            None if now.branch.is_some() => format!("git switch --detach {}", was.commit),
            _ => format!("git reset --soft {}", was.commit),
        };
        Err(Refused(format!(
            "the fix ran on {}, and this is {}, so preci did nothing. To undo it, go back with `{back}`, then run `preci fix --undo`",
            was.show(),
            now.show()
        ))
        .into())
    }

    /// Put `saved.back` in place. Can run again after it was cut short.
    fn restore(&self, saved: &Saved) -> Result<()> {
        let root = &self.repo.root;
        let known = saved.known_folders();
        let failed = |path: &str| format!("could not put {path} back");
        // Files that have to go first: one of them can be where a folder was.
        for (path, _) in saved
            .back
            .files
            .iter()
            .rev()
            .filter(|(_, e)| **e == Entry::Absent)
        {
            // What lies behind a link isn't ours.
            if Links::default().read(root, path, None)? != Some(Entry::Absent) {
                remove(&root.join(path)).with_context(|| failed(path))?;
            }
            for folder in parents(path) {
                if known.contains(&folder) || fs::remove_dir(root.join(&folder)).is_err() {
                    break;
                }
            }
        }
        for (path, entry) in &saved.back.files {
            let dest = root.join(path);
            if let Some(link) = parents(path).iter().find(|f| root.join(f).is_symlink())
                && *entry != Entry::Absent
            {
                bail!("{link} is a link to another place, so preci doesn't write {path}");
            }
            let is = Links::default().read(root, path, None)?;
            let is = is.unwrap_or(Entry::Absent);
            if is.same(entry) {
                continue;
            }
            match entry {
                Entry::Absent => {}
                Entry::File { at, len, mode, .. } => {
                    let bytes = self.bytes(&saved.back, *at, *len)?;
                    preci_core::atomic::write(&dest, bytes)
                        // On the disk before the notes say that the undo is done.
                        .and_then(|()| flush(&dest))
                        .and_then(|()| set_mode(&dest, *mode))
                        .with_context(|| failed(path))?;
                }
                Entry::Link { to } => {
                    remove(&dest)
                        .and_then(|()| dest.parent().map_or(Ok(()), fs::create_dir_all))
                        .and_then(|()| link(to, &dest))
                        .with_context(|| failed(path))?;
                }
            }
            super::crash("undo");
        }
        for index in saved.back.indexes.values() {
            let bytes = self.bytes(&saved.back, index.at, index.len)?;
            replace_index(&index.file, &bytes)?;
        }
        Ok(())
    }

    /// The text of a changed file before and after the fix, or where its link leads. `None` when
    /// it isn't there.
    pub fn contents(&self, saved: &Saved, path: &str) -> Result<(Content, Content)> {
        let before = match saved.back.entry(path) {
            Entry::Absent => None,
            Entry::File { at, len, .. } => Some(self.bytes(&saved.back, *at, *len)?),
            Entry::Link { to } => Some(to.clone().into_bytes()),
        };
        let after = match saved.now.entry(path) {
            Entry::Absent => None,
            Entry::File { .. } => Some(fs::read(self.repo.root.join(path))?),
            Entry::Link { to } => Some(to.clone().into_bytes()),
        };
        Ok((before, after))
    }

    fn bytes(&self, side: &Side, at: u64, len: u64) -> Result<Vec<u8>> {
        let name = side.pack.as_deref().unwrap_or("pack");
        let read = || -> io::Result<Vec<u8>> {
            let mut file = File::open(self.dir.join(name))?;
            file.seek(SeekFrom::Start(at))?;
            let mut bytes = Vec::new();
            file.take(len).read_to_end(&mut bytes)?;
            match bytes.len() as u64 == len {
                true => Ok(bytes),
                false => Err(io::ErrorKind::UnexpectedEof.into()),
            }
        };
        read().with_context(|| format!("could not read the saved files in {}", shown(&self.dir)))
    }

    /// Copy the bytes of `entry` from the pack of `side`.
    fn carry(&self, side: &Side, entry: &Entry, pack: &mut Pack) -> Result<Entry> {
        let Entry::File {
            hash,
            len,
            at,
            mode,
        } = entry
        else {
            return Ok(entry.clone());
        };
        Ok(Entry::File {
            hash: hash.clone(),
            len: *len,
            at: pack.add(&self.bytes(side, *at, *len)?)?,
            mode: *mode,
        })
    }

    /// Make sure that the saved bytes are the right ones, before anything depends on them.
    fn verify(&self, side: &Side) -> Result<()> {
        for index in side.indexes.values() {
            let bytes = self.bytes(side, index.at, index.len)?;
            if hex::encode(Sha256::digest(bytes)) != index.sum {
                bail!(
                    "the saved copy of git's index in {} is damaged, so preci changed nothing. To see what the fix did, run `git status`",
                    shown(&self.dir)
                );
            }
        }
        for (path, entry) in &side.files {
            if let Entry::File { hash, len, at, .. } = entry
                && hex::encode(Sha256::digest(self.bytes(side, *at, *len)?)) != *hash
            {
                bail!(
                    "the saved copy of {path} in {} is damaged, so preci changed nothing. To see what the fix did, run `git diff`",
                    shown(&self.dir)
                );
            }
        }
        Ok(())
    }

    /// The files of `paths` and the indexes that `saved` knows, as they are now.
    fn look_at(&self, paths: &[String], saved: &Saved) -> Result<Side> {
        let mut side = Side::default();
        let mut links = Links::default();
        for path in paths {
            let entry = links.read(&self.repo.root, path, None)?;
            side.files
                .insert(path.clone(), entry.unwrap_or(Entry::Absent));
        }
        for prefix in saved.back.indexes.keys() {
            if let Some(repo) = Repo::discover(&self.repo.root.join(prefix))?
                && let Some(index) = read_index(&repo, None)?
            {
                side.indexes.insert(prefix.clone(), index);
            }
        }
        Ok(side)
    }

    /// Every file that git doesn't ignore, what git ignores, and the untracked folders. With
    /// `save` the bytes go to a pack.
    fn look(&self, save: bool) -> Result<(Side, Vec<String>, BTreeSet<String>)> {
        let mut pack = save.then(|| Pack::create(&self.dir)).transpose()?;
        let mut side = Side::default();
        let mut ignored = Vec::new();
        let mut folders = BTreeSet::new();
        let mut links = Links::default();
        let mut repos = vec![(String::new(), self.repo.clone())];
        while let Some((prefix, repo)) = repos.pop() {
            let list = |args: &[&str]| list(&repo, &prefix, args);
            for path in list(&["-c", "-o"])? {
                let path = path.trim_end_matches('/').to_string();
                let full = self.repo.root.join(&path);
                match links
                    .read(&self.repo.root, &path, pack.as_mut())
                    .with_context(|| format!("could not read {path}"))?
                {
                    Some(entry) => {
                        side.files.insert(path, entry);
                    }
                    // A submodule that is checked out, or a repo in the repo.
                    None if full.join(".git").exists() => {
                        if let Some(inner) = Repo::discover(&full)?
                            && inner.root != repo.root
                        {
                            repos.push((path, inner));
                        }
                    }
                    None => {}
                }
            }
            ignored.extend(list(&["-o", "-i", "--directory"])?);
            let untracked = list(&["-o", "--directory"])?;
            let dirs = untracked.iter().filter_map(|p| p.strip_suffix('/'));
            folders.extend(dirs.map(String::from));
            if let Some(index) = read_index(&repo, pack.as_mut())? {
                side.indexes.insert(prefix, index);
            }
        }
        side.pack = pack.map(Pack::close).transpose()?;
        Ok((side, ignored, folders))
    }
}

/// The files that fixes repaired in this worktree, and that `HEAD` has in another version. With
/// `settle`, those that a commit has by now are forgotten; only for a caller whose checks passed.
pub(crate) fn not_committed(repo: &Repo, settle: bool) -> Result<Vec<String>> {
    let dir = home(repo).join(key(&repo.root));
    // Without a fix nothing is created here.
    let Some(saved) = load(&dir)? else {
        return Ok(Vec::new());
    };
    let running = saved.phase == Phase::Running;
    let store = match settle || running {
        true => Store::open(repo).ok(),
        false => None,
    };
    if running && store.is_none() {
        return Err(Refused(
            "a fix is changing the files of this folder. When it is done, commit what it changed, then push again".into(),
        )
        .into());
    }
    // Nobody else changes it from here on.
    let saved = match &store {
        Some(store) => store.load()?,
        None => Some(saved),
    };
    let Some(mut saved) = saved else {
        return Ok(Vec::new());
    };
    let mut repaired = saved.repaired.clone();
    if let Some(store) = store.as_ref().filter(|_| saved.phase == Phase::Running) {
        // The fix was cut short, so nobody has written down yet what it changed.
        let is_ours = saved.is_ours();
        let mut paths = saved.changed(&store.look_now(&saved)?);
        paths.retain(|p| is_ours(p));
        repaired.extend(mended(repo, &paths)?);
    }
    let left = still_missing(repo, &repaired)?;
    if let Some(store) = store.filter(|_| settle && saved.phase == Phase::Done)
        && left.len() < saved.repaired.len()
    {
        saved.repaired.retain(|path, _| left.contains(path));
        store.write(&saved)?;
    }
    Ok(left)
}

/// The paths of `repaired` whose version in `HEAD` is neither the repaired one nor the one that is
/// in the folder now, and that no commit since the fix had as it was repaired.
fn still_missing(repo: &Repo, repaired: &Repaired) -> Result<Vec<String>> {
    if repaired.is_empty() {
        return Ok(Vec::new());
    }
    let blobs = Blobs::of(repo);
    let paths: Vec<&str> = repaired.keys().map(String::as_str).collect();
    let (head, work) = (blobs.head(&paths)?, blobs.work(&paths)?);
    let mut left = Vec::new();
    for (path, mended) in repaired {
        let (head, work) = (head.get(path), work.get(path));
        // The checks ran on what is in the folder.
        if head == work || head == mended.is.as_ref() || blobs.was_committed(path, mended) {
            continue;
        }
        // A new file that git ignores by now will be in no commit.
        if head.is_none() {
            let args = ["--literal-pathspecs", "ls-files", "-z", "-c", "-o"];
            let rest = ["--exclude-standard", "--", path];
            if git(repo, &[&args[..], &rest].concat())?.is_empty() {
                continue;
            }
        }
        left.push(path.clone());
    }
    Ok(left)
}

/// The files `paths` as a fix has just left them.
fn mended(repo: &Repo, paths: &[String]) -> Result<Repaired> {
    // A repo inside this one has commits of its own.
    let inside = |path: &str| {
        let mut folders = parents(path).into_iter();
        folders.any(|f| repo.root.join(f).join(".git").exists())
    };
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let paths: Vec<&str> = paths.into_iter().filter(|p| !inside(p)).collect();
    let mut work = Blobs::of(repo).work(&paths)?;
    let since = repo.head()?;
    let mended = paths.into_iter().map(|path| {
        let is = work.remove(path);
        let since = since.clone();
        (path.to_string(), Mended { is, since })
    });
    Ok(mended.collect())
}

/// What git would store for a file: its id, and its mode where the file system has one.
struct Blobs<'a> {
    repo: &'a Repo,
    modes: bool,
}

/// Paths in one git command. Windows limits its length.
const PATHS_AT_ONCE: usize = 50;

impl<'a> Blobs<'a> {
    fn of(repo: &'a Repo) -> Blobs<'a> {
        let off = || {
            let set = git(repo, &["config", "--type=bool", "--get", "core.fileMode"]);
            set.is_ok_and(|out| out.starts_with(b"false"))
        };
        let modes = cfg!(unix) && !off();
        Blobs { repo, modes }
    }

    fn state(&self, mode: &str, id: &str) -> String {
        match self.modes {
            true => format!("{mode} {id}"),
            false => id.to_string(),
        }
    }

    /// The files of `HEAD`. One that it doesn't have is missing.
    fn head(&self, paths: &[&str]) -> Result<BTreeMap<String, String>> {
        let mut all = BTreeMap::new();
        for some in paths.chunks(PATHS_AT_ONCE) {
            let args = ["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--"];
            let out = git(self.repo, &[&args[..], some].concat())?;
            for entry in names(&out) {
                if let Some((what, path)) = entry.split_once('\t')
                    && let [mode, "blob", id] = what.split(' ').collect::<Vec<_>>()[..]
                {
                    all.insert(path.to_string(), self.state(mode, id));
                }
            }
        }
        Ok(all)
    }

    /// The files in the folder. One that isn't there is missing.
    fn work(&self, paths: &[&str]) -> Result<BTreeMap<String, String>> {
        let mut all = BTreeMap::new();
        let mut files = Vec::new();
        let mut links = Links::default();
        for path in paths {
            match links.read(&self.repo.root, path, None)? {
                Some(Entry::File { mode, .. }) => {
                    let mode = if mode & 0o100 == 0 {
                        "100644"
                    } else {
                        "100755"
                    };
                    files.push((*path, mode));
                }
                Some(Entry::Link { to }) => {
                    all.insert((*path).to_string(), self.state("120000", &self.id_of(&to)?));
                }
                Some(Entry::Absent) | None => {}
            }
        }
        for some in files.chunks(PATHS_AT_ONCE) {
            let names: Vec<&str> = some.iter().map(|(path, _)| *path).collect();
            // As `git add` would store them, with the line ends that `.gitattributes` asks for.
            let out = git(self.repo, &[&["hash-object", "--"], &names[..]].concat())?;
            let ids = String::from_utf8_lossy(&out).into_owned();
            if ids.lines().count() != some.len() {
                bail!("`git hash-object` left out a file");
            }
            for ((path, mode), id) in some.iter().zip(ids.lines()) {
                all.insert((*path).to_string(), self.state(mode, id));
            }
        }
        Ok(all)
    }

    fn id_of(&self, text: &str) -> Result<String> {
        use std::process::Stdio;
        let mut child = self
            .repo
            .command()
            .args(["hash-object", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("could not start git")?;
        if let Some(mut to) = child.stdin.take() {
            to.write_all(text.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("`git hash-object --stdin` failed");
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Whether a commit after the fix had the file as it was repaired. What came later is newer
    /// work. An error, for example after a rebase, is a no.
    fn was_committed(&self, path: &str, mended: &Mended) -> bool {
        let range = format!("{}..HEAD", mended.since);
        let args = ["--literal-pathspecs", "log", "--format=", "--raw", "-z"];
        let rest = ["--no-abbrev", "--no-renames", &range, "--", path];
        let Ok(out) = git(self.repo, &[&args[..], &rest].concat()) else {
            return false;
        };
        let text = String::from_utf8_lossy(&out);
        text.split('\0').any(|entry| {
            // `:100644 100644 <id before> <id> M`
            let fields: Vec<&str> = entry.trim_start().split(' ').collect();
            let [old, mode, _, id, kind] = fields[..] else {
                return false;
            };
            let is = (kind != "D").then(|| self.state(mode, id));
            old.starts_with(':') && is == mended.is
        })
    }
}

/// The tracked files whose content in the working copy isn't that of `HEAD`.
pub(crate) fn differ_from_head(repo: &Repo) -> Result<BTreeSet<String>> {
    let args = [
        "diff",
        "--name-only",
        "--no-renames",
        "--no-ext-diff",
        "--ignore-submodules=dirty",
        "-z",
        "HEAD",
    ];
    Ok(names(&repo.look(&args)?))
}

fn names(out: &[u8]) -> BTreeSet<String> {
    out.split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect()
}

fn lock_of(index: &Path) -> PathBuf {
    let mut name = index.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// What to do about a lock on git's index.
fn locked(lock: &Path) -> String {
    let age = fs::metadata(lock)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map_or(0, |d| d.as_secs());
    let age = match age {
        0..120 => format!("{age} seconds"),
        120..7200 => format!("{} minutes", age / 60),
        _ => format!("{} hours", age / 3600),
    };
    format!(
        "git's index is locked by {}, which is {age} old, so preci did nothing. If a git command is still working here, wait for it. If none is, one was stopped and left the file: delete it. Then run `preci fix --undo`",
        shown(lock)
    )
}

/// Whether a fix or an undo was cut short in any worktree of this repo, or work that an undo took
/// out is only in the saved files.
pub(crate) fn unfinished(repo: &Repo) -> bool {
    let dirs = fs::read_dir(home(repo)).into_iter().flatten().flatten();
    dirs.map(|e| e.path()).filter(|p| p.is_dir()).any(|dir| {
        // One that can't be read may be unfinished, too.
        load(&dir).map_or(true, |s| {
            s.is_some_and(|s| s.phase != Phase::Done || !s.taken.is_empty())
        })
    })
}

/// The runs of this worktree that an undo made out of date.
pub(crate) fn stale_runs(repo: &Repo) -> Vec<String> {
    let saved = load(&home(repo).join(key(&repo.root)));
    saved.ok().flatten().map_or(Vec::new(), |s| s.stale)
}

/// What the files were before the last fix, if it is all that changed since: `files` is
/// [`Repo::files_id`] of now.
pub(crate) fn files_before_fix(repo: &Repo, files: &str) -> Option<String> {
    let saved = load(&home(repo).join(key(&repo.root))).ok().flatten()?;
    (saved.files_after.as_deref() == Some(files))
        .then_some(saved.files_before)
        .flatten()
}

/// The folders with copies of what undos took out, for every worktree of this repo.
pub(crate) fn copies(repo: &Repo) -> Vec<PathBuf> {
    let inside = |dir: PathBuf| fs::read_dir(dir).into_iter().flatten().flatten();
    let all = inside(home(repo)).flat_map(|e| inside(e.path()));
    let mut all: Vec<PathBuf> = all.filter(is_copy).map(|e| e.path()).collect();
    all.sort();
    all
}

fn is_copy(entry: &fs::DirEntry) -> bool {
    entry.file_name().to_string_lossy().starts_with(COPIES)
}

/// Delete what is saved, for every worktree of this repo. The [`copies`] stay, because they can be
/// the only ones.
pub(crate) fn delete(repo: &Repo) -> Result<()> {
    let home = home(repo);
    clear(&home).with_context(|| format!("could not delete {}", shown(&home)))
}

/// Delete `dir` with all but the [`copies`] in it.
fn clear(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    let mut empty = true;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if is_copy(&entry) {
            empty = false;
        } else if !entry.file_type()?.is_dir() {
            fs::remove_file(&path)?;
        } else if fs::read_dir(&path)?.flatten().any(|e| is_copy(&e)) {
            clear(&path)?;
            empty = false;
        } else {
            fs::remove_dir_all(&path)?;
        }
    }
    match empty {
        true => fs::remove_dir(dir),
        false => Ok(()),
    }
}

fn load(dir: &Path) -> Result<Option<Saved>> {
    let file = dir.join("state.json");
    let text = match fs::read(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!("could not read {}: {e}", shown(&file))),
    };
    let saved: Option<Saved> = serde_json::from_slice(&text).ok();
    saved
        .filter(|s| s.version == VERSION)
        .map(Some)
        .ok_or_else(|| {
            anyhow!(
                "{} was written by another version of preci. Undo that fix with that version, or move the file away, then run `preci fix`",
                shown(&file)
            )
        })
}

impl Saved {
    fn nothing() -> Saved {
        Saved {
            version: VERSION,
            phase: Phase::Done,
            checks: Vec::new(),
            head: Head {
                commit: String::new(),
                branch: None,
            },
            back: Side::default(),
            now: Side::default(),
            ignored: Vec::new(),
            folders: BTreeSet::new(),
            folders_now: BTreeSet::new(),
            previous: None,
            outside: Vec::new(),
            undone: false,
            taken: Vec::new(),
            copies: None,
            globs: Vec::new(),
            outside_staged: Vec::new(),
            repaired: Repaired::new(),
            repaired_then: Repaired::new(),
            runs_before: None,
            stale: Vec::new(),
            stale_before: Vec::new(),
            files_before: None,
            files_after: None,
        }
    }

    /// Which files the fix is about. Others may have been written by somebody else.
    fn is_ours(&self) -> impl Fn(&str) -> bool + use<> {
        let all = self.globs.is_empty();
        let mut globs = GlobSetBuilder::new();
        // They come from a config that was read, so they are all valid.
        for glob in self.globs.iter().filter_map(|p| Glob::new(p).ok()) {
            globs.add(glob);
        }
        let globs = globs.build().unwrap_or_default();
        move |path| all || globs.is_match(path)
    }

    /// Everything that somebody else may have changed or staged during the fix.
    pub fn all_outside(&self) -> Vec<String> {
        let staged = self.outside_staged.iter();
        let staged = staged.map(|p| format!("{p} (staged)"));
        self.outside.iter().cloned().chain(staged).collect()
    }

    pub fn paths(&self) -> impl Iterator<Item = &String> {
        self.back.files.keys()
    }

    /// Whether the fix changed what is staged.
    pub fn index_changed(&self) -> bool {
        !self.back.indexes.is_empty() || !self.now.indexes.is_empty()
    }

    /// The paths at which `now` differs from `back`.
    fn changed(&self, now: &Side) -> Vec<String> {
        let all: BTreeSet<&String> = self.back.files.keys().chain(now.files.keys()).collect();
        let was_ignored = |path: &str| {
            self.ignored.iter().any(|i| match i.strip_suffix('/') {
                Some(folder) => path
                    .strip_prefix(folder)
                    .is_some_and(|r| r.starts_with('/')),
                None => i == path,
            })
        };
        all.into_iter()
            .filter(|p| !self.back.entry(p).same(now.entry(p)))
            .filter(|p| self.back.files.contains_key(*p) || !was_ignored(p))
            .cloned()
            .collect()
    }

    /// The folders that were there before the fix, as far as that matters.
    fn known_folders(&self) -> BTreeSet<String> {
        let files = self.back.files.iter();
        let there = files.filter(|(_, e)| **e != Entry::Absent);
        let mut all: BTreeSet<String> = there.flat_map(|(p, _)| parents(p)).collect();
        all.extend(self.folders.iter().cloned());
        all
    }
}

fn changed_indexes(back: &Side, now: &Side) -> Vec<String> {
    let all: BTreeSet<&String> = back.indexes.keys().chain(now.indexes.keys()).collect();
    all.into_iter()
        .filter(|r| back.staged(r) != now.staged(r))
        .cloned()
        .collect()
}

/// `a/b`, `a` for `a/b/c`.
fn parents(path: &str) -> Vec<String> {
    let mut all = Vec::new();
    let mut rest = path;
    while let Some((folder, _)) = rest.rsplit_once('/') {
        all.push(folder.to_string());
        rest = folder;
    }
    all
}

/// `git ls-files` with `args`, each path as seen from the root of the outer repo.
fn list(repo: &Repo, prefix: &str, args: &[&str]) -> Result<Vec<String>> {
    let out = git(
        repo,
        &[&["ls-files", "-z", "--exclude-standard"], args].concat(),
    )?;
    let paths = out.split(|b| *b == 0).filter(|p| !p.is_empty());
    let mut all: Vec<String> = paths
        .map(|p| {
            let path = std::str::from_utf8(p).map_err(|_| {
                anyhow!(
                    "the name of {} is not UTF-8, and preci could not put that file back. Rename it",
                    String::from_utf8_lossy(p)
                )
            })?;
            Ok(match prefix {
                "" => path.to_string(),
                _ => format!("{prefix}/{path}"),
            })
        })
        .collect::<Result<_>>()?;
    // A file with a merge conflict is listed once for each side.
    all.sort();
    all.dedup();
    Ok(all)
}

fn git(repo: &Repo, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = repo.command();
    cmd.args(args);
    git_output(cmd, &args.join(" "))
}

/// Run a git command, called `what` when it fails.
fn git_output(mut cmd: std::process::Command, what: &str) -> Result<Vec<u8>> {
    let out = cmd
        .env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .context("could not start git")?;
    if !out.status.success() {
        bail!(
            "`git {what}` failed: {}",
            preci_core::git::said(&String::from_utf8_lossy(&out.stderr))
        );
    }
    Ok(out.stdout)
}

/// The names in a message that asks for a yes. More of them than elsewhere.
fn name_most(names: &[String]) -> String {
    const MOST: usize = 10;
    match names.len() {
        n if n > MOST => format!("{} and {} more", names[..MOST].join(", "), n - MOST),
        _ => names.join(", "),
    }
}

fn read_index(repo: &Repo, pack: Option<&mut Pack>) -> Result<Option<Index>> {
    let path = git(repo, &["rev-parse", "--git-path", "index"])?;
    let file = repo.root.join(String::from_utf8_lossy(&path).trim_end());
    let bytes = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!("could not read {}: {e}", shown(&file))),
    };
    let mut hash = Sha256::new();
    hash.update(git(repo, &["ls-files", "-z", "-s", "-v"])?);
    // Tells `git add -N` from an empty file that is staged. Fails without a commit.
    hash.update(git(repo, &["diff-index", "-z", "--cached", "--raw", "HEAD"]).unwrap_or_default());
    Ok(Some(Index {
        file,
        at: pack.map_or(Ok(0), |p| p.add(&bytes))?,
        len: bytes.len() as u64,
        hash: hex::encode(hash.finalize()),
        sum: hex::encode(Sha256::digest(&bytes)),
    }))
}

/// The way git replaces its index, so that no git command sees half of it or writes meanwhile.
fn replace_index(file: &Path, bytes: &[u8]) -> Result<()> {
    let lock = lock_of(file);
    let mut out = match File::create_new(&lock) {
        Ok(out) => out,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => bail!("{}", locked(&lock)),
        Err(e) => return Err(anyhow!("could not create {}: {e}", shown(&lock))),
    };
    let done = out.write_all(bytes).and_then(|()| out.sync_all());
    drop(out);
    done.and_then(|()| fs::rename(&lock, file)).map_err(|e| {
        let _ = fs::remove_file(&lock);
        anyhow!("could not write {}: {e}", shown(file))
    })
}

/// Which folders are links. A file behind one belongs to another place, so for git and for us it
/// isn't there.
#[derive(Default)]
struct Links(BTreeMap<String, bool>);

impl Links {
    fn read(
        &mut self,
        root: &Path,
        path: &str,
        pack: Option<&mut Pack>,
    ) -> io::Result<Option<Entry>> {
        for folder in parents(path) {
            let is_link = || root.join(&folder).is_symlink();
            if *self.0.entry(folder.clone()).or_insert_with(is_link) {
                return Ok(Some(Entry::Absent));
            }
        }
        read_entry(&root.join(path), pack)
    }
}

/// `None` for a folder. The bytes go to `pack`.
fn read_entry(path: &Path, pack: Option<&mut Pack>) -> io::Result<Option<Entry>> {
    use io::ErrorKind::{NotADirectory, NotFound};
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => return Ok(Some(Entry::Absent)),
        Err(e) => return Err(e),
    };
    if meta.is_symlink() {
        let to = fs::read_link(path)?;
        let to = to.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "the link's target is not UTF-8")
        })?;
        return Ok(Some(Entry::Link { to: to.to_string() }));
    }
    if !meta.is_file() {
        return Ok(None);
    }
    let mut from = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    let mut len = 0;
    let at = pack.as_ref().map_or(0, |p| p.len);
    let mut pack = pack;
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        len += n as u64;
        if let Some(pack) = &mut pack {
            pack.add(&buf[..n])?;
        }
    }
    Ok(Some(Entry::File {
        hash: hex::encode(hash.finalize()),
        len,
        at,
        mode: mode_of(&meta),
    }))
}

/// A file that takes the bytes of many.
struct Pack {
    name: String,
    out: BufWriter<File>,
    len: u64,
}

impl Pack {
    fn create(dir: &Path) -> io::Result<Pack> {
        let mut n = 0;
        loop {
            let name = format!("pack-{n}");
            match File::create_new(dir.join(&name)) {
                Ok(file) => {
                    return Ok(Pack {
                        name,
                        out: BufWriter::new(file),
                        len: 0,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => return Err(e),
            }
        }
    }

    /// Returns where `bytes` start.
    fn add(&mut self, bytes: &[u8]) -> io::Result<u64> {
        let at = self.len;
        self.out.write_all(bytes)?;
        self.len += bytes.len() as u64;
        Ok(at)
    }

    /// The pack's name, once its bytes are on the disk.
    fn close(self) -> io::Result<String> {
        self.out
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()?;
        Ok(self.name)
    }
}

/// Wait until the file is on the disk.
fn flush(path: &Path) -> io::Result<()> {
    // Windows wants a handle that may write, and on Unix the file may be read-only.
    File::options()
        .read(true)
        .write(cfg!(windows))
        .open(path)?
        .sync_all()
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        // On Windows, a link to a folder.
        Err(_) if cfg!(windows) && path.is_symlink() => fs::remove_dir(path),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(())
        }
        done => done,
    }
}

/// Other people on this computer have no business with copies of the code.
#[cfg(unix)]
fn private(dir: &Path) -> io::Result<()> {
    set_mode(dir, 0o700)
}

#[cfg(not(unix))]
fn private(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn mode_of(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode_of(_meta: &fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn link(to: &str, at: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(to, at)
}

#[cfg(windows)]
fn link(to: &str, at: &Path) -> io::Result<()> {
    let target = at.parent().unwrap_or(at).join(to);
    match target.is_dir() {
        true => std::os::windows::fs::symlink_dir(to, at),
        false => std::os::windows::fs::symlink_file(to, at),
    }
}
