//! A host's own bare copy of each repo, and a checkout-free worktree for each job.
//!
//! Commits come from people the operator may not know, so git gets no way to run anything of
//! theirs: no hooks, no filters (Git LFS is one: its files stay pointers), no fsmonitor, no
//! submodules. The config of the copy is written here for every job, because a check can reach the
//! copy, and it never comes from a remote. Only one branch and one ref are fetched, by names that
//! were checked, and always after `--`.

use preci_core::proc::adopt;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use preci_core::atomic;
use preci_core::git::Repo;
use preci_core::lock::LockFile;
use preci_core::proc::command;
use preci_core::repo_name::RepoName;

use super::{Refusal, short, short_hash};
// The operator's login can be in any variable: that of an SSH agent, a proxy, or one that their
// credential helper reads. So what talks to the remote gets the whole environment.
use crate::foreign::{git as git_with_login, hidden, hidden_in, with_settings};
use crate::verify::worktree;

/// The one ref that a laptop pushes for a host.
pub(super) fn host_ref(commit: &str) -> String {
    format!("refs/preci/host/{commit}")
}

/// A full, lower-case commit id. Everything else, such as an option or a path, is refused.
pub(super) fn is_commit(text: &str) -> bool {
    [40, 64].contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// No attribute of a commit may name a filter, a diff driver or a merge driver that the operator
/// has set up. This file outranks every `.gitattributes`.
const ATTRIBUTES: &str = "* !filter !diff !merge\n";

/// Where a repo is fetched from: its usual address, or what `--remote` says.
#[derive(Debug, Clone, Default)]
pub(super) struct Remotes(Vec<(RepoName, String)>);

impl Remotes {
    /// Each `given` is `owner/name=URL`.
    pub fn parse(given: &[String]) -> Result<Remotes> {
        let mut remotes = Vec::new();
        for text in given {
            let wrong = |why: &str| {
                anyhow!(
                    "`--remote {}` {why}. Write it like `--remote acme/web=git@github.com:acme/web.git`",
                    hidden(text).escape_debug()
                )
            };
            let (name, url) = text.split_once('=').ok_or_else(|| wrong("has no `=`"))?;
            let name =
                RepoName::parse(name).ok_or_else(|| wrong("does not start with a repo name"))?;
            if url.is_empty() || url.starts_with('-') || url.contains("::") {
                return Err(wrong("has no address that preci fetches from"));
            }
            if has_password(url) {
                return Err(wrong(
                    "has a password in it, which other programs on this computer could read. Leave it out and use git's credential helper",
                ));
            }
            remotes.push((name, url.to_string()));
        }
        Ok(Remotes(remotes))
    }

    fn address(&self, repo: &RepoName) -> String {
        let own = self.0.iter().rev().find(|(name, _)| name == repo);
        own.map_or_else(|| usual_address(repo), |(_, url)| url.clone())
    }
}

fn usual_address(repo: &RepoName) -> String {
    format!("https://{repo}.git")
}

fn has_password(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.password().is_some() || (u.scheme().starts_with("http") && !u.username().is_empty())
    })
}

/// A commit of one job, fetched and ready to look at. Its files are not checked out here.
pub(super) struct Seat {
    /// The mirror, with an empty worktree whose `HEAD` is the commit.
    pub repo: Repo,
    home: PathBuf,
    key: String,
}

impl Drop for Seat {
    /// However the job ended, nothing of it stays for the next one. Worktrees of other jobs that
    /// still run are locked, so they are left alone.
    fn drop(&mut self) {
        let _ = worktree::remove(&self.repo.common_dir, &self.home, &self.key);
        let _ = worktree::clean(&self.repo);
    }
}

/// The worktree of job runner `slot`. Names with `base-` are left alone by the clean-up of other
/// runs.
fn seat_name(slot: usize) -> String {
    format!("base-job-{slot}")
}

/// Remove what jobs left behind in every mirror: a file was still in use, or a job ended while git
/// made its seat. Call it while `slot` has no job. Of the seats only its own goes, since other
/// slots' may be in use. A check's folder goes unless a run holds its lock. What can't be removed
/// now is tried next time.
pub(super) fn sweep(folder: &Path, slot: usize) {
    let key = seat_name(slot);
    let mirrors = std::fs::read_dir(folder.join("mirrors"));
    for dir in mirrors.into_iter().flatten().flatten().map(|e| e.path()) {
        // Beside a mirror are its lock and, for a moment, a new repo that its settings come from.
        if dir.extension().is_some() || !dir.is_dir() {
            continue;
        }
        let Some(home) = worktree::left_in(&dir) else {
            continue;
        };
        if home.join(&key).exists() {
            let _ = worktree::remove(&dir, &home, &key);
        }
        worktree::clean_in(&dir, &home);
    }
}

