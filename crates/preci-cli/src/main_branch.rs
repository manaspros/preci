//! Where the remote's default branch is now.
//!
//! `<state>/main/state.json` holds the answer for all worktrees of a repo. A look happens when a push
//! is checked and at `preci run`, at most every [`KEEP`], and takes at most [`LIMIT`]. It gets the
//! commits and moves no ref of the user, so `git status` and `git log origin/main` stay as they were.
//! Without an answer, what was known before counts, and the result says how old that is.
//!
//! An answer is about one address and one branch. When the person changes either, it counts for
//! nothing and the next look asks again.
//!
//! In a fork with a remote for its parent, the parent is asked, as in `preci propose`: its pull
//! requests go there.
//!
//! A fetch gets a folder of its own for its objects, and they go to the repo once they are complete.
//! One that takes too long goes on in the background, for a later push.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use preci_client::state::{Saved, read_json};
use preci_core::git::{self, Repo, is_object_id};
use preci_core::hash::canonical_hash;
use preci_core::lock::LockFile;
use preci_core::paths::PreciPaths;
use preci_core::proc::{Held, Input, command};
use preci_core::report::{count_of, name_some};
use serde::{Deserialize, Serialize};

use crate::cmd::propose::parent_remote;
use crate::shared::{self, KEEP, LIMIT, Stopped, ago, in_short, never_asks, now, within};
use crate::verify::fork::{fetch_of, has_commit, is_shallow, nowhere, only_theirs, tip_in};

/// How long a look that failed is good for. The network may be back.
const KEEP_FAILED: Duration = Duration::from_secs(60);
/// How long a process relies on its own look. A push asks more than once.
const KEEP_HERE: Duration = Duration::from_secs(30);
/// How long the look in the background may take.
const PATIENCE: Duration = Duration::from_secs(5 * 60);
/// How long GitHub may take to say whether `origin` is a fork, and how long that is good for.
const ASK_FOR_PARENT: Duration = Duration::from_secs(4);
const KEEP_PARENT: i64 = 24 * 60 * 60;
/// How long a merge may be tried for.
const TRY_MERGE: Duration = Duration::from_secs(5);
/// The command that [`start_patient`] starts.
pub(crate) const PATIENT: &str = "internal-look";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// A hash of the remote's name and address. See [`Remotes::id`].
    of: String,
    /// The default branch as this clone names it, such as `origin/main`.
    branch: String,
    /// Its name on the remote, which may be another one by now.
    name: Option<String>,
    /// Its newest commit, as the remote gave it.
    tip: Option<String>,
    /// The commit of the local copy of the branch at that time.
    local: Option<String>,
    /// When the remote last gave an answer. Unix seconds, like `looked_at`.
    seen_at: i64,
    /// The last look, whether or not it worked.
    looked_at: i64,
    /// Why the last look found nothing.
    failed: Option<String>,
    /// `tip` was deleted here, and the remote could not be asked since.
    lost: bool,
    parent: Option<Parent>,
    beside: Option<Beside>,
    /// The commit whose workflows were last compared with its `.preci.yml`.
    compared: Option<String>,
    /// What there is to say about that, until someone saw it.
    news: Option<News>,
    /// The key of the last [`News`] that someone saw.
    told: Option<String>,
}

/// What GitHub said about `origin`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Parent {
    /// The remotes at that time.
    of: String,
    /// The remote for the repo that `origin` is a fork of.
    remote: Option<String>,
    at: i64,
}

/// What `tip` has that `head` lacks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Beside {
    head: String,
    tip: String,
    commits: usize,
    conflicts: Vec<String>,
    /// What gets them into the branch.
    command: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct News {
    pub key: String,
    pub text: String,
}

/// The default branch, by what was found out about it.
pub(crate) struct Known {
    /// Its name here, such as `origin/main`. `None` without a default branch.
    pub branch: Option<String>,
    /// The branch that git itself names. Another one than `branch` only in a fork.
    pub own: Option<String>,
    /// Its newest commit as the remote gave it. It may be gone from this computer.
    pub tip: Option<String>,
    /// See [`State::local`].
    pub local: Option<String>,
    /// The branch has another name on the remote by now, so the local copy is of an old one.
    pub renamed: bool,
}

/// The time that `var` gives in milliseconds in a debug build, else `limit`. On a computer that is busy
/// with other tests, a git that works can take longer.
fn no_longer_than(limit: Duration, var: &str) -> Instant {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var(var).ok().and_then(|ms| ms.parse().ok()) {
        return Instant::now() + Duration::from_millis(ms);
    }
    let _ = var;
    Instant::now() + limit
}

const NO_BRANCH: &str = "it has no branch";
const LOOK_MS: &str = "PRECI_TEST_LOOK_MS";

fn dir_of(repo: &Repo) -> PathBuf {
    PreciPaths::for_repo(repo).state.join("main")
}

fn load(dir: &Path) -> State {
    match read_json(&dir.join("state.json")) {
        Saved::Found(state) => state,
        Saved::Missing | Saved::Damaged => State::default(),
    }
}

/// Best effort: without it, the next push looks again.
fn save(dir: &Path, state: &State) {
    if let Ok(text) = serde_json::to_vec_pretty(state) {
        let _ = preci_core::atomic::write(&dir.join("state.json"), text);
    }
}

