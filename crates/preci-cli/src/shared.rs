//! The copy of a central repo with shared checks (`shared:` in `.preci.yml`).
//!
//! `<config dir>/preci/shared/<hash of the name>/` holds `repo.git`, a bare repo that is only ever
//! fetched into, and `state.json` with the policy files of the version in use. Nothing is checked
//! out, so nothing of that repo gets a file name, a filter or a hook on this computer.
//!
//! A look at the central repo happens at a run, at most every [`KEEP`], and takes at most
//! [`LIMIT`]. A new version is used only when it can be: it has to be readable, and its history has
//! to continue the one in use. An owner who gives up a name leaves it to anyone, and the first
//! thing a stranger would do is turn checks off.

use std::collections::BTreeMap;
use std::fs::{OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use preci_client::state::{Saved, read_json, state_dir};
use preci_core::git::Repo;
use preci_core::lock::LockFile;
use preci_core::policy::{PolicySet, is_policy_file};
use preci_core::proc::command;
use preci_core::repo_name::RepoName;
use preci_when::When;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::foreign::{git, hidden_in, with_settings};

/// How long a look at the central repo is good for.
pub(crate) const KEEP: Duration = Duration::from_secs(5 * 60);
/// How long one look may take, whatever it finds.
pub(crate) const LIMIT: Duration = Duration::from_secs(10);
/// What one fetch may add to the copy.
const MAX_FETCH: u64 = 50 * 1024 * 1024;
const MAX_FILE: u64 = 256 * 1024;
const MAX_FILES: usize = 1000;
const MAX_TOTAL: u64 = 4 * 1024 * 1024;

const FETCHED: &str = "refs/preci/fetched";
const IN_USE: &str = "refs/preci/in-use";

/// What this computer knows about one central repo.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// For people who look into the folder.
    repo: String,
    copy: Option<Copy>,
    /// The last look, whether or not it worked. Unix seconds, like `seen_at`.
    looked_at: i64,
    /// Why the last look found nothing.
    unreachable: Option<String>,
    /// The newest version can't be used.
    broken: Option<Broken>,
    /// A version whose history doesn't continue the one in use. It waits for a person.
    replaced: Option<String>,
    /// The last version of another history that a person agreed to: when, which, how.
    #[serde(skip_serializing_if = "Option::is_none")]
    accepted: Option<(String, String, crate::given::Via)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Broken {
    commit: String,
    why: String,
}

/// The version in use.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Copy {
    pub commit: String,
    /// The policy files, by path.
    pub files: BTreeMap<String, String>,
    /// When it was last known to be the newest version that can be used.
    seen_at: i64,
}

impl Copy {
    pub fn short(&self) -> &str {
        short(&self.commit)
    }
}

/// The shared checks to use now.
#[derive(Debug, Clone)]
pub(crate) struct Current {
    /// `Err` says why there is no copy, and ends in a command.
    pub copy: Result<Copy, String>,
    /// False when the central repo may have a newer version.
    pub newest: bool,
    pub notes: Vec<String>,
    /// That the copy may be an old one, with its age: one short line that ends in a command.
    pub old: Option<String>,
}

/// The checks that `name` shares, after a look at the repo if the last one is too long ago.
/// `repo` is the repo that uses them.
pub(crate) fn current(name: &RepoName, repo: &Repo) -> Current {
    look(name, repo, KEEP)
}

/// [`current`], and always look.
pub(crate) fn current_now(name: &RepoName, repo: &Repo) -> Current {
    look(name, repo, Duration::ZERO)
}

fn look(name: &RepoName, repo: &Repo, keep: Duration) -> Current {
    let state = match dir_of(name) {
        Ok(dir) => refreshed(&dir, name, repo, keep),
        Err(e) => State {
            unreachable: Some(format!("{e:#}")),
            ..State::default()
        },
    };
    describe(name, state)
}

/// A version that waits for a person because its history is another one, with the version in use.
pub(crate) struct Replaced {
    pub from: String,
    pub to: String,
}

pub(crate) fn replaced(name: &RepoName) -> Option<Replaced> {
    let state = load(&dir_of(name).ok()?);
    Some(Replaced {
        from: state.copy?.commit,
        to: state.replaced?,
    })
}