/// Bring the mirror of `name` up to date and make a seat for `commit`. `slot` is the number of the
/// job runner: no two that run at once have the same.
///
/// The inner error is for the one who asked: this commit can't be had. The outer one is a problem
/// of this host.
pub(super) async fn fetch(
    folder: &Path,
    remotes: &Remotes,
    name: &RepoName,
    commit: &str,
    slot: usize,
) -> Result<std::result::Result<Seat, Refusal>> {
    if !is_commit(commit) {
        return Ok(Err(Refusal(
            "the server offered something that is not a full commit id".into(),
        )));
    }
    let dir = folder.join("mirrors").join(short_hash(&name.to_string()));
    std::fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
    let _lock = locked(&dir.with_extension("lock")).await?;
    clear_locks(&dir).await?;
    prepare(&dir, name, commit.len()).await?;

    let address = remotes.address(name);
    let refused = |what: &str, why: String| {
        Ok(Err(Refusal(format!(
            "the build host could not {what} of {name}: {why}"
        ))))
    };
    let branch = match default_branch(&dir, &address).await? {
        Ok(branch) => branch,
        Err(why) => return refused("ask for the default branch", why),
    };
    let own = host_ref(commit);
    let base = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let sent = format!("+{own}:{own}");
    for (spec, what) in [
        (base, "fetch the default branch"),
        (sent, "fetch the pushed commit"),
    ] {
        let mut cmd = git_with_login(&dir);
        cmd.args(["fetch", "--quiet", "--no-tags", "--no-recurse-submodules"])
            .args(["--no-write-fetch-head", "--", &address, &spec]);
        if let Err(why) = output(cmd).await? {
            return refused(what, why);
        }
    }
    let mut cmd = git(&dir);
    cmd.args(["symbolic-ref", "refs/remotes/origin/HEAD"])
        .arg(format!("refs/remotes/origin/{branch}"));
    must(cmd, "note the default branch").await?;

    // The remote chose what it sent under that name.
    let mut cmd = git(&dir);
    cmd.args(["rev-parse", "--verify", "--end-of-options"])
        .arg(format!("{own}^{{commit}}"));
    let found = must(cmd, "read the pushed commit").await?;
    if found != commit {
        return refused(
            "use the pushed commit",
            format!("the remote has {} under {own}", short(&found)),
        );
    }

    let home = worktree::folder_for(&dir)?;
    // What a crash left behind under this name goes first.
    let key = seat_name(slot);
    worktree::remove(&dir, &home, &key)?;
    let seat = home.join(&key);
    let mut cmd = git(&dir);
    cmd.args(["worktree", "add", "--quiet", "--no-checkout", "--detach"])
        .args(["--force", "--"])
        .arg(&seat)
        .arg(commit);
    must(cmd, "make a worktree").await?;
    let seat = Seat {
        repo: Repo::discover(&seat)?.context("git does not know its own worktree")?,
        home,
        key,
    };
    if seat.repo.common_dir.canonicalize()? != dir.canonicalize()? || seat.repo.head()? != commit {
        bail!("git found another repo than {}", dir.display());
    }
    // The worktree keeps the commit from here on.
    let mut cmd = git(&dir);
    cmd.args(["update-ref", "-d", &own]);
    must(cmd, "drop the pushed ref").await?;
    Ok(Ok(seat))
}

/// What can make git read its settings, commits or files from somewhere else. The copy has none of
/// it by itself.
const DETOURS: &[&str] = &[
    "config.worktree",
    "commondir",
    "gitdir",
    "shallow",
    "info/grafts",
    "objects/info/alternates",
    "objects/info/http-alternates",
    "refs/replace",
];

/// Make `dir` a bare repo whose settings are only those from here, whatever a check did to them.
/// Its objects are not checked: see the docs on what a host is not.
async fn prepare(dir: &Path, name: &RepoName, id_len: usize) -> Result<()> {
    // git writes `HEAD` before it makes `objects`, so a `git init` that was killed can leave either.
    let whole =
        dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir();
    if !whole {
        init(dir, id_len).await?;
        // For people who look into the folder.
        std::fs::write(dir.join("description"), format!("{name}\n"))?;
    }
    // What git itself writes for a new repo on this computer.
    let new = dir.with_extension("new");
    take_away(&new)?;
    init(&new, id_len).await?;
    let mut config = std::fs::read_to_string(new.join("config"))?;
    let head = std::fs::read_to_string(new.join("HEAD"))?;
    take_away(&new)?;
    // The address is not used to fetch. It says which repo this is, without anyone's login.
    config.push_str(&format!(
        "[core]\n\thooksPath = /dev/null\n\tfsmonitor = false\n\tlongpaths = true\n\
         [submodule]\n\trecurse = false\n[gc]\n\tauto = 0\n[remote \"origin\"]\n\turl = {}\n",
        usual_address(name)
    ));
    put(&dir.join("config"), &config)?;
    put(&dir.join("HEAD"), &head)?;
    put(&dir.join("info").join("attributes"), ATTRIBUTES)?;
    for name in DETOURS {
        take_away(&dir.join(name))?;
    }
    // Those that were packed.
    let mut cmd = git(dir);
    cmd.args(["for-each-ref", "--format=%(refname)", "refs/replace"]);
    for name in must(cmd, "look for replaced commits").await?.lines() {
        let mut cmd = git(dir);
        cmd.args(["update-ref", "-d", name]);
        must(cmd, "remove a replaced commit").await?;
    }
    Ok(())
}