/// Change the saved state. Another preci that is looking at the remote is not waited for long.
fn change(repo: &Repo, how: impl FnOnce(&mut State)) {
    let dir = dir_of(repo);
    let until = Instant::now() + Duration::from_secs(1);
    if let Ok(_lock) = shared::locked(&dir, until) {
        let mut state = load(&dir);
        how(&mut state);
        save(&dir, &state);
    }
}

// ---- who is asked ------------------------------------------------------------------------------

/// The remotes of a repo and their addresses, from one git.
struct Remotes {
    urls: BTreeMap<String, Vec<String>>,
    /// `insteadOf` changes where an address leads.
    instead: Vec<String>,
}

impl Remotes {
    /// For where no addresses, when git can't give them, only mean that nobody is asked.
    fn of(repo: &Repo) -> Remotes {
        Remotes::read(repo).unwrap_or_else(|_| Remotes::from(""))
    }

    fn read(repo: &Repo) -> git::Result<Remotes> {
        let pattern = r"^(remote\..*\.(push)?url|url\..*\.(push)?insteadof)$";
        let text = repo.git_if_any(&["config", "-z", "--get-regexp", pattern]);
        // What a person reads names the command without the pattern, which says nothing to them.
        let text = text.map_err(|e| match e {
            git::GitError::Failed { code, stderr, .. } => git::GitError::Failed {
                args: "config --get-regexp".into(),
                code,
                stderr,
            },
            e => e,
        })?;
        Ok(Remotes::from(&text.unwrap_or_default()))
    }

    fn from(text: &str) -> Remotes {
        let mut found = Remotes {
            urls: BTreeMap::new(),
            instead: Vec::new(),
        };
        for entry in text.split('\0') {
            let Some((key, value)) = entry.split_once('\n') else {
                continue;
            };
            let name = key.strip_prefix("remote.");
            // Where the push goes decides too, whom is asked.
            if let Some(name) = name.and_then(|name| name.strip_suffix(".pushurl")) {
                let urls = found.urls.entry(name.to_string()).or_default();
                urls.push(format!("push {}", without_login(value)));
                continue;
            }
            match name.and_then(|name| name.strip_suffix(".url")) {
                Some(name) => {
                    let urls = found.urls.entry(name.to_string()).or_default();
                    urls.push(without_login(value));
                }
                None => found.instead.push(without_login(key) + "\n" + value),
            }
        }
        found
    }

    /// Changes when the address of `remote` does. Holds no address, so it may be saved.
    fn id(&self, remote: &str) -> String {
        canonical_hash(&(remote, self.urls.get(remote), &self.instead))
    }

    fn id_of_all(&self) -> String {
        canonical_hash(&(&self.urls, &self.instead))
    }
}

/// An address without the user and the password. A new token leads to the same repo.
fn without_login(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority.rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{host}{path}")
}

/// The address that a push to `remote` goes to, when it is another one than a fetch asks.
fn push_address(repo: &Repo, remote: &str) -> Option<String> {
    let url = |push: &[&str]| {
        let mut ask = repo.command();
        ask.args(["remote", "get-url"]).args(push);
        let out = ask.args(["--", remote]).held_output(Input::Nothing).ok()?;
        let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
        (!text.is_empty()).then_some(text)
    };
    let push = url(&["--push"])?;
    (url(&[]).as_deref() != Some(push.as_str())).then_some(push)
}

/// Whom to ask, and for what.
struct Here {
    /// The default branch that git itself names.
    own: String,
    /// The branch that counts, by its name here.
    branch: String,
    remote: String,
    of: String,
    remotes: Remotes,
}

/// Why there is nobody to ask.
enum Nobody {
    /// The repo has no default branch from a remote.
    NoBranch,
    /// Its branch is left, and the remote of that name is not set up any more.
    Removed(String),
    /// The signed run of an org repo asks for itself, right before it signs.
    Org,
    /// The lock of what is known can't be had: the remote, and why.
    Busy(String, String),
}

impl Here {
    fn of(repo: &Repo, state: &State) -> Result<Here, Nobody> {
        let own = repo.default_branch().ok().flatten();
        Here::with(own.ok_or(Nobody::NoBranch)?, Remotes::of(repo), state)
    }

    fn with(own: String, remotes: Remotes, state: &State) -> Result<Here, Nobody> {
        // A local branch: there is no remote to ask.
        let (remote, name) = own.split_once('/').ok_or(Nobody::NoBranch)?;
        if !remotes.urls.contains_key(remote) {
            return Err(Nobody::Removed(own.clone()));
        }
        let parent = state.parent.as_ref();
        let parent = parent.filter(|p| remote == "origin" && p.of == remotes.id_of_all());
        let parent = parent.and_then(|p| p.remote.as_deref());
        let (remote, branch) = match parent.filter(|name| remotes.urls.contains_key(*name)) {
            Some(parent) if state.branch.starts_with(&format!("{parent}/")) => {
                (parent, state.branch.clone())
            }
            Some(parent) => (parent, format!("{parent}/{name}")),
            None => (remote, own.clone()),
        };
        Ok(Here {
            of: remotes.id(remote),
            remote: remote.to_string(),
            branch,
            own,
            remotes,
        })
    }

