//! The clean checkouts that verified runs work in.
//!
//! They are outside the repo on purpose. Some tools skip every path with a `.git` folder in it:
//! Jest finds no tests there, which `--passWithNoTests` turns into a pass. And in a folder below
//! the repo, tools that look for their files by walking up (Node, ESLint, Cargo) would find those
//! of the working copy.

use preci_core::proc::{Held, Input};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use preci_core::git::Repo;
use preci_core::hash::canonical_hash;
use preci_core::lock::LockFile;
use preci_core::proc::command;
use preci_core::report::InputChanges;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::worktree_record;

/// Worktrees kept for each repo.
const KEEP: usize = 2;

/// Files whose content decides which packages `setup` installs, and with which tool versions.
const MANIFESTS: [&str; 51] = [
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "deno.lock",
    "Cargo.lock",
    "go.sum",
    "go.work.sum",
    "poetry.lock",
    "uv.lock",
    "pdm.lock",
    "Pipfile.lock",
    "requirements.txt",
    "Gemfile.lock",
    "composer.lock",
    "mix.lock",
    "gradle.lockfile",
    "packages.lock.json",
    "package.json",
    "pnpm-workspace.yaml",
    ".pnpmfile.cjs",
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    "bunfig.toml",
    "deno.json",
    "deno.jsonc",
    "Cargo.toml",
    "go.mod",
    "go.work",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "Pipfile",
    "environment.yml",
    "Gemfile",
    "composer.json",
    "mix.exs",
    ".nvmrc",
    ".node-version",
    ".python-version",
    ".ruby-version",
    ".tool-versions",
    "mise.toml",
    ".mise.toml",
    "rust-toolchain",
    "rust-toolchain.toml",
    "global.json",
    "uv.toml",
];

/// Whether the file at `path` is one of [`MANIFESTS`], or a list of Python packages such as
/// `requirements-dev.txt` and `requirements/dev.in`.
pub(crate) fn is_manifest(path: &str) -> bool {
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let python = (name.starts_with("requirements") || name.starts_with("constraints"))
        || folder.rsplit('/').next() == Some("requirements");
    MANIFESTS.contains(&name)
        || name.ends_with(".gemspec")
        || (python && (name.ends_with(".txt") || name.ends_with(".in")))
}

/// Folders that package managers fill. Those that `setup` made stay for the next run. A signed run
/// uses them only as `setup` left them for the same files, see [`Worktree::only_from_setup`].
const PACKAGE_FOLDERS: [&str; 6] = [
    "node_modules",
    ".venv",
    "venv",
    "vendor",
    ".bundle",
    "bower_components",
];

/// The package folders of the working copy `root` that the clean copy `dir` doesn't have.
pub(super) fn lacking(root: &Path, dir: &Path) -> Vec<String> {
    let here = PACKAGE_FOLDERS
        .iter()
        .filter(|name| root.join(name).is_dir());
    let gone = here.filter(|name| !dir.join(name).exists());
    gone.map(|name| name.to_string()).collect()
}

/// How a folder says that a tool can make all of it again, as Cargo's `target` does.
/// See https://bford.info/cachedir/.
const CACHE_TAG: (&str, &[u8]) = (
    "CACHEDIR.TAG",
    b"Signature: 8a477f597d28d172789f06886806bc55",
);

/// What stays in a checkout of what earlier runs made there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Keep {
    /// Only the [`PACKAGE_FOLDERS`] that `setup` made. What a signed run says may not come from an
    /// earlier build.
    Packages,
    /// Also the folders with a [`CACHE_TAG`], so that a build doesn't start from nothing.
    Caches,
}

/// `<cache folder>/preci/trees`. No name in it may be one that tools skip.
fn trees_dir() -> Result<PathBuf> {
    let set = std::env::var_os("PRECI_CONFIG_DIR").filter(|v| !v.is_empty());
    let root = set
        .map(PathBuf::from)
        .or_else(preci_agents::cache_dir)
        .ok_or_else(|| {
            anyhow!("this account has no cache folder. Set PRECI_CONFIG_DIR to a folder that preci may use, then run `preci doctor`")
        })?;
    Ok(std::path::absolute(root)?.join("preci").join("trees"))
}

/// The file in a repo's folder that says which repo it is for.
const OWNER: &str = "repo";

/// The folder for checkouts of `repo`, created if needed. Its name is short, for the sake of
/// Windows path limits.
pub(crate) fn folder_of(repo: &Repo) -> Result<PathBuf> {
    folder_for(&repo.common_dir)
}

/// [`folder_of`] the repo whose git folder is `common_dir`.
pub(crate) fn folder_for(common_dir: &Path) -> Result<PathBuf> {
    let trees = trees_dir()?;
    let failed = || {
        format!(
            "could not create {}. Check that the folder is writable",
            trees.display()
        )
    };
    std::fs::create_dir_all(&trees).with_context(failed)?;
    // Source code of private repos.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&trees, std::fs::Permissions::from_mode(0o700))
            .with_context(failed)?;
    }
    remove_orphans(&trees);
    let (dir, owner) = home_in(&trees, common_dir);
    let named = dir.join(OWNER);
    if !named.is_file() {
        preci_core::atomic::write(&named, owner).with_context(failed)?;
    }
    Ok(dir)
}

