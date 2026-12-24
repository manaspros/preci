//! Where the remote's default branch is now.
//!
//! `<state>/main/state.json` holds the answer for all worktrees of a repo. A look happens when a push
//! is checked and at `preci run`, at most every [`KEEP`], and takes at most [`LIMIT`]. It gets the
//! commits and moves no ref of the user, so `git status` and `git log origin/main` stay as they were.
//! Without an answer, what was known before counts, and the result says how old that is.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use preci_client::state::{Saved, read_json};
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::proc::command;
use preci_core::report::{count_of, name_some};
use serde::{Deserialize, Serialize};

use crate::shared::{self, KEEP, LIMIT, Stopped, ago, in_short, never_asks, now, within};
use crate::verify::fork::{fetch_of, has_commit, is_shallow, tip_in};

/// How long a look that failed is good for. The network may be back.
const KEEP_FAILED: Duration = Duration::from_secs(60);
/// How long a merge may be tried for.
const TRY_MERGE: Duration = Duration::from_secs(5);
/// git deletes commits that no ref needs after two weeks. Until this age they are sure to be here.
const SURELY_HERE: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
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
    beside: Option<Beside>,
    /// The commit whose workflows were last compared with its `.preci.yml`.
    compared: Option<String>,
    /// What was said about that, so that it isn't said again.
    told: Option<String>,
}

/// What `tip` has that `head` lacks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Beside {
    head: String,
    tip: String,
    commits: usize,
    conflicts: Vec<String>,
}

/// The default branch as the remote gave it.
pub(crate) struct Known {
    pub tip: String,
    /// See [`State::local`].
    pub local: Option<String>,
}

/// `limit`, or what `PRECI_TEST_LOOK_MS` says in a debug build: on a computer that is busy with other
/// tests, a git that works can take longer.
fn no_longer_than(limit: Duration) -> Instant {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("PRECI_TEST_LOOK_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Instant::now() + Duration::from_millis(ms);
    }
    Instant::now() + limit
}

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

fn is_due(repo: &Repo, state: &State) -> bool {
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
    age < 0 || age >= i64::try_from(keep.as_secs()).unwrap_or(i64::MAX)
}

/// Ask the remote for its default branch, if the last look is too long ago. Never fails: what is
/// known then counts, and [`remarks`] says how old it is.
pub(crate) fn look(repo: &Repo) {
    let dir = dir_of(repo);
    if !is_due(repo, &load(&dir)) {
        return;
    }
    let Some(branch) = repo.default_branch().ok().flatten() else {
        return;
    };
    // A local branch: there is no remote to ask.
    let Some((remote, _)) = branch.split_once('/') else {
        return;
    };
    // A ref of a remote that is not set up any more. There is nobody to ask, and nothing to say.
    let mut url = repo.command();
    let url = url.args(["remote", "get-url", remote]).output();
    if url.is_ok_and(|out| !out.status.success()) {
        return;
    }
    // In an org, the signed run asks for itself, right before it signs.
    if crate::resolve::org_of(repo).is_ok_and(|org| org.is_some()) {
        return;
    }
    let until = no_longer_than(LIMIT);
    let Ok(_lock) = shared::locked(&dir, until) else {
        return;
    };
    // Another preci may have looked meanwhile.
    let mut state = load(&dir);
    if state.branch == branch && !is_due(repo, &state) {
        return;
    }
    if state.branch != branch {
        state = State {
            branch: branch.clone(),
            ..State::default()
        };
    }
    let found = ask(repo, remote, until);
    state.looked_at = now();
    match found {
        Ok(found) => {
            (state.name, state.tip) = found.unzip();
            state.local = repo.commit_of(&branch).ok().flatten();
            state.seen_at = state.looked_at;
            state.failed = None;
        }
        Err(Stopped::Failed(why) | Stopped::Limit(why)) => state.failed = Some(why),
    }
    save(&dir, &state);
}

/// The remote's default branch by its name there, and its newest commit, which is here then. `None`:
/// it has none.
fn ask(repo: &Repo, remote: &str, until: Instant) -> Result<Option<(String, String)>, Stopped> {
    let git = |args: &[&str]| {
        let mut cmd = never_asks(repo.command(), || repo.command());
        // Newer git writes `refs/remotes/<remote>/HEAD` on a fetch.
        cmd.args(["-c", &format!("remote.{remote}.followRemoteHEAD=never")]);
        cmd.args(args).env("LC_ALL", "C");
        within(cmd, until, || None)?.said()
    };
    let said = git(&["ls-remote", "--symref", remote, "HEAD"])?;
    let said = String::from_utf8_lossy(&said);
    let Some((branch, tip)) = tip_in(&said) else {
        return Ok(None);
    };
    if !has_commit(repo, tip) {
        git(&fetch_of(remote, branch))?;
        if !has_commit(repo, tip) {
            return Err(Stopped::Failed("it changed at the same time".into()));
        }
    }
    let name = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    Ok(Some((name.to_string(), tip.to_string())))
}

/// What the last look found for `branch`. `None` when it is not known, or not here any more.
pub(crate) fn known(repo: &Repo, branch: &str) -> Option<Known> {
    let state = load(&dir_of(repo));
    let tip = state.tip.filter(|_| state.branch == branch)?;
    let sure = (0..SURELY_HERE).contains(&(now() - state.seen_at));
    (sure || has_commit(repo, &tip)).then_some(Known {
        tip,
        local: state.local,
    })
}