    /// Whether `state` is about this address and this branch.
    fn is_in(&self, state: &State) -> bool {
        state.of == self.of && state.branch == self.branch
    }
}

// ---- the look ----------------------------------------------------------------------------------

fn is_due(repo: &Repo, state: &State, here: &Here) -> bool {
    if !here.is_in(state) {
        return true;
    }
    let keep = if state.failed.is_some() {
        // Someone ran `git fetch` since.
        if fetched_at(repo, &state.branch).is_some_and(|at| at > state.looked_at) {
            return true;
        }
        KEEP_FAILED
    } else {
        KEEP
    };
    // A clock that was set back must not keep the answer for ever.
    let age = now() - state.looked_at;
    age < 0
        || age >= i64::try_from(keep.as_secs()).unwrap_or(i64::MAX)
        // No ref holds the commit, so git may have deleted it.
        || state.tip.as_ref().is_some_and(|tip| !has_commit(repo, tip))
}

/// By repo, when this process last made sure that the answer is good.
static LOOKED: Mutex<BTreeMap<PathBuf, Instant>> = Mutex::new(BTreeMap::new());
/// By repo, what to say when the last look could not even start.
static NOT_LOOKED: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());

/// Ask the remote for its default branch, if the last look is too long ago. Never fails: what is
/// known then counts, and [`remarks`] says how old it is.
pub(crate) fn look(repo: &Repo) {
    let looked = || LOOKED.lock().unwrap_or_else(PoisonError::into_inner);
    let lately = looked().get(&repo.root).map(Instant::elapsed);
    if lately.is_none_or(|age| age > KEEP_HERE) {
        let mut not = NOT_LOOKED.lock().unwrap_or_else(PoisonError::into_inner);
        not.remove(&repo.root);
        if let Err(Nobody::Busy(remote, why)) = look_now(repo, false) {
            let next = match why.contains("preci doctor") {
                true => "",
                false => ". To ask again, run `preci run`",
            };
            let line = format!(
                "could not ask `{remote}` for its default branch, so the newest checks there are unknown. The reason: {why}{next}"
            );
            not.insert(repo.root.clone(), line);
        }
        looked().insert(repo.root.clone(), Instant::now());
    }
}

/// [`look`], and with `fresh` also when the last look is good for a while. Gives what is known then.
fn look_now(repo: &Repo, fresh: bool) -> Result<State, Nobody> {
    let dir = dir_of(repo);
    let state = load(&dir);
    let here = Here::of(repo, &state)?;
    if !fresh && !is_due(repo, &state, &here) {
        return Ok(state);
    }
    if crate::resolve::org_of(repo).is_ok_and(|org| org.is_some()) {
        return Err(Nobody::Org);
    }
    let until = no_longer_than(LIMIT, LOOK_MS);
    let _lock = shared::locked(&dir, until)
        .map_err(|e| Nobody::Busy(here.remote.clone(), e.to_string()))?;
    // Another preci may have looked meanwhile, and found out about a parent.
    let mut state = load(&dir);
    let mut here = Here::with(here.own, here.remotes, &state)?;
    if !fresh && !is_due(repo, &state, &here) {
        return Ok(state);
    }
    let all = here.remotes.id_of_all();
    let old = state
        .parent
        .as_ref()
        .is_none_or(|p| p.of != all || !(0..KEEP_PARENT).contains(&(now() - p.at)));
    if old && here.own.starts_with("origin/") && here.remotes.urls.len() > 1 {
        let until = until.min(Instant::now() + ASK_FOR_PARENT);
        let names = here.remotes.urls.keys().map(String::as_str);
        // Without an answer, the one from before counts, and the next look asks again.
        if let Some(remote) = parent_remote(repo, names, until) {
            state.parent = Some(Parent {
                of: all,
                remote,
                at: now(),
            });
            here = Here::with(here.own, here.remotes, &state)?;
        }
    }
    if !here.is_in(&state) {
        state = State {
            of: here.of.clone(),
            branch: here.branch.clone(),
            parent: state.parent,
            ..State::default()
        };
    }
    let is_patient_at_work = || try_patient(&dir).is_none();
    let found = ask(
        repo,
        &here,
        until,
        &dir.join("incoming"),
        &is_patient_at_work,
    );
    if matches!(found, Err(Stopped::Limit(_))) {
        start_patient(repo);
    }
    note(repo, &mut state, &here, found);
    save(&dir, &state);
    Ok(state)
}

/// Write down what a look found.
fn note(repo: &Repo, state: &mut State, here: &Here, found: Result<Option<Tip>, Stopped>) {
    state.looked_at = now();
    match found {
        Ok(found) => {
            if let Some(found) = &found
                && here.branch != here.own
            {
                state.branch = format!("{}/{}", here.remote, found.name);
            }
            (state.name, state.tip) = found.map(|found| (found.name, found.id)).unzip();
            state.local = repo.commit_of(&state.branch).ok().flatten();
            state.seen_at = state.looked_at;
            state.failed = None;
            state.lost = false;
        }
        Err(Stopped::Failed(why) | Stopped::Limit(why)) => {
            state.failed = Some(why);
            if state.tip.as_ref().is_some_and(|tip| !has_commit(repo, tip)) {
                state.tip = None;
                state.lost = true;
            }
        }
    }
}