/// The folder in `trees` for the repo whose git folder is `common_dir`, and what its [`OWNER`]
/// file says.
fn home_in(trees: &Path, common_dir: &Path) -> (PathBuf, Vec<u8>) {
    let owner = common_dir
        .canonicalize()
        .unwrap_or_else(|_| common_dir.to_path_buf());
    // The bytes as they are: a path on Unix need not be UTF-8.
    let owner = owner.into_os_string().into_encoded_bytes();
    let dir = trees.join(&hex::encode(Sha256::digest(&owner))[..8]);
    (dir, owner)
}

/// [`folder_for`] `common_dir`, when a checkout is still in it. It only looks: nothing is made.
pub(crate) fn left_in(common_dir: &Path) -> Option<PathBuf> {
    let (home, _) = home_in(&trees_dir().ok()?, common_dir);
    let mut entries = std::fs::read_dir(&home).ok()?.flatten();
    entries
        .any(|e| e.file_type().is_ok_and(|kind| kind.is_dir()))
        .then_some(home)
}

/// The repo that the folder `dir` is for.
fn owner_of(dir: &Path) -> Option<PathBuf> {
    let owner = std::fs::read(dir.join(OWNER)).ok()?;
    #[cfg(unix)]
    let owner = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(owner)
    };
    #[cfg(not(unix))]
    let owner = String::from_utf8(owner).ok()?;
    let owner = PathBuf::from(owner);
    owner.is_absolute().then_some(owner)
}

/// Remove the folders of repos that no longer exist, unless a run still works in one.
fn remove_orphans(trees: &Path) {
    for entry in std::fs::read_dir(trees).into_iter().flatten().flatten() {
        let dir = entry.path();
        let gone = owner_of(&dir).is_some_and(|o| matches!(o.try_exists(), Ok(false)));
        if !gone {
            continue;
        }
        let locks: Option<Vec<LockFile>> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "lock"))
            .map(|p| lock_now(&dir, &p.file_stem()?.to_string_lossy()))
            .collect();
        if locks.is_some() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Remove every checkout of `repo` that no run is using. Returns how many were removed, and those
/// that could not be.
pub(crate) fn clean(repo: &Repo) -> Result<(usize, Vec<PathBuf>)> {
    Ok(clean_in(&repo.common_dir, &folder_of(repo)?))
}

/// [`clean`] for the folder `home` of the repo whose git folder is `common_dir`.
pub(crate) fn clean_in(common_dir: &Path, home: &Path) -> (usize, Vec<PathBuf>) {
    let (mut removed, mut kept) = (0, Vec::new());
    // A run locks a worktree before it makes it, so none is taken in between.
    for key in keys(home) {
        let gone = lock_now(home, &key).is_some_and(|_lock| remove(common_dir, home, &key).is_ok());
        if gone {
            removed += 1;
        } else {
            kept.push(home.join(key));
        }
    }
    worktree_record::forget_gone(common_dir, home);
    (removed, kept)
}

/// The worktrees in `home`, without those of a base commit, which remove themselves.
fn keys(home: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(home).into_iter().flatten().flatten();
    entries
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with("base-"))
        .collect()
}

fn lock_file(home: &Path, key: &str) -> Result<LockFile> {
    let path = home.join(format!("{key}.lock"));
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map(LockFile::new)
        .with_context(|| {
            format!(
                "could not open {}. Check that the folder is writable",
                path.display()
            )
        })
}

/// The lock of worktree `key`, unless a run holds it.
fn lock_now(home: &Path, key: &str) -> Option<LockFile> {
    let file = lock_file(home, key).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

async fn lock(home: &Path, key: &str) -> Result<LockFile> {
    let file = lock_file(home, key)?;
    let mut told = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                if !told {
                    eprintln!(
                        "preci: waiting for another run in the clean copy of this repo to finish"
                    );
                    told = true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(TryLockError::Error(e)) => {
                bail!("could not lock the clean copy of this repo: {e}. Run `preci doctor`")
            }
        }
    }
}

/// git in the worktree `dir`. Settings of the user or the repo that hide files or changes, or
/// that run a hook, are off.
pub(super) fn git(dir: &Path) -> Command {
    let mut cmd = command("git");
    cmd.arg("-C").arg(dir);
    // A damaged worktree must not make git act on a repo in a folder above it.
    if let Some(home) = dir.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", home);
    }
    as_committed(cmd)
}