/// Use the version that [`replaced`] named. Only for a person who said so.
pub(crate) fn accept(name: &RepoName, to: &str, via: crate::given::Via) -> Result<()> {
    let dir = dir_of(name)?;
    let _lock = locked(&dir, Instant::now() + LIMIT)?;
    let mut state = load(&dir);
    if state.replaced.as_deref() != Some(to) {
        bail!("{name} changed meanwhile. Run `preci approve policy` again");
    }
    take(&dir, &mut state, to)?;
    state.replaced = None;
    state.accepted = Some((crate::approvals::now(), to.to_string(), via));
    save(&dir, &state)
}

/// When a person agreed to another history of `name`, to which version and how.
pub(crate) fn accepted(name: &RepoName) -> Option<(String, String, crate::given::Via)> {
    load(&dir_of(name).ok()?).accepted
}

/// The version of `name` in use.
pub(crate) fn in_use(name: &RepoName) -> Option<String> {
    Some(load(&dir_of(name).ok()?).copy?.commit)
}

/// Who made this version of `name`, and when: `"Ana" on 2026-12-20`.
pub(crate) fn author(name: &RepoName, commit: &str) -> Option<String> {
    author_of(git(&dir_of(name).ok()?.join("repo.git")), commit, None)
}

/// The same for the last change of `path` up to `commit`, with a git that knows the repo.
pub(crate) fn author_of(mut git: Command, commit: &str, path: Option<&str>) -> Option<String> {
    git.args([
        "log",
        "-1",
        "--format=%cs %an",
        "--end-of-options",
        commit,
        "--",
    ]);
    let said = said(git.args(path)).ok()?;
    let (day, name) = said.trim().split_once(' ')?;
    let name: String = name.chars().take(40).collect();
    Some(format!("{name:?} on {day}"))
}

/// Delete the copy. One that waits for a person because of another history stays: without it,
/// nobody would ever be asked.
pub(crate) fn forget(name: &RepoName) -> Result<()> {
    let dir = dir_of(name)?;
    if !dir.exists() || load(&dir).replaced.is_some() {
        return Ok(());
    }
    std::fs::remove_dir_all(&dir).map_err(|e| {
        anyhow!(
            "could not delete the copy in {}: {e}. Delete that folder, then run `preci add`",
            dir.display()
        )
    })
}