/// A default branch: its name on the remote, and its newest commit, which is here.
struct Tip {
    name: String,
    id: String,
}

/// The remote's default branch: the one that its `HEAD` names, else the one known here. `place` is an empty folder for what arrives.
/// `elsewhere` says whether another preci is fetching already.
fn ask(
    repo: &Repo,
    here: &Here,
    until: Instant,
    place: &Path,
    elsewhere: &dyn Fn() -> bool,
) -> Result<Option<Tip>, Stopped> {
    let remote = here.remote.as_str();
    // The checks of the repo that gets the push count.
    let pushed_to = push_address(repo, remote);
    let to = pushed_to.as_deref().unwrap_or(remote);
    let list = |args: &[&str]| {
        let mut ask = never_asks(repo.command(), || repo.command());
        ask.arg("ls-remote").args(args).env("LC_ALL", "C");
        let said = within(&mut ask, until, || None)?.said()?;
        Ok::<_, Stopped>(String::from_utf8_lossy(&said).into_owned())
    };
    let said = list(&["--symref", "--", to, "HEAD"])?;
    let (by_name, full);
    let (branch, tip) = match tip_in(repo, &said) {
        Some(found) => found,
        None => {
            let name = here.branch.split_once('/').map_or("", |(_, name)| name);
            full = format!("refs/heads/{name}");
            by_name = list(&["--", to, &full])?;
            let tip = by_name.lines().find_map(|line| {
                let (id, of) = line.split_once('\t')?;
                (of == full && is_object_id(id)).then_some(id)
            });
            let tip = tip.ok_or_else(|| {
                Stopped::Failed(format!("{NO_BRANCH} `{name}`, and its HEAD names none"))
            })?;
            (full.as_str(), tip)
        }
    };
    if !has_commit(repo, tip) {
        if elsewhere() {
            return Err(Stopped::Failed(
                "its new commits are still on their way here, in the background".into(),
            ));
        }
        fetch(
            repo,
            remote,
            &fetch_of(&only_theirs(remote), to, &nowhere(branch)),
            until,
            place,
        )?;
        if !has_commit(repo, tip) {
            return Err(Stopped::Failed("it changed at the same time".into()));
        }
    }
    // Without them the checks from before run, and the result says so.
    if let Err(Stopped::Limit(why)) = get_files(repo, remote, to, tip, until, place) {
        return Err(Stopped::Limit(why));
    }
    Ok(Some(Tip {
        name: branch.strip_prefix("refs/heads/").unwrap_or(branch).into(),
        id: tip.to_string(),
    }))
}

/// Run a fetch whose objects go to `place` first. When it is stopped, or fails, nothing of it is left
/// in the repo.
fn fetch(
    repo: &Repo,
    remote: &str,
    args: &[&str],
    until: Instant,
    place: &Path,
) -> Result<(), Stopped> {
    let failed =
        |e: std::io::Error| Stopped::Failed(format!("could not write to {}: {e}", place.display()));
    let clear = || match std::fs::remove_dir_all(place) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(e)),
        _ => Ok(()),
    };
    clear()?;
    std::fs::create_dir_all(place.join("pack")).map_err(failed)?;
    let real = repo.common_dir.join("objects");
    let mut cmd = never_asks(repo.command(), || repo.command());
    // Newer git writes `refs/remotes/<remote>/HEAD` on a fetch.
    cmd.args(["-c", &format!("remote.{remote}.followRemoteHEAD=never")]);
    // One file with everything, however little it is.
    cmd.args(["-c", "fetch.unpackLimit=1", "-c", "transfer.unpackLimit=1"]);
    cmd.args(["-c", "fetch.writeCommitGraph=false"]);
    // The repo's own objects are an alternate of `place`, and git offers the refs of an alternate
    // besides the tips that [`only_theirs`] names.
    let theirs = format!("core.alternateRefsPrefixes=refs/remotes/{remote}/");
    cmd.args(["-c", &theirs]);
    cmd.args(args)
        .env("LC_ALL", "C")
        .env("GIT_OBJECT_DIRECTORY", place)
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            real.to_string_lossy().replace('\\', "/"),
        );
    let done = within(&mut cmd, until, || None).and_then(|done| done.said());
    let done = match done {
        Ok(_) => keep(place, &real).map_err(failed),
        Err(why) => Err(why),
    };
    let _ = clear();
    done
}

/// Move the objects in `place` to `real`. git takes a pack for complete once its index is there, so
/// that goes last.
fn keep(place: &Path, real: &Path) -> std::io::Result<()> {
    let mut files = Vec::new();
    for folder in std::fs::read_dir(place)? {
        let folder = folder?.path();
        if !folder.is_dir() || folder.file_name().is_some_and(|name| name == "info") {
            continue;
        }
        for file in std::fs::read_dir(&folder)? {
            files.push(file?.path());
        }
    }
    files.sort_by_key(|file| file.extension().is_some_and(|kind| kind == "idx"));
    for file in files {
        let Ok(name) = file.strip_prefix(place) else {
            continue;
        };
        let to = real.join(name);
        if !to.exists() {
            std::fs::create_dir_all(to.parent().unwrap_or(real))?;
            std::fs::rename(&file, &to)?;
        }
    }
    Ok(())
}