/// `git` with the settings off that hide files or changes, or that run a hook.
pub(crate) fn as_committed(mut cmd: Command) -> Command {
    cmd.args(["--no-replace-objects", "--literal-pathspecs"]);
    for setting in [
        "core.hooksPath=/dev/null",
        "core.sparseCheckout=false",
        "core.fsmonitor=",
        "core.untrackedCache=false",
        "core.ignoreStat=false",
        "submodule.recurse=false",
        "core.quotePath=false",
        "advice.detachedHead=false",
    ] {
        cmd.args(["-c", setting]);
    }
    cmd.env("LC_ALL", "C").env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

fn checked(cmd: &mut Command, what: &str) -> Result<Vec<u8>> {
    let out = cmd
        .held_output(Input::Nothing)
        .context("could not start git")?;
    succeeded(&out, what)?;
    Ok(out.stdout)
}

fn succeeded(out: &Output, what: &str) -> Result<()> {
    if out.status.success() {
        return Ok(());
    }
    let why = preci_core::git::said(&String::from_utf8_lossy(&out.stderr));
    let step = "Try again. If it happens again, run `preci doctor`.";
    let text = preci_core::git::with_next_step(&format!("git could not {what}: {why}"), step);
    bail!("{}", text.trim_end_matches('.'))
}

fn line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn names(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let names = text.split('\0').filter(|n| !n.is_empty());
    names.map(str::to_string).collect()
}

/// An entry of a commit's file list: a file, or a submodule with the commit it is pinned to.
struct Entry {
    path: String,
    id: String,
    submodule: bool,
}

/// Everything in `commit`, for `git` of its repo.
fn entries(git: Command, commit: &str) -> Result<Vec<Entry>> {
    let listed = checked(
        as_committed(git).args(["ls-tree", "-r", "-z", "--full-tree", commit]),
        "list the files of the commit",
    )?;
    // "<mode> <type> <id>\t<path>"
    let read = |entry: String| {
        let (meta, path) = entry.split_once('\t')?;
        let mut meta = meta.split(' ').skip(1);
        Some(Entry {
            submodule: meta.next()? == "commit",
            id: meta.next()?.to_string(),
            path: path.to_string(),
        })
    };
    Ok(names(&listed).into_iter().filter_map(read).collect())
}

const KEY_LEN: usize = 12;

/// What a worktree is for: another key means another folder, in which nothing is installed yet.
pub(super) fn key(
    repo: &Repo,
    commit: &str,
    toolchain: &BTreeMap<String, String>,
    setup: &[Vec<String>],
) -> Result<String> {
    let entries = entries(repo.command(), commit)?;
    let of = |wanted: &dyn Fn(&Entry) -> bool| -> Vec<[&str; 2]> {
        let found = entries.iter().filter(|e| wanted(e));
        found.map(|e| [e.path.as_str(), e.id.as_str()]).collect()
    };
    let hash = canonical_hash(&serde_json::json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "toolchain": toolchain,
        "setup": setup,
        "manifests": of(&|e| !e.submodule && is_manifest(&e.path)),
        "submodules": of(&|e| e.submodule),
    }));
    Ok(hash[..KEY_LEN].to_string())
}

/// What `setup` works from: all files of `commit`, or those that match `globs` when the org policy
/// names them. An unsigned run needs no `setup` again while this stays the same.
///
/// The files that `setup` itself names count too, such as `scripts/setup.sh`. A glob that matches
/// nothing is likely a mistake, so then all files count.
pub(super) fn setup_inputs(
    repo: &Repo,
    commit: &str,
    setup: &[Vec<String>],
    globs: &[String],
) -> Result<String> {
    if globs.is_empty() {
        return tree_of(repo.command(), commit);
    }
    let entries = entries(repo.command(), commit)?;
    let mut used: BTreeMap<&str, &str> = BTreeMap::new();
    for glob in globs {
        let matcher = Glob::new(glob)
            .with_context(|| bad_glob(glob))?
            .compile_matcher();
        let mut found = entries
            .iter()
            .filter(|e| matcher.is_match(&e.path))
            .peekable();
        if found.peek().is_none() {
            return tree_of(repo.command(), commit);
        }
        used.extend(found.map(|e| (e.path.as_str(), e.id.as_str())));
    }
    let named: BTreeSet<String> = setup
        .iter()
        .flatten()
        .map(|word| plain_path(word))
        .collect();
    let named = entries.iter().filter(|e| named.contains(&e.path));
    used.extend(named.map(|e| (e.path.as_str(), e.id.as_str())));
    Ok(canonical_hash(&used))
}

/// What `setup` works with. While all of it stays the same, two commits get the same packages, so what
/// passed with the one can pass with the other.
///
/// [`setup_inputs`] is every file unless a policy says otherwise. That is right for running `setup`
/// once more, but no pass would ever count for a second commit. So these are the files that are known to
/// matter.
#[derive(Debug, Clone)]
pub(crate) struct MadeWith {
    toolchain: BTreeMap<String, String>,
    setup: Vec<Vec<String>>,
    /// `setup_inputs` of the policy.
    globs: GlobSet,
    /// The words of the commands, as paths.
    words: BTreeSet<String>,
}

impl MadeWith {
    pub fn new(
        toolchain: BTreeMap<String, String>,
        setup: &[Vec<String>],
        globs: &[String],
    ) -> Result<MadeWith> {
        let mut set = GlobSetBuilder::new();
        for glob in globs {
            set.add(Glob::new(glob).with_context(|| bad_glob(glob))?);
        }
        let words = setup.iter().flatten();
        let words = words
            .flat_map(|word| word.split(|c: char| c.is_whitespace() || "\"'`;|&()<>=".contains(c)));
        Ok(MadeWith {
            toolchain,
            setup: setup.to_vec(),
            globs: set.build()?,
            words: words.map(plain_path).collect(),
        })
    }