/// How long a copy stays that no repo asks for.
const UNUSED: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Delete the copies that no repo on this computer has used for [`UNUSED`], and name their repos.
/// One that waits for a person stays, as in [`forget`].
pub(crate) fn forget_unused() -> Result<Vec<String>> {
    let Some(state) = state_dir() else {
        return Ok(Vec::new());
    };
    let mut gone = Vec::new();
    for entry in std::fs::read_dir(state.join("shared"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let dir = entry.path();
        let state = load(&dir);
        // Without a date it is not known to be old.
        let known = state.looked_at > 0 && now() > state.looked_at;
        if !known || !is_due(&state, UNUSED) || state.replaced.is_some() {
            continue;
        }
        std::fs::remove_dir_all(&dir).map_err(|e| {
            anyhow!(
                "could not delete the old copy of shared checks in {}: {e}",
                dir.display()
            )
        })?;
        gone.push(state.repo);
    }
    Ok(gone)
}

/// The address of `name` that is reached like `origin` of `repo`.
pub(crate) fn address(name: &RepoName, repo: &Repo) -> String {
    addresses(name, origin_url(repo).as_deref()).swap_remove(0)
}

fn dir_of(name: &RepoName) -> Result<PathBuf> {
    let state = state_dir().ok_or_else(|| {
        anyhow!("this account has no config folder. Set HOME (APPDATA on Windows), then run `preci doctor`")
    })?;
    let hash = hex::encode(Sha256::digest(name.to_string().as_bytes()));
    Ok(state.join("shared").join(&hash[..12]))
}

/// Whether this computer has a copy of the checks of `name`, for any repo.
pub(crate) fn used_before(name: &RepoName) -> bool {
    dir_of(name).is_ok_and(|dir| load(&dir).copy.is_some())
}

fn load(dir: &Path) -> State {
    match read_json(&dir.join("state.json")) {
        Saved::Found(state) => state,
        Saved::Missing | Saved::Damaged => State::default(),
    }
}

fn save(dir: &Path, state: &State) -> Result<()> {
    let path = dir.join("state.json");
    preci_core::atomic::write(&path, serde_json::to_vec_pretty(state)?).map_err(|e| {
        anyhow!(
            "could not write {}: {e}. Check that the folder is writable, then run `preci doctor`",
            path.display()
        )
    })
}

pub(crate) fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

fn is_due(state: &State, keep: Duration) -> bool {
    // A clock that was set back must not keep the copy for ever.
    let age = now() - state.looked_at;
    age < 0 || age >= i64::try_from(keep.as_secs()).unwrap_or(i64::MAX)
}

fn refreshed(dir: &Path, name: &RepoName, repo: &Repo, keep: Duration) -> State {
    let state = load(dir);
    if !is_due(&state, keep) {
        return state;
    }
    let until = Instant::now() + LIMIT;
    let _lock = match locked(dir, until) {
        Ok(lock) => lock,
        Err(e) => {
            // Another preci may be looking right now, and may have found something.
            let mut state = load(dir);
            if is_due(&state, KEEP) {
                state.unreachable = Some(format!("{e:#}"));
            }
            return state;
        }
    };
    let mut state = load(dir);
    if keep > Duration::ZERO && !is_due(&state, keep) {
        return state;
    }
    state.repo = name.to_string();
    let found = fetch(dir, name, repo, state.copy.is_none(), until);
    state.looked_at = now();
    state.unreachable = None;
    match found {
        Err(e) => state.unreachable = Some(format!("{e:#}")),
        Ok(commit) => {
            if let Err(e) = consider(dir, &mut state, &commit) {
                state.unreachable = Some(format!("{e:#}"));
            }
        }
    }
    if let Err(e) = save(dir, &state) {
        state.unreachable.get_or_insert(format!("{e:#}"));
    }
    state
}

/// Decide what the newest version `commit` means for the one in use.
fn consider(dir: &Path, state: &mut State, commit: &str) -> Result<()> {
    if let Some(copy) = &mut state.copy {
        if copy.commit == commit {
            copy.seen_at = now();
            (state.broken, state.replaced) = (None, None);
            return Ok(());
        }
        let mut cmd = git(dir.join("repo.git").as_path());
        cmd.args(["merge-base", "--is-ancestor", &copy.commit, commit]);
        let continues = cmd.stdin(Stdio::null()).output()?.status.success();
        if !continues {
            state.replaced = Some(commit.to_string());
            return Ok(());
        }
    }
    state.replaced = None;
    if state.broken.as_ref().is_some_and(|b| b.commit == commit) {
        return Ok(());
    }
    if let Err(e) = take(dir, state, commit) {
        state.broken = Some(Broken {
            commit: commit.to_string(),
            why: format!("{e:#}"),
        });
    }
    Ok(())
}

/// Make `commit` the version in use, if its files are a policy without mistakes.
fn take(dir: &Path, state: &mut State, commit: &str) -> Result<()> {
    let files = policy_files(dir, commit)?;
    let set = PolicySet::from_files(&files).map_err(|e| anyhow!("{e}"))?;
    let mut problems = set.problems();
    problems.extend(set.bad_conditions(|when| When::parse(when).err().map(|e| e.to_string())));
    if !problems.is_empty() {
        bail!("{}", problems.join("\n"));
    }
    let mut cmd = git(dir.join("repo.git").as_path());
    // So that the history can be compared next time.
    cmd.args(["update-ref", IN_USE, commit]);
    said(&mut cmd)?;
    state.broken = None;
    state.copy = Some(Copy {
        commit: commit.to_string(),
        files,
        seen_at: now(),
    });
    Ok(())
}

// ---- reading ----------------------------------------------------------------------------------

/// The policy files of `commit`, straight from git's objects.
fn policy_files(dir: &Path, commit: &str) -> Result<BTreeMap<String, String>> {
    let repo = dir.join("repo.git");
    let mut cmd = git(&repo);
    cmd.args(["ls-tree", "-r", "-l", "-z", "--full-tree", commit]);
    let tree = said(&mut cmd)?;
    let mut wanted: Vec<(String, String)> = Vec::new();
    let mut total = 0;
    for entry in tree.split('\0').filter(|entry| !entry.is_empty()) {
        // `<mode> <type> <id> <size>`, a tab and the path.
        let Some((about, path)) = entry.split_once('\t') else {
            continue;
        };
        let about: Vec<&str> = about.split_whitespace().collect();
        let [mode, _, id, size] = about[..] else {
            continue;
        };
        let policy = is_policy_file(path);
        let shown = path.escape_debug();
        if matches!(mode, "120000" | "160000") {
            let in_policy_folder = matches!(path.split('/').next(), Some("teams" | "repos"));
            if policy || in_policy_folder {
                bail!(
                    "{shown} is a link or a submodule. Replace it with the files themselves, then run `preci policy check`."
                );
            }
            continue;
        }
        if !policy {
            continue;
        }
        let size: u64 = size.parse().unwrap_or(u64::MAX);
        total = size.saturating_add(total);
        if size > MAX_FILE || total > MAX_TOTAL || wanted.len() >= MAX_FILES {
            bail!(
                "its policy files are too large for preci, which stops at {shown}. Make them smaller, then run `preci policy check`."
            );
        }
        wanted.push((path.to_string(), id.to_string()));
    }
    let mut blobs = read_blobs(git(&repo), wanted.iter().map(|(_, id)| id.as_str()))?.into_iter();
    let mut files = BTreeMap::new();
    for (path, _) in wanted {
        let text = blobs.next().and_then(|blob| String::from_utf8(blob).ok());
        let Some(text) = text else {
            bail!(
                "{} is not UTF-8 text. Save it as UTF-8, then run `preci policy check`.",
                path.escape_debug()
            );
        };
        files.insert(path, text);
    }
    Ok(files)
}

/// The blobs with these ids, in the same order, from one git.
pub(crate) fn read_blobs<'a>(
    mut git: Command,
    ids: impl Iterator<Item = &'a str>,
) -> Result<Vec<Vec<u8>>> {
    let ids: Vec<&str> = ids.collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = git
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take();
    let list = ids.join("\n") + "\n";
    // git answers while it still reads, so writing and reading can't take turns.
    let writer = std::thread::spawn(move || {
        if let Some(stdin) = &mut stdin {
            let _ = stdin.write_all(list.as_bytes());
        }
    });
    let out = child.wait_with_output()?.stdout;
    let _ = writer.join();
    let mut rest = out.as_slice();
    let mut blobs = Vec::new();
    for id in ids {
        // `<id> blob <size>`, a line end, the bytes and another line end.
        let unreadable = || anyhow!("git could not read the file {id} of the copy");
        let end = rest
            .iter()
            .position(|b| *b == b'\n')
            .ok_or_else(unreadable)?;
        let head = String::from_utf8_lossy(&rest[..end]);
        let size: usize = head
            .strip_prefix(&format!("{id} blob "))
            .and_then(|size| size.parse().ok())
            .ok_or_else(unreadable)?;
        rest = &rest[end + 1..];
        if rest.len() < size + 1 {
            return Err(unreadable());
        }
        blobs.push(rest[..size].to_vec());
        rest = &rest[size + 1..];
    }
    Ok(blobs)
}