/// In a clone without all files: get those that say which checks there are, now that there is a limit
/// and nobody is asked for a password. Everything that reads them later stays offline.
fn get_files(
    repo: &Repo,
    remote: &str,
    to: &str,
    tip: &str,
    until: Instant,
    place: &Path,
) -> Result<(), Stopped> {
    let mut ask = repo.command();
    ask.args(["config", "--get-regexp", r"^remote\..*\.promisor$"]);
    if !ask
        .held_output(Input::Nothing)
        .is_ok_and(|out| out.status.success())
    {
        return Ok(());
    }
    let list = |args: &[&str]| {
        let mut cmd = never_asks(repo.command(), || repo.command());
        let said = within(cmd.args(args).env("LC_ALL", "C"), until, || None)?.said()?;
        Ok::<_, Stopped>(String::from_utf8_lossy(&said).into_owned())
    };
    let mut revs = vec![tip.to_string()];
    revs.extend(repo.merge_base(tip).ok().flatten());
    // What the workflows are compared with.
    revs.push(list(&[
        "log",
        "-1",
        "--format=%H",
        tip,
        "--",
        ".preci.yml",
    ])?);
    let mut ids = Vec::new();
    for rev in revs
        .iter()
        .map(|rev| rev.trim())
        .filter(|rev| !rev.is_empty())
    {
        for entry in list(&["ls-tree", "-r", "-z", rev])?.split('\0') {
            if let Some((about, path)) = entry.split_once('\t')
                && (path == ".preci.yml" || crate::drift::is_read(path))
                && let Some(id) = about.strip_prefix("100").and_then(|a| a.split(' ').nth(2))
                && !ids.iter().any(|known| known == id)
            {
                ids.push(id.to_string());
            }
        }
    }
    ids.truncate(crate::drift::MAX_FILES);
    let names: Vec<&str> = ids.iter().map(String::as_str).collect();
    let here = repo.offline().objects(&names).unwrap_or_default();
    let missing = names.iter().zip(here).filter(|(_, here)| here.is_none());
    let missing: Vec<&str> = missing.map(|(id, _)| *id).collect();
    if missing.is_empty() {
        return Ok(());
    }
    // As git itself does it for a missing file.
    let mut args = vec!["-c", "fetch.negotiationAlgorithm=noop", "fetch", "--quiet"];
    args.extend([
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
    ]);
    args.extend(["--refmap=", "--filter=blob:none", "--end-of-options", to]);
    args.extend(missing);
    fetch(repo, remote, &args, until, place)
}

// ---- in the background -------------------------------------------------------------------------

/// The right to look in the background. One preci at a time has it.
fn try_patient(dir: &Path) -> Option<LockFile> {
    shared::locked(&dir.join("patient"), Instant::now()).ok()
}

/// Look once more, without anyone waiting for it.
fn start_patient(repo: &Repo) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = command(exe);
    cmd.arg(PATIENT).current_dir(&repo.root);
    repo.hand_over(&mut cmd);
    let _ = preci_core::proc::spawn_detached(&mut cmd);
}

/// What the background process does.
pub(crate) fn look_patiently(repo: &Repo) {
    let dir = dir_of(repo);
    let Some(_only_one) = try_patient(&dir) else {
        return;
    };
    let Ok(here) = Here::of(repo, &load(&dir)) else {
        return;
    };
    let until = no_longer_than(PATIENCE, "PRECI_TEST_PATIENCE_MS");
    let place = dir.join("patient").join("incoming");
    let found = ask(repo, &here, until, &place, &|| false);
    if found.is_err() {
        return;
    }
    // A push that looks right now holds this for a few seconds.
    let until = Instant::now() + LIMIT * 3;
    if let Ok(_lock) = shared::locked(&dir, until) {
        let mut state = load(&dir);
        if here.is_in(&state) {
            note(repo, &mut state, &here, found);
            save(&dir, &state);
        }
    }
}

// ---- what is known -----------------------------------------------------------------------------

/// The default branch by the last look, without asking anyone.
pub(crate) fn known(repo: &Repo) -> git::Result<Known> {
    let state = load(&dir_of(repo));
    let own = repo.default_branch()?;
    let mut known = Known {
        branch: own.clone(),
        own: own.clone(),
        tip: None,
        local: None,
        renamed: false,
    };
    let Some(own) = own.filter(|_| !state.branch.is_empty()) else {
        return Ok(known);
    };
    if let Ok(here) = Here::with(own, Remotes::read(repo)?, &state)
        && here.is_in(&state)
    {
        let name = here.branch.split_once('/').map(|(_, name)| name);
        known.renamed = state.name.is_some() && state.name.as_deref() != name;
        known.branch = Some(here.branch);
        known.tip = state.tip;
        known.local = state.local;
    }
    Ok(known)
}