    /// Whether the content of the file at `path` can change what `setup` makes.
    pub fn reads(&self, path: &str) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        let runs = |program: &str| self.words.contains(program);
        !self.setup.is_empty()
            && (is_manifest(path)
                || name.ends_with(".patch")
                || self.names(path)
                || self.globs.is_match(path)
                || (runs("make")
                    && (name.to_lowercase().ends_with("makefile") || name.ends_with(".mk")))
                || (runs("just") && name.to_lowercase().ends_with("justfile"))
                || (runs("task") && name.to_lowercase().starts_with("taskfile."))
                || (runs("rake") && name == "Rakefile"))
    }

    /// Whether a command names `path`, from the root or from another folder that it goes to first.
    fn names(&self, path: &str) -> bool {
        let below = path.match_indices('/').map(|(at, _)| &path[at + 1..]);
        std::iter::once(path)
            .chain(below)
            .any(|end| self.words.contains(end))
    }

    /// The same for every commit that `setup` does the same for.
    pub fn id(&self, repo: &Repo, commit: &str) -> Result<String> {
        let entries = entries(repo.command(), commit)?;
        // `setup` can check submodules out.
        let used = entries.iter().filter(|e| match e.submodule {
            true => !self.setup.is_empty(),
            false => self.reads(&e.path),
        });
        let files: Vec<[&str; 2]> = used.map(|e| [e.path.as_str(), e.id.as_str()]).collect();
        Ok(canonical_hash(&(&self.toolchain, &self.setup, files)))
    }
}

/// A word of a command, as git writes paths.
fn plain_path(word: &str) -> String {
    let word = word.replace('\\', "/");
    let mut rest = word.as_str();
    while let Some(more) = rest.strip_prefix("./").or_else(|| rest.strip_prefix("../")) {
        rest = more;
    }
    rest.to_string()
}

fn bad_glob(glob: &str) -> String {
    format!("`setup_inputs` has the bad glob `{glob}`")
}

/// Remove worktree `key`, and the record of it in the repo whose git folder is `common_dir`.
pub(crate) fn remove(common_dir: &Path, home: &Path, key: &str) -> Result<()> {
    let dir = home.join(key);
    let _ = std::fs::remove_file(ready_file(home, key));
    // On Windows a file that was just in use can't be deleted for a moment.
    let mut wait = Duration::from_millis(20);
    for _ in 0..7 {
        if !dir.exists() {
            break;
        }
        // Not `git worktree remove`: on Windows it follows links to folders and empties those.
        if std::fs::remove_dir_all(&dir).is_err() {
            std::thread::sleep(wait);
            wait *= 2;
        }
    }
    worktree_record::forget(common_dir, &dir);
    if dir.exists() {
        bail!(
            "could not remove {}. Close the programs that use it, then run `preci clean`",
            dir.display()
        );
    }
    Ok(())
}

/// Exists once `setup` has finished in worktree `key`, and holds [`Ready`]. Its age is when the
/// worktree was last used.
fn ready_file(home: &Path, key: &str) -> PathBuf {
    home.join(format!("{key}.ready"))
}

/// What `setup` left in a worktree.
#[derive(Default, Serialize, Deserialize)]
struct Ready {
    /// The [`setup_inputs`] it ran for. `None` when it also made or changed files outside the
    /// package folders: those don't stay, so it has to make them again.
    setup_for: Option<String>,
    /// The package folders it filled, and the `.git` of the submodules it checked out.
    made: Vec<String>,
    /// When it ran in a new worktree: for which files, and what the package folders held then.
    #[serde(default)]
    clean: Option<Clean>,
}

#[derive(Serialize, Deserialize)]
struct Clean {
    /// The id of the commit's tree.
    files: String,
    /// See [`packages`].
    packages: String,
}

/// A checkout of one commit that no other run uses while this value lives.
pub(super) struct Worktree<'a> {
    repo: &'a Repo,
    home: PathBuf,
    key: String,
    commit: String,
    pub dir: PathBuf,
    /// Nothing ran in it yet.
    pub is_new: bool,
    /// See [`crate::pipeline::VerifiedAt::odd`].
    pub odd: BTreeMap<String, String>,
    ready: Ready,
    keep: Keep,
    _lock: LockFile,
}