/// What a quick, local git command prints.
fn said(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| anyhow!("could not start git: {e}. Install git, then run `git --version`"))?;
    if !out.status.success() {
        bail!("{}", hidden_in(&String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

// ---- fetching ---------------------------------------------------------------------------------

/// Fetch the tip of the default branch, and return its commit.
fn fetch(dir: &Path, name: &RepoName, repo: &Repo, first: bool, until: Instant) -> Result<String> {
    let bare = dir.join("repo.git");
    if !bare.join("HEAD").is_file() {
        let mut cmd = with_settings(command("git"));
        cmd.args(["init", "--quiet", "--bare", "--template=", "--"]);
        said(cmd.arg(&bare))?;
    }
    let mut why = String::new();
    for address in addresses(name, origin_url(repo).as_deref()) {
        let mut cmd = quiet_git(&bare);
        cmd.args(["fetch", "--quiet", "--force", "--no-tags"]);
        cmd.args(["--no-recurse-submodules", "--no-write-fetch-head"]);
        // Later fetches need what lies between, to see that the history goes on.
        if first {
            cmd.arg("--depth=1");
        }
        cmd.args(["--", &address, &format!("+HEAD:{FETCHED}")]);
        match watched(cmd, &bare, until) {
            Ok(()) => {
                let mut cmd = git(&bare);
                cmd.args(["rev-parse", "--verify", "--end-of-options"]);
                cmd.arg(format!("{FETCHED}^{{commit}}"));
                return said(&mut cmd);
            }
            // The first address is the one that is most likely to work, so its answer says most.
            Err(Stopped::Failed(e)) => {
                if why.is_empty() {
                    why = e;
                }
            }
            Err(Stopped::Limit(e)) => bail!("{e}"),
        }
    }
    bail!("{why}")
}

/// The URL that the repo with the `.preci.yml` is fetched from.
fn origin_url(repo: &Repo) -> Option<String> {
    let branch = repo.default_branch().ok().flatten()?;
    let (remote, _) = branch.split_once('/')?;
    let mut cmd = repo.command();
    cmd.args(["config", "--get", &format!("remote.{remote}.url")]);
    let out = cmd.output().ok().filter(|out| out.status.success())?;
    Some(String::from_utf8(out.stdout).ok()?.trim().to_string())
}

/// Where `name` can be fetched from, the likeliest first: the way the user reaches `origin` on the
/// same host, then https, then ssh. Everything is made of checked parts.
fn addresses(name: &RepoName, origin: Option<&str>) -> Vec<String> {
    let (host, slug) = (name.host(), name.slug());
    let mut all = vec![
        format!("https://{host}/{slug}.git"),
        format!("ssh://git@{host}/{slug}.git"),
    ];
    if let Some(like) = origin.and_then(|origin| like_origin(origin, name)) {
        all.retain(|address| *address != like);
        all.insert(0, like);
    }
    all
}

fn like_origin(origin: &str, name: &RepoName) -> Option<String> {
    let there = RepoName::parse(origin)?;
    // An alias from an SSH config is taken for github.com, as everywhere in preci.
    let host = match there.host() {
        host if host.contains('.') => host,
        _ => "github.com",
    };
    if host != name.host() {
        return None;
    }
    let slug = name.slug();
    let plain = |text: &str| {
        let ok = |c: char| c.is_ascii_alphanumeric() || "._-@:".contains(c);
        !text.starts_with('-') && !text.contains("@-") && text.chars().all(ok)
    };
    if let Some(rest) = origin.strip_prefix("https://") {
        // Without a login: it could be a token, and other programs can see arguments.
        let authority = rest.split('/').next()?.rsplit('@').next()?;
        plain(authority).then(|| format!("https://{authority}/{slug}.git"))
    } else if let Some(rest) = origin.strip_prefix("ssh://") {
        let authority = rest.split('/').next()?;
        let user = authority.split_once('@').map_or("", |(user, _)| user);
        (plain(authority) && !user.contains(':')).then(|| format!("ssh://{authority}/{slug}.git"))
    } else {
        let (authority, _) = origin.split_once(':')?;
        plain(authority).then(|| format!("{authority}:{slug}.git"))
    }
}

/// git that never asks anybody anything, on a terminal or in a window.
fn quiet_git(bare: &Path) -> Command {
    let mut cmd = never_asks(with_settings(command("git")), || git(bare));
    cmd.arg("--git-dir").arg(bare);
    cmd
}

/// `cmd`, a git without a subcommand yet, so that it can't ask for a password or a key. `reader`
/// gives a git that reads the settings of the same repo.
pub(crate) fn never_asks(mut cmd: Command, reader: impl Fn() -> Command) -> Command {
    cmd.args(["-c", "core.askPass=", "-c", "credential.interactive=false"]);
    cmd.env("GIT_ASKPASS", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env_remove("SSH_ASKPASS");
    // ssh asks on the terminal itself, so it has to be told.
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let configured = || {
        let out = reader()
            .args(["config", "--get", "core.sshCommand"])
            .output();
        let text = String::from_utf8(out.ok()?.stdout).ok()?.trim().to_string();
        (!text.is_empty()).then_some(text)
    };
    let ssh = set("GIT_SSH_COMMAND")
        .or_else(configured)
        .or_else(|| set("GIT_SSH").is_none().then(|| "ssh".to_string()));
    if let Some(ssh) = ssh.and_then(|ssh| batch_mode(&ssh)) {
        cmd.env("GIT_SSH_COMMAND", ssh);
    }
    cmd
}

/// The SSH command with the option that keeps it from asking. PuTTY's has another one.
fn batch_mode(ssh: &str) -> Option<String> {
    let lower = ssh.to_ascii_lowercase();
    if lower.contains("plink") {
        return Some(format!("{ssh} -batch"));
    }
    lower
        .contains("ssh")
        .then(|| format!("{ssh} -o BatchMode=yes"))
}

pub(crate) enum Stopped {
    Failed(String),
    /// Out of time or room, so there is no point in another address.
    Limit(String),
}

/// Run a fetch into `bare`, and stop it at the limits.
fn watched(mut cmd: Command, bare: &Path, until: Instant) -> Result<(), Stopped> {
    let objects = bare.join("objects");
    let before = size_of(&objects);
    let too_large = || {
        (size_of(&objects).saturating_sub(before) > MAX_FETCH).then(|| {
            format!(
                "it is too large: one update may bring {} MB. Keep the shared checks in a small repo of their own",
                MAX_FETCH / 1024 / 1024
            )
        })
    };
    let done = within(&mut cmd, until, too_large);
    if let Err(Stopped::Limit(_)) = &done {
        // What an unfinished fetch leaves behind.
        for entry in std::fs::read_dir(objects.join("pack"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if entry.file_name().to_string_lossy().starts_with("tmp_") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    done?.said().map(drop)
}

/// How a git command ended by itself.
pub(crate) struct Ended {
    pub code: Option<i32>,
    pub out: Vec<u8>,
    err: Vec<u8>,
}

impl Ended {
    /// What it printed, or git's own reason why it failed.
    pub fn said(self) -> Result<Vec<u8>, Stopped> {
        if self.code == Some(0) {
            return Ok(self.out);
        }
        let text = hidden_in(&String::from_utf8_lossy(&self.err));
        Err(Stopped::Failed(match text.is_empty() {
            true => "git gave no reason".to_string(),
            false => text,
        }))
    }
}

/// Run `cmd`, and end it with all it started at `until` or once `over` gives a reason.
pub(crate) fn within(
    cmd: &mut Command,
    until: Instant,
    over: impl Fn() -> Option<String>,
) -> Result<Ended, Stopped> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let failed = |e: std::io::Error| {
        Stopped::Failed(format!(
            "could not start git: {e}. Install git, then run `git --version`"
        ))
    };
    let mut child = cmd.spawn().map_err(failed)?;
    let out = child.stdout.take().map(|pipe| read_all(pipe, u64::MAX));
    let err = child.stderr.take().map(|pipe| read_all(pipe, 64 * 1024));
    // Something that git started may hold a pipe open after git ended.
    let words = |from: Option<mpsc::Receiver<Vec<u8>>>, wait| {
        from.and_then(|from| from.recv_timeout(wait).ok())
    };
    let mut pause = Duration::from_millis(5);
    let why = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(Ended {
                    code: status.code(),
                    out: words(out, Duration::from_secs(5)).ok_or_else(|| {
                        Stopped::Failed("git ended, and its output did not".to_string())
                    })?,
                    err: words(err, Duration::from_secs(1)).unwrap_or_default(),
                });
            }
            Ok(None) => {}
            Err(e) => return Err(failed(e)),
        }
        if Instant::now() >= until {
            break format!("it did not answer within {} seconds", LIMIT.as_secs());
        }
        if let Some(why) = over() {
            break why;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(100));
    };
    end_tree(&mut child);
    Err(Stopped::Limit(why))
}

/// All of `pipe`, once it ends, but no more than `most`.
fn read_all(mut pipe: impl Read + Send + 'static, most: u64) -> mpsc::Receiver<Vec<u8>> {
    let (send, words) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = Read::by_ref(&mut pipe).take(most).read_to_end(&mut text);
        let _ = send.send(text);
    });
    words
}

/// End git and the programs it started, such as `git-remote-https`.
fn end_tree(child: &mut std::process::Child) {
    let id = child.id();
    let mut cmd = if cfg!(windows) {
        let mut cmd = command("taskkill");
        cmd.args(["/T", "/F", "/PID", &id.to_string()]);
        cmd
    } else {
        let mut cmd = command("kill");
        cmd.args(["-KILL", "--", &format!("-{id}")]);
        cmd
    };
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

fn size_of(dir: &Path) -> u64 {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|entry| match entry.metadata() {
            Ok(m) if m.is_dir() => size_of(&entry.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

pub(crate) fn locked(dir: &Path, until: Instant) -> Result<LockFile> {
    let failed = |e: std::io::Error| {
        anyhow!(
            "could not write to {}: {e}. Check that the folder is writable, then run `preci doctor`",
            dir.display()
        )
    };
    std::fs::create_dir_all(dir).map_err(failed)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))
        .map_err(failed)?;
    let file = LockFile::new(file);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => bail!("another preci is still looking at it"),
            Err(TryLockError::Error(e)) => return Err(failed(e)),
        }
    }
}

// ---- telling ----------------------------------------------------------------------------------

/// The name as people write it: github.com goes without saying.
pub(crate) fn shown(name: &RepoName) -> String {
    match name.host() {
        "github.com" => name.slug().to_string(),
        _ => name.to_string(),
    }
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(7)]
}