/// What a result has to say about the default branch: that it could not be asked, and that it has
/// commits that `HEAD` lacks. One line each.
pub(crate) fn remarks(repo: &Repo) -> Vec<String> {
    let not = NOT_LOOKED.lock().unwrap_or_else(PoisonError::into_inner);
    let mut lines: Vec<String> = not.get(&repo.root).cloned().into_iter().collect();
    let state = load(&dir_of(repo));
    let Ok(here) = Here::of(repo, &state) else {
        return lines;
    };
    let Some((remote, name)) = state.branch.split_once('/').filter(|_| here.is_in(&state)) else {
        return lines;
    };
    let name = state.name.as_deref().unwrap_or(name);
    if let Some(why) = &state.failed {
        let so = if state.lost {
            "and the newest commit seen there is not on this computer any more, so the newest checks are unknown".to_string()
        } else {
            let fetched = fetched_at(repo, &state.branch).unwrap_or_default();
            let age = ago(now() - fetched.max(state.seen_at));
            format!("so the checks are the ones known from {age}")
        };
        lines.push(format!(
            "could not ask `{remote}` for its newest `{name}`, {so}. The reason: {}. {}",
            in_short(why),
            try_again(&here, why)
        ));
    }
    if let Some(beside) = beside(repo, &here, name).filter(|b| b.commits > 0) {
        let conflicts = match beside.conflicts.is_empty() {
            true => String::new(),
            false => format!(
                ", and merging them would conflict in {}",
                name_some(&beside.conflicts)
            ),
        };
        lines.push(format!(
            "`{name}` has {} that this branch does not have{conflicts}. To get them, run `{}`",
            count_of(beside.commits, "commit"),
            beside.command
        ));
    }
    lines
}

/// What to do about a look that failed with `why`. preci answers no question, so where git wants a
/// login, only a saved one helps.
fn try_again(here: &Here, why: &str) -> String {
    let remote = &here.remote;
    let url = here.remotes.urls.get(remote).and_then(|urls| urls.first());
    let url = url.map(String::as_str).unwrap_or_default();
    let says = |words: &[&str]| words.iter().any(|word| why.contains(word));
    if says(&[NO_BRANCH]) {
        return format!("To see its branches, run `git ls-remote --heads {remote}`");
    }
    if says(&["Host key verification failed"]) {
        return format!(
            "git has to ask you about that computer once: run `git fetch {remote}` in a terminal"
        );
    }
    if says(&["Permission denied"]) {
        return "preci can't type the passphrase of an SSH key: run `ssh-add` once, then it can ask".into();
    }
    let login = says(&[
        "terminal prompts disabled",
        "could not read Username",
        "could not read Password",
        "unable to get password",
        "Authentication failed",
        "Cannot prompt",
        "interactivity has been disabled",
    ]);
    if !login {
        return format!("To try again, run `git fetch {remote}`");
    }
    let save = if url.starts_with("https://github.com/") {
        "gh auth setup-git"
    } else if cfg!(windows) {
        "git config --global credential.helper manager"
    } else if cfg!(target_os = "macos") {
        "git config --global credential.helper osxkeychain"
    } else {
        "git config --global credential.helper cache"
    };
    format!(
        "git has no saved login for it, and preci can't type one: run `{save}`, then `git fetch {remote}`"
    )
}

/// Whether a commit has all that is on the remote's default branch now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HasMain {
    /// `tip` is the newest commit of the default branch, and the commit has it.
    Yes { tip: String },
    /// `branch` is the default branch's name on the remote, and `command` brings its commits into the
    /// branch that is checked out: by a merge or a rebase, as the person's git is set.
    No {
        branch: String,
        command: String,
        tip: String,
    },
    /// Why nobody can tell. A sentence with what to do, or two.
    Unknown(String),
}

/// Whether `commit` contains the remote's default branch as it is right now. Asks the remote each
/// time, in the bounded time of [`look`], and compares with nothing but its answer.
pub fn has_main(repo: &Repo, commit: &str) -> HasMain {
    let state = match look_now(repo, true) {
        Ok(state) => state,
        Err(nobody) => {
            return HasMain::Unknown(match nobody {
                Nobody::NoBranch => {
                    "preci knows no default branch of a remote here. Get it with `git fetch`.".into()
                }
                Nobody::Removed(branch) => {
                    let remote = branch.split('/').next().unwrap_or_default();
                    format!(
                        "`{branch}` is left from a remote that this repo doesn't have any more, so there is nobody to ask. Add it with `git remote add {remote} <address>`."
                    )
                }
                Nobody::Org => {
                    "this repo belongs to an org, whose server compares each signed result with the default branch itself. To send one, run `preci verify`.".into()
                }
                Nobody::Busy(remote, why) => format!(
                    "preci could not ask `{remote}` for its default branch: {why}. Then push again with `git push`."
                ),
            });
        }
    };
    let (remote, name) = state.branch.split_once('/').unwrap_or_default();
    let name = state.name.as_deref().unwrap_or(name);
    if let Some(why) = &state.failed {
        let next = match Here::of(repo, &state) {
            Ok(here) => try_again(&here, why),
            Err(_) => format!("To try again, run `git fetch {remote}`"),
        };
        return HasMain::Unknown(format!(
            "preci could not ask `{remote}` for its newest `{name}`: {}. {next}.",
            in_short(why)
        ));
    }
    let Some(tip) = state.tip.clone() else {
        return HasMain::Unknown(format!(
            "`{remote}` has no default branch with a commit. Look at it with `git remote show {remote}`."
        ));
    };
    let mut ask = repo.offline().command();
    let asked = ask.args(["merge-base", "--is-ancestor", &tip, commit]);
    match asked
        .held_output(Input::Nothing)
        .ok()
        .and_then(|out| out.status.code())
    {
        Some(0) => HasMain::Yes { tip },
        // It may be in the part of the history that is not here.
        Some(1) if is_shallow(repo) => HasMain::Unknown(format!(
            "this clone doesn't have the whole history, so nobody can tell whether the commit has the newest `{name}`. Get it with `git fetch --unshallow {remote}`."
        )),
        Some(1) => HasMain::No {
            branch: name.to_string(),
            command: catch_up(repo, remote, name, &tip),
            tip,
        },
        _ => HasMain::Unknown(format!(
            "git could not compare the commit with `{name}`. To see why, run `git log {commit}`."
        )),
    }
}