impl<'a> Worktree<'a> {
    /// Check `commit` out in the worktree `key`, once no other run uses it. Of what earlier runs
    /// made, only what `keep` says stays, and nothing when `fresh`.
    pub async fn open(
        repo: &'a Repo,
        commit: &str,
        key: String,
        fresh: bool,
        keep: Keep,
    ) -> Result<Worktree<'a>> {
        let home = folder_of(repo)?;
        let lock = lock(&home, &key).await?;
        let dir = home.join(&key);
        let mut tree = Worktree {
            repo,
            home,
            key,
            commit: commit.to_string(),
            dir,
            is_new: false,
            odd: BTreeMap::new(),
            ready: Ready::default(),
            keep,
            _lock: lock,
        };
        let ready = std::fs::read_to_string(ready_file(&tree.home, &tree.key));
        if let Ok(ready) = ready
            && !fresh
            && let Ok(ready) = serde_json::from_str::<Ready>(&ready)
            && let Ok(odd) = check_out_keeping(&tree.dir, commit, keep, &ready.made)
        {
            tree.odd = odd;
            tree.ready = ready;
        } else {
            tree.start_over()?;
        }
        Ok(tree)
    }

    /// Replace this worktree with a new one, which nothing ran in.
    pub fn start_over(&mut self) -> Result<()> {
        remove(&self.repo.common_dir, &self.home, &self.key)?;
        let mut add = as_committed(self.repo.command());
        add.args(["worktree", "add", "--quiet", "--detach", "--force"]);
        checked(
            add.arg(&self.dir).arg(&self.commit),
            "make a clean copy of the commit",
        )?;
        self.odd = check_out(&self.dir, &self.commit)?;
        self.ready = Ready::default();
        self.is_new = true;
        Ok(())
    }

    /// Start over unless every package folder is as `setup` left it, in a new worktree and for the
    /// same files. No list says for certain what `setup` reads, and a check can write anywhere.
    pub fn only_from_setup(&mut self, setup: &[Vec<String>], files: &str) -> Result<()> {
        if self.is_new {
            return Ok(());
        }
        let expected = match &self.ready.clean {
            _ if setup.is_empty() => Some(contents(&self.dir, &[])),
            Some(clean) if clean.files == files => Some(Some(clean.packages.clone())),
            _ => None,
        };
        let usable = match expected.flatten() {
            Some(expected) => packages(&self.dir, &self.commit)?.is_some_and(|now| now == expected),
            None => false,
        };
        if usable { Ok(()) } else { self.start_over() }
    }

    /// Whether `setup` has to run before the checks can. `inputs` is from [`setup_inputs`].
    pub fn needs_setup(&self, inputs: &str) -> bool {
        self.ready.setup_for.as_deref() != Some(inputs)
            || !self.ready.made.iter().all(|p| self.dir.join(p).exists())
    }

    /// Until [`Worktree::keep`], a run that is killed leaves nothing that a later one would use.
    pub fn setup_starts(&self) {
        let _ = std::fs::remove_file(ready_file(&self.home, &self.key));
    }

    /// `setup` has just worked here, for `inputs`. `files` is the id of the commit's tree.
    pub fn setup_done(&mut self, inputs: String, files: &str) -> Result<()> {
        let mut made = Vec::new();
        let stays = only_packages(&self.dir, &self.commit, "", self.keep, &mut made)?
            && !changes(&self.dir, &self.commit, &self.odd)?.invalidates();
        // Only a signed run asks for the hash, and to read every package takes a while.
        let packages = match stays && self.is_new && self.keep == Keep::Packages {
            true => packages(&self.dir, &self.commit)?,
            false => None,
        };
        self.ready = Ready {
            setup_for: stays.then_some(inputs),
            made,
            clean: packages.map(|packages| Clean {
                files: files.to_string(),
                packages,
            }),
        };
        Ok(())
    }

    /// The checks start now. Until [`Worktree::keep`], the next run finds a copy without packages, and
    /// `setup` has to make them again: a check that failed can have left something in them that lets it
    /// pass the next time. Caches stay.
    pub fn checks_start(&self) {
        self.write(&Ready::default());
    }

    fn write(&self, ready: &Ready) {
        let ready = serde_json::to_string(ready).unwrap_or_default();
        let _ = std::fs::write(ready_file(&self.home, &self.key), ready);
    }

    /// Keep this worktree for later runs.
    pub fn keep(&self) {
        self.write(&self.ready);
    }

    /// Drop the oldest of the other worktrees.
    pub fn drop_old(&self) {
        let mut others: Vec<(std::time::SystemTime, String)> = keys(&self.home)
            .into_iter()
            .filter(|k| *k != self.key)
            // Not a folder that somebody else put there.
            .filter(|k| k.len() == KEY_LEN && k.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|k| {
                let used = std::fs::metadata(ready_file(&self.home, &k)).and_then(|m| m.modified());
                (used.unwrap_or(std::time::UNIX_EPOCH), k)
            })
            .collect();
        others.sort();
        others.reverse();
        for (_, key) in others.iter().skip(KEEP - 1) {
            if let Some(_lock) = lock_now(&self.home, key) {
                let _ = remove(&self.repo.common_dir, &self.home, key);
            }
        }
    }

    /// Take this worktree away, so that the next run starts over.
    pub fn discard(self) -> Result<()> {
        remove(&self.repo.common_dir, &self.home, &self.key)
    }
}

/// Make `dir` a clean checkout of `commit`. Returns [`crate::pipeline::VerifiedAt::odd`].
pub(crate) fn check_out(dir: &Path, commit: &str) -> Result<BTreeMap<String, String>> {
    check_out_keeping(dir, commit, Keep::Packages, &[])
}