/// How long a lock file has to stay the same before its writer counts as gone.
const LOCK_IS_LEFT: Duration = Duration::from_secs(1);

/// Remove the lock files of git that a killed git left in the mirror. A job that is cancelled ends
/// its git at any moment, and git then refuses to write that file ever after.
///
/// The caller holds preci's own lock on the mirror, so no other job fetches. A check of another
/// job may still write here for an instant. That lock is gone, or another one, after the wait.
async fn clear_locks(dir: &Path) -> Result<()> {
    let found = git_locks(dir);
    if found.is_empty() {
        return Ok(());
    }
    tokio::time::sleep(LOCK_IS_LEFT).await;
    let now = git_locks(dir);
    for (path, _) in found.iter().filter(|lock| now.contains(lock)) {
        take_away(path)?;
    }
    Ok(())
}

/// The lock files of git in a mirror, each with the time it was written. Links are not followed.
/// Left out are the seats of other jobs, and the loose objects, which git writes without a lock.
fn git_locks(dir: &Path) -> Vec<(PathBuf, Option<SystemTime>)> {
    let mut locks = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            if path.extension().is_some_and(|e| e == "lock") {
                let written = std::fs::symlink_metadata(&path).and_then(|m| m.modified());
                locks.push((path, written.ok()));
            } else if entry.file_type().is_ok_and(|t| t.is_dir())
                && !(folder == dir && name == "worktrees")
                && !(folder == dir.join("objects") && name.len() == 2)
            {
                folders.push(path);
            }
        }
    }
    locks
}

async fn init(dir: &Path, id_len: usize) -> Result<()> {
    let format = if id_len == 64 { "sha256" } else { "sha1" };
    let mut cmd = plain_git();
    // The copy keeps its format when a newer git prefers another one.
    cmd.env("GIT_DEFAULT_REF_FORMAT", "files")
        .args(["init", "--quiet", "--bare", "--template="])
        .arg(format!("--object-format={format}"))
        .arg("--")
        .arg(dir);
    must(cmd, "create the copy of the repo").await.map(drop)
}

/// Make `path` a file with this text. Does nothing when it is one, since other jobs read it.
fn put(path: &Path, text: &str) -> Result<()> {
    let is_file = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    if is_file && std::fs::read(path).is_ok_and(|found| found == text.as_bytes()) {
        return Ok(());
    }
    if !is_file {
        take_away(path)?;
    }
    atomic::write(path, text).with_context(|| format!("could not write {}", path.display()))
}

/// Remove a file, a link itself, or a folder with all that is in it.
fn take_away(path: &Path) -> Result<()> {
    // On Windows a file that a killed git had open can't be deleted for a moment.
    let mut wait = Duration::from_millis(20);
    loop {
        let gone = match std::fs::symlink_metadata(path) {
            Err(e) => Err(e),
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
            // On Windows a link to a folder is removed like a folder.
            Ok(_) => std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path)),
        };
        match gone {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                if wait > Duration::from_millis(500) {
                    return Err(e).with_context(|| format!("could not remove {}", path.display()));
                }
            }
            _ => return Ok(()),
        }
        std::thread::sleep(wait);
        wait *= 2;
    }
}

/// The name of the remote's default branch.
async fn default_branch(dir: &Path, address: &str) -> Result<std::result::Result<String, String>> {
    let mut cmd = git_with_login(dir);
    cmd.args(["ls-remote", "--symref", "--", address, "HEAD"]);
    let said = match output(cmd).await? {
        Ok(said) => said,
        Err(why) => return Ok(Err(why)),
    };
    let branch = said.lines().find_map(|line| {
        let full = line.strip_prefix("ref: ")?.strip_suffix("\tHEAD")?;
        full.strip_prefix("refs/heads/")
    });
    let Some(branch) = branch.filter(|b| *b != "HEAD") else {
        return Ok(Err("it has none".into()));
    };
    // Also refuses `*` and `:`, which mean something in a refspec.
    let mut cmd = git(dir);
    cmd.args(["check-ref-format", &format!("refs/heads/{branch}")]);
    Ok(match output(cmd).await? {
        Ok(_) => Ok(branch.to_string()),
        Err(_) => Err("its name is not one that git allows".into()),
    })
}