/// One command, because PowerShell 5 has no `&&`.
fn catch_up(repo: &Repo, remote: &str, name: &str, tip: &str) -> String {
    let set = |key: &str| {
        let out = repo
            .command()
            .args(["config", "--get", key])
            .held_output(Input::Nothing)
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_lowercase();
        (!text.is_empty()).then_some(text)
    };
    // A pull by name would ask the other address.
    let pushed_to = push_address(repo, remote).map(|url| without_login(&url));
    let remote = pushed_to.as_deref().unwrap_or(remote);
    let own = repo.current_branch().ok().flatten();
    let rebase = own
        .and_then(|own| set(&format!("branch.{own}.rebase")))
        .or_else(|| set("pull.rebase"))
        .is_some_and(|how| !matches!(how.as_str(), "false" | "no" | "off" | "0"));
    if repo.merge_base(tip).is_ok_and(|base| base.is_none()) {
        return format!("git pull --no-rebase --allow-unrelated-histories {remote} {name}");
    }
    if rebase {
        return format!("git pull --rebase {remote} {name}");
    }
    // git would refuse to merge then.
    let only_forward = |key| set(key).is_some_and(|how| how == "only");
    let ff = match only_forward("pull.ff") || only_forward("merge.ff") {
        true => " --ff",
        false => "",
    };
    format!("git pull --no-rebase{ff} {remote} {name}")
}

/// The answer is kept, so a push of the same commit asks git only which commit that is.
fn beside(repo: &Repo, here: &Here, name: &str) -> Option<Beside> {
    let repo = &repo.offline();
    let head = repo.head().ok()?;
    let tip = crate::resolve::tip(repo)?;
    if let Some(found) = load(&dir_of(repo)).beside
        && found.head == head
        && found.tip == tip
    {
        return Some(found);
    }
    let mut count = repo.command();
    let count = count.args(["rev-list", "--count", &tip, "--not", &head]);
    let out = count
        .held_output(Input::Nothing)
        .ok()
        .filter(|out| out.status.success())?;
    let commits = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    let (conflicts, command) = match commits {
        0 => Default::default(),
        _ => (
            conflicts(repo, &head, &tip).unwrap_or_default(),
            catch_up(repo, &here.remote, name, &tip),
        ),
    };
    let found = Beside {
        head,
        tip,
        commits,
        conflicts,
        command,
    };
    change(repo, |state| state.beside = Some(found.clone()));
    Some(found)
}

/// The files that a merge of the two would stop at. `None` when git can't tell: before 2.38 it has
/// no way to try a merge without touching files.
///
/// The merge happens in an empty folder, with an object folder of its own, so nothing is written to
/// the repo. Neither is anything fetched, in a clone without all files.
fn conflicts(repo: &Repo, head: &str, tip: &str) -> Option<Vec<String>> {
    let place = tempfile::tempdir().ok()?;
    let objects = place.path().join("objects");
    std::fs::create_dir(&objects).ok()?;
    let real = repo.common_dir.join("objects");
    let mut cmd = command("git");
    cmd.arg("-C").arg(place.path());
    cmd.arg("--git-dir").arg(&repo.common_dir);
    cmd.args(["-c", "core.quotepath=off", "merge-tree", "--write-tree"]);
    cmd.args(["--name-only", "--no-messages", "-z", head, tip]);
    cmd.env("GIT_OBJECT_DIRECTORY", &objects)
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            real.to_string_lossy().replace('\\', "/"),
        )
        // `merge=union` and the like, which git would read from the work tree.
        .env("GIT_ATTR_SOURCE", head)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("LC_ALL", "C");
    let done = within(&mut cmd, no_longer_than(TRY_MERGE, LOOK_MS), || None).ok()?;
    match done.code {
        Some(0) => Some(Vec::new()),
        // The id of the tree comes first.
        Some(1) => {
            let text = String::from_utf8_lossy(&done.out).into_owned();
            let files = text.split('\0').skip(1).filter(|f| !f.is_empty());
            Some(files.map(str::to_string).collect())
        }
        _ => None,
    }
}

/// When git last heard of the local copy of `branch`: a fetch, a pull or a push. Without any of them
/// since the clone, that is when the clone was made.
fn fetched_at(repo: &Repo, branch: &str) -> Option<i64> {
    let dir = &repo.common_dir;
    let time = |path: PathBuf| {
        let at = std::fs::metadata(path).ok()?.modified().ok()?;
        let at = at.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        i64::try_from(at.as_secs()).ok()
    };
    let log = time(dir.join("logs/refs/remotes").join(branch));
    // A fetch that failed, or got other branches only, leaves this file as new without the branch.
    let name = branch.split_once('/').map_or(branch, |(_, name)| name);
    let fetch = dir.join("FETCH_HEAD");
    let fetched = std::fs::read_to_string(&fetch)
        .is_ok_and(|text| text.contains(&format!("branch '{name}' of ")));
    let heard = [log, time(fetch).filter(|_| fetched)];
    let made = || {
        let loose = time(dir.join("refs/remotes").join(branch));
        loose.or_else(|| time(dir.join("packed-refs")))
    };
    heard.into_iter().flatten().max().or_else(made)
}