/// `made` is [`Ready::made`]. A package folder that isn't in there is from a check, and a check that needs
/// it would pass here and nowhere else.
fn check_out_keeping(
    dir: &Path,
    commit: &str,
    keep: Keep,
    made: &[String],
) -> Result<BTreeMap<String, String>> {
    checked(
        git(dir).args(["checkout", "--quiet", "--detach", "--force", commit]),
        "check the commit out",
    )?;
    remove_untracked(dir, commit, "", keep, made)?;
    for (path, id) in submodules(dir, commit)? {
        settle_submodule(&dir.join(&path), &id, &format!("{path}/"), made)
            .with_context(|| format!("submodule {path}"))?;
    }
    // git trusts its index about which files it need not look at, and a check can have misled it.
    let left = differing(dir, commit)?;
    if left.is_empty() {
        return Ok(BTreeMap::new());
    }
    for name in &left {
        let _ = std::fs::remove_file(dir.join(name));
    }
    let mut cmd = git(dir);
    cmd.args(["checkout", "--quiet", "--force"])
        .args(["--ignore-skip-worktree-bits", "--pathspec-from-file=-"])
        .args(["--pathspec-file-nul", commit]);
    let left = left.join("\0");
    let out = cmd
        .held_output(Input::Bytes(left.as_bytes()))
        .context("could not start git")?;
    succeeded(&out, "restore the files of the commit")?;
    // Files that differ even now are written that way by git itself, such as one committed with
    // CRLF line ends that .gitattributes calls `text`.
    Ok(differing(dir, commit)?
        .into_iter()
        .map(|name| {
            let content = content_of(dir, &name);
            (name, content)
        })
        .collect())
}

/// What is in `dir` and not in `commit`, whatever any list of ignored files says: the package
/// folders, and everything else. A folder with nothing of the commit in it is one entry, with a `/`
/// at its end.
fn untracked(dir: &Path, commit: &str) -> Result<(Vec<String>, Vec<String>)> {
    let args = ["ls-files", "--others", "--directory", "-z"];
    let found = with_own_index(
        dir,
        commit,
        "list the files that are not in the commit",
        |run| run(&args),
    )?;
    Ok(names(&found).into_iter().partition(|name| {
        let folder = name.strip_suffix('/');
        folder.is_some_and(|f| PACKAGE_FOLDERS.contains(&f.rsplit('/').next().unwrap_or(f)))
            // A link leads to files that no key says anything about.
            && std::fs::symlink_metadata(dir.join(name.trim_end_matches('/')))
                .is_ok_and(|m| m.is_dir())
    }))
}

/// Whether the entry `name` of [`untracked`] is a folder with a [`CACHE_TAG`].
fn is_cache(dir: &Path, name: &str) -> bool {
    let Some(folder) = name.strip_suffix('/') else {
        return false;
    };
    let folder = dir.join(folder);
    let (tag, start) = CACHE_TAG;
    std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir())
        && std::fs::read(folder.join(tag)).is_ok_and(|text| text.starts_with(start))
}

/// Whether all that is in `dir` and not in `commit` stays there, submodules included: it is in
/// package folders, or in caches when `keep` says so. Adds those folders and the `.git` of each
/// submodule to `made`, with `prefix` before their names.
fn only_packages(
    dir: &Path,
    commit: &str,
    prefix: &str,
    keep: Keep,
    made: &mut Vec<String>,
) -> Result<bool> {
    let (mut packages, mut others) = untracked(dir, commit)?;
    // Those in submodules don't stay.
    if keep == Keep::Caches && prefix.is_empty() {
        packages.extend(others.extract_if(.., |name| is_cache(dir, name)));
    }
    made.extend(packages.iter().map(|name| format!("{prefix}{name}")));
    let mut only = others.is_empty();
    for (path, id) in submodules(dir, commit)? {
        let inner = dir.join(&path);
        if inner.join(".git").exists() {
            made.push(format!("{prefix}{path}/.git"));
            only &= only_packages(&inner, &id, &format!("{prefix}{path}/"), keep, made)?;
        }
    }
    Ok(only)
}

/// A hash of all that is in the package folders of `dir`, those in submodules included. `None` when
/// nobody can tell: a file can't be read, or a link leads to a folder somewhere else.
fn packages(dir: &Path, commit: &str) -> Result<Option<String>> {
    let mut made = Vec::new();
    only_packages(dir, commit, "", Keep::Packages, &mut made)?;
    // Submodules are compared with their commit.
    made.retain(|name| name.ends_with('/'));
    made.sort();
    Ok(contents(dir, &made))
}