/// What a result has to say about the default branch: that it could not be asked, and that it has
/// commits that `HEAD` lacks. One line each.
pub(crate) fn remarks(repo: &Repo) -> Vec<String> {
    let mut lines = Vec::new();
    let state = load(&dir_of(repo));
    let Some((remote, name)) = state.branch.split_once('/') else {
        return lines;
    };
    let name = state.name.as_deref().unwrap_or(name);
    if let Some(why) = &state.failed {
        let fetched = fetched_at(repo, &state.branch).unwrap_or_default();
        let age = ago(now() - fetched.max(state.seen_at));
        lines.push(format!(
            "could not ask `{remote}` for its newest `{name}`, so the checks are the ones known from {age}. To try again, run `git fetch {remote}`. The reason: {}",
            in_short(why)
        ));
    }
    if let Some(beside) = beside(repo, &state).filter(|b| b.commits > 0) {
        let conflicts = match beside.conflicts.is_empty() {
            true => String::new(),
            false => format!(
                ", and merging them would conflict in {}",
                name_some(&beside.conflicts)
            ),
        };
        lines.push(format!(
            "`{name}` has {} that this branch does not have{conflicts}",
            count_of(beside.commits, "commit")
        ));
    }
    lines
}

/// Whether a commit has all that is on the remote's default branch now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HasMain {
    Yes,
    /// `branch` is the default branch's name on the remote, and `command` brings its commits into the
    /// branch that is checked out: by a merge or a rebase, as the person's git is set.
    No {
        branch: String,
        command: String,
    },
    /// Why nobody can tell. A sentence with what to do, or two.
    Unknown(String),
}

/// Whether `commit` contains the remote's default branch. Asks the remote if the last answer is older
/// than a few minutes, in the bounded time of [`look`]. Only an answer of the remote is a reason to
/// say yes, so after a look that failed the answer is [`HasMain::Unknown`].
pub fn has_main(repo: &Repo, commit: &str) -> HasMain {
    look(repo);
    let state = load(&dir_of(repo));
    let Some((remote, name)) = state.branch.split_once('/') else {
        return HasMain::Unknown(
            "preci knows no default branch of a remote here. Get it with `git fetch`.".into(),
        );
    };
    let name = state.name.as_deref().unwrap_or(name);
    let again = format!("To try again, run `git fetch {remote}`.");
    if let Some(why) = &state.failed {
        return HasMain::Unknown(format!(
            "preci could not ask `{remote}` for its newest `{name}`: {}. {again}",
            in_short(why)
        ));
    }
    if is_due(repo, &state) {
        return HasMain::Unknown(format!(
            "another preci is still asking `{remote}` for its newest `{name}`. {again}"
        ));
    }
    let Some(tip) = state.tip.as_ref().and_then(|_| crate::resolve::tip(repo)) else {
        return HasMain::Unknown(format!(
            "`{remote}` has no default branch with a commit. Look at it with `git remote show {remote}`."
        ));
    };
    let mut ask = repo.command();
    let asked = ask.args(["merge-base", "--is-ancestor", &tip, commit]);
    match asked.output().ok().and_then(|out| out.status.code()) {
        Some(0) => HasMain::Yes,
        // It may be in the part of the history that is not here.
        Some(1) if is_shallow(repo) => HasMain::Unknown(format!(
            "this clone doesn't have the whole history, so nobody can tell whether the commit has the newest `{name}`. Get it with `git fetch --unshallow {remote}`."
        )),
        Some(1) => HasMain::No {
            branch: name.to_string(),
            command: catch_up(repo, remote, name, &tip),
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
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_lowercase();
        (!text.is_empty()).then_some(text)
    };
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
fn beside(repo: &Repo, state: &State) -> Option<Beside> {
    let head = repo.head().ok()?;
    let tip = crate::resolve::tip(repo)?;
    if let Some(found) = state.beside.as_ref()
        && found.head == head
        && found.tip == tip
    {
        return Some(found.clone());
    }
    let mut count = repo.command();
    let count = count.args(["rev-list", "--count", &tip, "--not", &head]);
    let out = count.output().ok().filter(|out| out.status.success())?;
    let commits = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    let conflicts = match commits {
        0 => Vec::new(),
        _ => conflicts(repo, &head, &tip).unwrap_or_default(),
    };
    let found = Beside {
        head,
        tip,
        commits,
        conflicts,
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
        .env("LC_ALL", "C");
    let done = within(cmd, no_longer_than(TRY_MERGE), || None).ok()?;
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

/// Whether the workflows of commit `tip` still have to be compared with its `.preci.yml`.
pub(crate) fn is_compared(repo: &Repo, tip: &str) -> bool {
    load(&dir_of(repo)).compared.as_deref() == Some(tip)
}

/// Remember that `tip` was compared, and what there is to say about it. `true` when that is news.
pub(crate) fn compared(repo: &Repo, tip: &str, what: Option<&str>) -> bool {
    let mut news = false;
    change(repo, |state| {
        state.compared = Some(tip.to_string());
        if let Some(what) = what {
            news = state.told.as_deref() != Some(what);
            state.told = Some(what.to_string());
        }
    });
    news
}