// ---- news ----------------------------------------------------------------------------------------

/// What there is to say about the workflows of commit `tip`. `None`: they were not compared yet.
pub(crate) fn news(repo: &Repo, tip: &str) -> Option<Option<News>> {
    let state = load(&dir_of(repo));
    (state.compared.as_deref() == Some(tip)).then_some(state.news)
}

/// Remember that `tip` was compared, and what came of it. Gives back what nobody saw yet.
pub(crate) fn compared(repo: &Repo, tip: &str, news: Option<News>) -> Option<News> {
    let told = load(&dir_of(repo)).told;
    let news = news.filter(|news| told.as_ref() != Some(&news.key));
    change(repo, |state| {
        state.compared = Some(tip.to_string());
        state.news = news.clone();
    });
    news
}

/// The workflows of a few commits, by commit and file name.
type Kept = BTreeMap<String, BTreeMap<String, String>>;

fn kept_in(repo: &Repo) -> PathBuf {
    dir_of(repo).join("workflows.json")
}

fn load_kept(repo: &Repo) -> Kept {
    match read_json(&kept_in(repo)) {
        Saved::Found(kept) => kept,
        Saved::Missing | Saved::Damaged => Kept::default(),
    }
}

pub(crate) fn kept_workflows(repo: &Repo, commit: &str) -> Option<BTreeMap<String, String>> {
    load_kept(repo).remove(commit)
}

/// Best effort: git is asked again without it.
pub(crate) fn keep_workflows(repo: &Repo, commit: &str, texts: &BTreeMap<String, String>) {
    // Where a few branches began, and the newest commit for each.
    const MOST: usize = 8;
    let mut kept = load_kept(repo);
    if kept.len() >= MOST {
        kept.clear();
    }
    kept.insert(commit.to_string(), texts.clone());
    if std::fs::create_dir_all(dir_of(repo)).is_ok()
        && let Ok(text) = serde_json::to_vec(&kept)
    {
        let _ = preci_core::atomic::write(&kept_in(repo), text);
    }
}

/// `text` was shown to somebody. What it says of the news is not said again.
pub(crate) fn shown(repo: &Repo, text: &str) {
    // A digest breaks a long line, or ends it early.
    const START: usize = 80;
    let bare = |text: &str| -> String { text.split_whitespace().collect() };
    let text = bare(text);
    let is_in = |news: &News| {
        let start: String = bare(&news.text).chars().take(START).collect();
        text.contains(&start)
    };
    if load(&dir_of(repo)).news.as_ref().is_some_and(is_in) {
        change(repo, |state| {
            state.told = state.news.take().map(|news| news.key);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn here(url: &str) -> Here {
        let remotes = Remotes {
            urls: BTreeMap::from([("origin".into(), vec![without_login(url)])]),
            instead: Vec::new(),
        };
        let own = "origin/main".to_string();
        Here::with(own, remotes, &State::default()).ok().unwrap()
    }

    #[test]
    fn another_address_is_another_answer_and_another_password_is_not() {
        let id = |url: &str| here(url).of;
        let plain = id("https://github.com/acme/app.git");
        assert_eq!(id("https://me:hunter2@github.com/acme/app.git"), plain);
        assert_ne!(id("https://github.com/acme/other.git"), plain);
        assert_eq!(
            without_login("git@github.com:acme/app"),
            "git@github.com:acme/app"
        );
        assert_eq!(without_login("file:///srv/a@b.git"), "file:///srv/a@b.git");
        let state = State {
            of: plain,
            branch: "origin/main".into(),
            ..State::default()
        };
        assert!(here("https://github.com/acme/app.git").is_in(&state));
        assert!(!here("https://github.com/acme/other.git").is_in(&state));
    }

    /// `git fetch` asks for the password again each time, and preci can't answer.
    #[test]
    fn the_advice_helps_where_git_wants_a_login() {
        let next = |url: &str, why: &str| try_again(&here(url), why);
        let github = "https://github.com/acme/app.git";
        let login =
            "fatal: could not read Username for 'https://github.com': terminal prompts disabled";
        assert!(next(github, login).contains("`gh auth setup-git`"));
        let other = next("https://git.acme.test/app.git", login);
        assert!(other.contains("credential.helper"), "{other}");
        // As git says it on Linux, when it may ask nobody.
        let none = next(github, "fatal: unable to get password from user");
        assert!(none.contains("`gh auth setup-git`"), "{none}");
        let ssh = "git@github.com: Permission denied (publickey).";
        assert!(next("git@github.com:acme/app", ssh).contains("`ssh-add`"));
        let gone = next(github, "fatal: unable to access: Could not resolve host");
        assert_eq!(gone, "To try again, run `git fetch origin`");
    }
}