/// git with no more of this process's environment than a check gets.
fn plain_git() -> Command {
    let mut cmd = command("git");
    cmd.env_clear().envs(super::env::for_checks());
    with_settings(cmd)
}

fn git(dir: &Path) -> Command {
    let mut cmd = plain_git();
    cmd.arg("--git-dir").arg(dir);
    cmd
}

/// Run git to its end. Dropping the future ends git. The inner error is what git said.
pub(super) async fn output(cmd: Command) -> Result<std::result::Result<String, String>> {
    let mut cmd = tokio::process::Command::from(cmd);
    let why = "could not start git. Install git, then run `git --version`";
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context(why)?;
    let held = child.id().map(adopt);
    let out = child.wait_with_output().await.context(why)?;
    if held.is_some_and(|held| held.never_ran()) {
        bail!("git, or a program that it started, never started, and preci ended it. Try again.");
    }
    if out.status.success() {
        return Ok(Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()));
    }
    Ok(Err(hidden_in(&String::from_utf8_lossy(&out.stderr))))
}

async fn must(cmd: Command, what: &str) -> Result<String> {
    match output(cmd).await? {
        Ok(said) => Ok(said),
        Err(why) => bail!("git could not {what}: {why}"),
    }
}

async fn locked(path: &Path) -> Result<LockFile> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    let file = LockFile::new(file);
    // Not a blocking wait: the job can be cancelled meanwhile.
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(std::fs::TryLockError::Error(e)) => {
                bail!("could not lock {}: {e}", path.display())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_full_commit_ids_are_commits() {
        assert!(is_commit(&"a1".repeat(20)));
        assert!(is_commit(&"0f".repeat(32)));
        for text in ["", "main", "--upload-pack=x", "../../x"] {
            assert!(!is_commit(text), "{text}");
        }
        assert!(!is_commit(&"A1".repeat(20)));
        assert!(!is_commit(&format!("{}\n", "a1".repeat(20))));
    }

    /// An ended git says nothing, and an empty answer of git would be taken for a refusal.
    #[tokio::test]
    async fn a_git_that_never_starts_is_an_error_of_its_own() {
        #[cfg(windows)]
        let frozen = {
            use std::os::windows::process::CommandExt;
            let mut cmd = command("git");
            // CREATE_SUSPENDED: no processor time, and the only thread waits.
            cmd.arg("--version").creation_flags(0x4);
            cmd
        };
        #[cfg(unix)]
        let frozen = {
            let mut cmd = command("/bin/sh");
            cmd.args(["-c", "kill -STOP $$"]);
            cmd
        };
        let why = output(frozen).await.unwrap_err().to_string();
        assert!(why.contains("never started"), "{why}");
    }

    #[tokio::test]
    async fn only_a_lock_that_nobody_writes_any_more_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for folder in ["refs/heads", "objects/info", "worktrees/base-job-1"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
        }
        let left = ["config.lock", "refs/heads/a.lock", "objects/info/b.lock"];
        // The seat of a job that still runs, and a file that is no lock.
        let kept = ["worktrees/base-job-1/index.lock", "refs/heads/a"];
        for name in left.iter().chain(&kept).chain(&["packed-refs.lock"]) {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let in_use = async {
            tokio::time::sleep(LOCK_IS_LEFT / 2).await;
            std::fs::remove_file(dir.join("packed-refs.lock")).unwrap();
            std::fs::write(dir.join("packed-refs.lock"), "another").unwrap();
        };
        let (cleared, ()) = tokio::join!(clear_locks(dir), in_use);
        cleared.unwrap();
        for name in left {
            assert!(!dir.join(name).exists(), "{name}");
        }
        for name in kept.iter().chain(&["packed-refs.lock"]) {
            assert!(dir.join(name).exists(), "{name}");
        }
    }

    #[test]
    fn remotes_are_addresses_without_a_password() {
        let one = |text: &str| Remotes::parse(&[text.to_string()]);
        let web = RepoName::parse("acme/web").unwrap();
        let given = one("acme/web=git@github.com:acme/web.git").unwrap();
        assert_eq!(given.address(&web), "git@github.com:acme/web.git");
        let other = RepoName::parse("acme/api").unwrap();
        assert_eq!(given.address(&other), "https://github.com/acme/api.git");
        for bad in [
            "acme/web",
            "acme=https://x.test/y",
            "acme/web=--upload-pack=x",
            "acme/web=ext::sh -c x",
            "acme/web=https://me:hunter2@x.test/y",
            "acme/web=https://hunter2@x.test/y",
        ] {
            let e = one(bad).unwrap_err().to_string();
            assert!(!e.contains("hunter2"), "{e}");
        }
    }
}