/// A hash of everything in these folders of `dir`: names, kinds and contents.
fn contents(dir: &Path, folders: &[String]) -> Option<String> {
    let root = dir.canonicalize().ok()?;
    let mut waiting: Vec<PathBuf> = folders.iter().map(|name| dir.join(name)).collect();
    // Each entry with what is known without reading it.
    let mut found: Vec<(PathBuf, String)> = Vec::new();
    let mut files: Vec<usize> = Vec::new();
    while let Some(folder) = waiting.pop() {
        for entry in std::fs::read_dir(&folder).ok()? {
            let path = entry.ok()?.path();
            let meta = std::fs::symlink_metadata(&path).ok()?;
            let about = if meta.is_symlink() {
                let target = std::fs::read_link(&path).ok()?;
                match path.canonicalize() {
                    // What is there belongs to the commit or to a package folder.
                    Ok(real) if real.starts_with(&root) => {}
                    Ok(real) if real.is_file() => files.push(found.len()),
                    Ok(_) => return None,
                    Err(_) => {}
                }
                format!("link {target:?}")
            } else if meta.is_dir() {
                waiting.push(path.clone());
                "folder".to_string()
            } else if meta.is_file() {
                files.push(found.len());
                format!("file {}", mode(&meta))
            } else {
                return None;
            };
            found.push((path, about));
        }
    }
    let next = AtomicUsize::new(0);
    let read = || {
        let mut read = Vec::new();
        while let Some(&at) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            read.push((at, hash_of(&found[at].0)?));
        }
        Some(read)
    };
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let read: Option<Vec<_>> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..threads).map(|_| scope.spawn(read)).collect();
        all.into_iter().map(|one| one.join().ok()?).collect()
    });
    for (at, hash) in read?.into_iter().flatten() {
        found[at].1.push_str(&format!(" {hash}"));
    }
    found.sort();
    let mut all = Sha256::new();
    for (path, about) in &found {
        let name = path.strip_prefix(dir).ok()?.as_os_str().as_encoded_bytes();
        // With lengths, so that no name can stand for two entries.
        for part in [name, about.as_bytes()] {
            all.update((part.len() as u64).to_le_bytes());
            all.update(part);
        }
    }
    Some(hex::encode(all.finalize()))
}

#[cfg(unix)]
fn mode(meta: &std::fs::Metadata) -> u32 {
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions())
}

#[cfg(not(unix))]
fn mode(_: &std::fs::Metadata) -> u32 {
    0
}

fn hash_of(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hash = Sha256::new();
    let mut part = vec![0; 64 * 1024];
    loop {
        match file.read(&mut part).ok()? {
            0 => return Some(hex::encode(hash.finalize())),
            n => hash.update(&part[..n]),
        }
    }
}

/// `prefix`: what comes before the names in `made` of what is in `dir`.
fn remove_untracked(
    dir: &Path,
    commit: &str,
    prefix: &str,
    keep: Keep,
    made: &[String],
) -> Result<()> {
    let goes = || -> Result<Vec<String>> {
        let (packages, mut others) = untracked(dir, commit)?;
        others.retain(|name| keep == Keep::Packages || !is_cache(dir, name));
        let of_setup = |name: &String| made.contains(&format!("{prefix}{name}"));
        others.extend(packages.into_iter().filter(|name| !of_setup(name)));
        Ok(others)
    };
    let others = goes()?;
    if others.is_empty() {
        return Ok(());
    }
    for name in &others {
        remove_any(&dir.join(name.trim_end_matches('/')));
    }
    // A name that is not UTF-8, or a file that is in use.
    if let Some(name) = goes()?.first() {
        bail!("could not remove {name}");
    }
    Ok(())
}

/// Remove a file, a folder or a link, but not what a link leads to.
fn remove_any(path: &Path) {
    let is_folder = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    let _ = if is_folder {
        std::fs::remove_dir_all(path)
    } else {
        // On Windows a link to a folder is removed as a folder.
        std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))
    };
}

/// The submodules of `commit`, by path, with the commit each is pinned to.
fn submodules(dir: &Path, commit: &str) -> Result<Vec<(String, String)>> {
    let entries = entries(git(dir), commit)?.into_iter();
    let found = entries.filter(|e| e.submodule);
    Ok(found.map(|e| (e.path, e.id)).collect())
}

/// Remove what earlier runs left in the submodule in `dir`. An error when it can't be used: it is
/// at another commit than `id`, or something edited its files. Only a new worktree helps then,
/// because `git checkout` does not touch submodules.
fn settle_submodule(dir: &Path, id: &str, prefix: &str, made: &[String]) -> Result<()> {
    let is_folder = std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
    if !is_folder {
        bail!("its folder is gone");
    }
    if !dir.join(".git").exists() {
        // `setup` did not check it out. Then there is nothing in it.
        for entry in std::fs::read_dir(dir)?.flatten() {
            remove_any(&entry.path());
        }
        return match std::fs::read_dir(dir)?.next() {
            Some(_) => bail!("its folder could not be emptied"),
            None => Ok(()),
        };
    }
    if let Some(name) = edits_in_submodule(dir, id)?.first() {
        bail!("{name} was changed");
    }
    remove_untracked(dir, id, prefix, Keep::Packages, made)?;
    for (path, id) in submodules(dir, id)? {
        let inner = format!("{prefix}{path}/");
        settle_submodule(&dir.join(path), &id, &inner, made)?;
    }
    Ok(())
}