fn describe(name: &RepoName, state: State) -> Current {
    let name = shown(name);
    let mut notes = Vec::new();
    let newest = state.unreachable.is_none() && state.broken.is_none() && state.replaced.is_none();
    let Some(copy) = state.copy else {
        let why = match (state.broken, state.unreachable) {
            (Some(broken), _) => format!(
                "the version on its default branch ({}) can't be used. Correct it there, then run `preci doctor`. The reason: {}",
                short(&broken.commit),
                broken.why
            ),
            // An agent's digest is cut at the end, so the reason comes last.
            (None, why) => format!(
                "this computer has no copy of that repo and could not get one. Check that you can read it with `git ls-remote`, then run `preci doctor`. The reason: {}",
                in_short(&why.unwrap_or_default())
            ),
        };
        return Current {
            copy: Err(why),
            newest: false,
            notes,
            old: None,
        };
    };
    if let Some(why) = &state.unreachable {
        notes.push(format!(
            "could not look at {name} ({}), so the copy of its shared checks from {} is used. To try again, run `preci doctor`",
            why.trim_end_matches('.'),
            ago(now() - copy.seen_at)
        ));
    }
    if let Some(to) = &state.replaced {
        notes.push(format!(
            "the history of {name} does not continue the version this computer uses ({}): someone rewrote it, or another repo now has that name. The new version ({}) is not used until a person agrees. Run `preci approve policy`",
            copy.short(),
            short(to)
        ));
    } else if let Some(broken) = &state.broken {
        notes.push(format!(
            "the newest version of {name} ({}) can't be used, so the one before it ({}) still is: {}",
            short(&broken.commit),
            copy.short(),
            broken.why
        ));
    }
    let why = match (&state.replaced, &state.broken, &state.unreachable) {
        (Some(_), ..) => Some(format!(
            "{name} has another history now, which a person has to agree to. In Claude Code, call the MCP tool preci_waiting. Everywhere else, they run `preci approve policy`"
        )),
        (_, Some(_), _) => Some(format!(
            "the newest version of {name} can't be used. Run `preci doctor`"
        )),
        (.., Some(_)) => Some(format!("could not reach {name}. Run `preci doctor`")),
        _ => None,
    };
    let old = why.map(|why| {
        let age = ago(now() - copy.seen_at);
        format!("the shared checks are the copy from {age}: {why}")
    });
    Current {
        copy: Ok(copy),
        newest,
        notes,
        old,
    }
}