/// The files of the submodule in `dir` that are not as in its commit `id`, those of its own
/// submodules included. `.` when another commit is checked out. A submodule that is not checked out
/// has none.
fn edits_in_submodule(dir: &Path, id: &str) -> Result<Vec<String>> {
    if !dir.join(".git").exists() {
        return Ok(Vec::new());
    }
    let head = checked(
        git(dir).args(["rev-parse", "--verify", "HEAD"]),
        "tell which commit of a submodule is checked out",
    )?;
    if line(&head) != id {
        return Ok(vec![".".to_string()]);
    }
    let mut edits = Vec::new();
    for name in differing(dir, id)? {
        // git calls some files changed right after it wrote them, see [`check_out`].
        let mut show = git(dir);
        show.args(["cat-file", "--filters", &format!("{id}:{name}")]);
        let written = show
            .held_output(Input::Nothing)
            .context("could not start git")?;
        let same = written.status.success()
            && std::fs::read(dir.join(&name)).is_ok_and(|now| now == written.stdout);
        if !same {
            edits.push(name);
        }
    }
    for (path, id) in submodules(dir, id)? {
        let inner = edits_in_submodule(&dir.join(&path), &id)?;
        edits.extend(inner.into_iter().map(|name| format!("{path}/{name}")));
    }
    Ok(edits)
}

fn content_of(dir: &Path, name: &str) -> String {
    match std::fs::read(dir.join(name)) {
        Ok(bytes) => hex::encode(Sha256::digest(&bytes)),
        Err(_) => "absent".into(),
    }
}

/// The files in `dir` that are not as in `commit`. Every file is read. Submodules are left out, see
/// [`edits_in_submodule`].
fn differing(dir: &Path, commit: &str) -> Result<Vec<String>> {
    let found = with_own_index(dir, commit, "compare the files with the commit", |run| {
        // Fails when a file differs. The next command names those.
        run(&[
            "update-index",
            "-q",
            "--ignore-submodules",
            "--really-refresh",
        ])?;
        run(&["diff-files", "--ignore-submodules=all", "--name-only", "-z"])
    })?;
    Ok(names(&found))
}

/// Runs git with the arguments it is given.
type RunGit<'a> = &'a dyn Fn(&[&str]) -> Result<Output>;

/// The output of what `ask` runs in `dir`, with a new index of `commit`. The one that is there may
/// hold notes about files that need no look, or files that a check added.
fn with_own_index(
    dir: &Path,
    commit: &str,
    what: &str,
    ask: impl FnOnce(RunGit) -> Result<Output>,
) -> Result<Vec<u8>> {
    // Not in `dir`, where it would be one more file.
    let place = tempfile::tempdir().context("could not make a temporary folder")?;
    let index = place.path().join("index");
    let run = |args: &[&str]| -> Result<Output> {
        let mut cmd = git(dir);
        cmd.args(args).env("GIT_INDEX_FILE", &index);
        cmd.held_output(Input::Nothing)
            .context("could not start git")
    };
    succeeded(&run(&["read-tree", commit])?, what)?;
    let out = ask(&run)?;
    succeeded(&out, what)?;
    Ok(out.stdout)
}

/// How `dir` differs from the `commit` that was checked out in it.
pub(crate) fn changes(
    dir: &Path,
    commit: &str,
    odd: &BTreeMap<String, String>,
) -> Result<InputChanges> {
    let head = checked(
        git(dir).args(["rev-parse", "--verify", "HEAD"]),
        "tell which commit is checked out",
    )?;
    let head = line(&head);
    let mut tracked = differing(dir, commit)?;
    tracked.retain(|name| odd.get(name) != Some(&content_of(dir, name)));
    for (path, id) in submodules(dir, commit)? {
        let edits = edits_in_submodule(&dir.join(&path), &id)?.into_iter();
        tracked.extend(edits.map(|name| match name.as_str() {
            "." => path.clone(),
            _ => format!("{path}/{name}"),
        }));
    }
    Ok(InputChanges {
        head: (head != commit).then_some(head),
        tracked,
        ..InputChanges::default()
    })
}

/// The id of the files `commit` holds.
pub(super) fn tree_of(git: Command, commit: &str) -> Result<String> {
    let spec = format!("{commit}^{{tree}}");
    let out = checked(
        as_committed(git).args(["rev-parse", "--verify", &spec]),
        "tell which files the commit holds",
    )?;
    Ok(line(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder in `trees` for the repo at `owner`.
    fn folder(trees: &Path, owner: &Path) -> PathBuf {
        let dir = trees.join("0a1b2c3d");
        std::fs::create_dir_all(dir.join("key")).unwrap();
        std::fs::write(dir.join(OWNER), owner.as_os_str().as_encoded_bytes()).unwrap();
        dir
    }

    #[test]
    fn a_folder_that_a_run_uses_outlives_its_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp.path().join("trees"), &tmp.path().join("gone"));
        let lock = lock_now(&dir, "key").unwrap();
        remove_orphans(&tmp.path().join("trees"));
        assert!(dir.join("key").is_dir());
        drop(lock);
        remove_orphans(&tmp.path().join("trees"));
        assert!(!dir.exists());
    }

    // macOS refuses such names.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_repo_path_need_not_be_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
        std::fs::create_dir(&repo).unwrap();
        let dir = folder(&tmp.path().join("trees"), &repo);
        remove_orphans(&tmp.path().join("trees"));
        assert!(dir.is_dir());
    }
}