/// The part of git's words that says most: what comes before its general advice.
pub(crate) fn in_short(why: &str) -> String {
    const MOST: usize = 120;
    let parts = why.split("fatal: ").map(str::trim);
    let first = parts.into_iter().find(|part| !part.is_empty());
    let first = first.unwrap_or("git gave no reason").trim_end_matches('.');
    match first.chars().count() {
        0..=MOST => first.to_string(),
        _ => format!("{}…", first.chars().take(MOST - 1).collect::<String>()),
    }
}

/// `3 hours ago`, in the largest unit that fits.
pub(crate) fn ago(seconds: i64) -> String {
    let count = |n: i64, unit: &str| {
        let s = if n == 1 { "" } else { "s" };
        format!("{n} {unit}{s} ago")
    };
    match seconds {
        ..60 => "a moment ago".to_string(),
        60..3600 => count(seconds / 60, "minute"),
        3600..86400 => count(seconds / 3600, "hour"),
        _ => count(seconds / 86400, "day"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(origin: &str) -> Vec<String> {
        addresses(&RepoName::parse("acme/ci").unwrap(), Some(origin))
    }

    #[test]
    fn a_reason_is_short_and_says_what_went_wrong() {
        let gone = "fatal: 'C:/x' does not appear to be a git repository fatal: Could not read from remote repository. Please make sure you have the correct access rights";
        assert_eq!(
            in_short(gone),
            "'C:/x' does not appear to be a git repository"
        );
        let ssh = "git@github.com: Permission denied (publickey). fatal: Could not read from remote repository.";
        assert_eq!(
            in_short(ssh),
            "git@github.com: Permission denied (publickey)"
        );
        assert_eq!(in_short(&"x".repeat(500)).chars().count(), 120);
        assert_eq!(in_short(""), "git gave no reason");
    }

    const HTTPS: &str = "https://github.com/acme/ci.git";
    const SSH: &str = "ssh://git@github.com/acme/ci.git";

    #[test]
    fn the_central_repo_is_reached_the_way_origin_is() {
        assert_eq!(of("https://github.com/acme/app.git"), [HTTPS, SSH]);
        assert_eq!(of("https://me:hunter2@github.com/acme/app"), [HTTPS, SSH]);
        assert_eq!(of("ssh://git@github.com/acme/app"), [SSH, HTTPS]);
        assert_eq!(
            of("git@github.com:acme/app.git"),
            ["git@github.com:acme/ci.git", HTTPS, SSH]
        );
        assert_eq!(
            of("git@github-work:me/app")[0],
            "git@github-work:acme/ci.git"
        );
        let there = RepoName::parse("git.acme.test/acme/ci").unwrap();
        assert_eq!(
            addresses(&there, Some("ssh://git@git.acme.test:2222/acme/app.git"))[0],
            "ssh://git@git.acme.test:2222/acme/ci.git"
        );
    }

    #[test]
    fn an_origin_that_is_not_a_plain_address_on_that_host_is_not_copied() {
        for origin in [
            "https://gitlab.com/acme/app.git",
            "/srv/git/app.git",
            "file:///srv/git/app.git",
            "ext::sh -c x",
            "-oProxyCommand=x:acme/app",
            "ssh://-oProxyCommand=x/acme/app",
            "ssh://git@-oProxyCommand=x/acme/app",
            "ssh://me:hunter2@github.com/acme/app",
        ] {
            assert_eq!(of(origin), [HTTPS, SSH], "{origin}");
        }
    }

    #[test]
    fn ssh_is_told_not_to_ask() {
        let mode = |ssh: &str| batch_mode(ssh);
        assert_eq!(mode("ssh").unwrap(), "ssh -o BatchMode=yes");
        assert_eq!(
            mode("ssh -i ~/.ssh/work").unwrap(),
            "ssh -i ~/.ssh/work -o BatchMode=yes"
        );
        assert_eq!(
            mode("C:/putty/plink.exe").unwrap(),
            "C:/putty/plink.exe -batch"
        );
        assert_eq!(mode("my-wrapper"), None);
    }

    #[test]
    fn a_fetch_that_takes_too_long_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = with_settings(command("git"));
        // An alias that waits, instead of a server that does.
        cmd.args(["-c", "alias.wait=!sleep 60", "wait"]);
        let started = Instant::now();
        let end = watched(cmd, dir.path(), started + Duration::from_millis(300));
        assert!(matches!(end, Err(Stopped::Limit(why)) if why.contains("10 seconds")));
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn ages_are_in_the_largest_unit() {
        for (seconds, words) in [
            (-5, "a moment ago"),
            (59, "a moment ago"),
            (61, "1 minute ago"),
            (7199, "1 hour ago"),
            (3 * 86400, "3 days ago"),
        ] {
            assert_eq!(ago(seconds), words);
        }
    }
}
