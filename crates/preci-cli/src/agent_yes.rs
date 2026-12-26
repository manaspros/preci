//! A person can let agents approve check commands: the switch for that, and each approval an agent
//! gave with it.
//!
//! Both are in `<config dir>/preci/agent-approvals.json`, never in a repository. Only
//! `preci approve agents on`, with a typed code, turns the switch on. What an agent approved is
//! kept apart from what a person approved (`trusted-commands.json`), so it never counts as that,
//! and `preci approve undo` takes it back.
//!
//! Like the other files there, this one is not tamper-proof.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use preci_client::state::{Saved, lock, read_json, state_dir};
use preci_core::git::Repo;
use preci_core::hash::canonical_hash;
use preci_core::repo_name::RepoName;
use serde::{Deserialize, Serialize};

use crate::trust::{Command, now_text, repo_key};

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct File {
    /// On for all repos on this computer.
    all: bool,
    /// By repo: on, or off although it is on for all.
    repos: BTreeMap<String, bool>,
    approvals: Vec<Yes>,
    /// By repo: what an agent was last shown.
    shown: BTreeMap<String, Shown>,
    /// By repo: the commands that a person said no to when preci asked.
    said_no: BTreeMap<String, Vec<Command>>,
}

/// The code of one showing, and the hash of all that was shown with it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Shown {
    code: String,
    hash: String,
}

impl File {
    fn on_in(&self, key: Option<&str>) -> bool {
        let here = key.and_then(|key| self.repos.get(key));
        here.copied().unwrap_or(self.all)
    }
}

/// What an agent approved of one set of commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Yes {
    /// The same for all sets of one approval.
    pub id: String,
    pub at: String,
    /// The repo it counts in, also for shared checks.
    pub repo: String,
    #[serde(default)]
    pub shared: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    pub commands: Vec<Command>,
    pub reason: String,
    /// What preci knows about the agent.
    pub by: String,
    #[serde(default)]
    pub taken_back: Option<String>,
    /// A person was told that it was taken back.
    #[serde(default)]
    pub heard_back: bool,
}

/// The file. `None` when it would come with the repository: a folder inside it, or one that is named
/// from wherever preci starts.
fn file(repo: Option<&Repo>) -> Option<PathBuf> {
    let dir = state_dir().filter(|dir| dir.is_absolute())?;
    if repo.is_some_and(|repo| is_in(&dir, &repo.root)) {
        return None;
    }
    Some(dir.join("agent-approvals.json"))
}

/// Whether `dir` is in the repo at `root`. A repo that holds the home folder, as some keep their
/// settings, holds preci's folder too and is not meant.
fn is_in(dir: &Path, root: &Path) -> bool {
    let real = |path: &Path| {
        let mut there = path.ancestors();
        let found = there.find_map(|p| Some((p, p.canonicalize().ok()?)));
        match found {
            Some((p, real)) => real.join(path.strip_prefix(p).unwrap_or(Path::new(""))),
            None => path.to_path_buf(),
        }
    };
    let root = real(root);
    let home = preci_agents::home_dir().map(|home| real(&home));
    real(dir).starts_with(&root) && !home.is_some_and(|home| home.starts_with(&root))
}

fn load(repo: Option<&Repo>) -> File {
    match file(repo).map(|path| read_json(&path)) {
        Some(Saved::Found(file)) => file,
        // A damaged file turns everything off.
        _ => File::default(),
    }
}

fn change<T>(repo: Option<&Repo>, edit: impl FnOnce(&mut File) -> T) -> Result<T> {
    let path = file(repo).ok_or_else(|| {
        anyhow!("preci's data folder is not one of this computer's own, so nothing was saved. Unset PRECI_CONFIG_DIR, then run `preci doctor`")
    })?;
    let failed = |e: std::io::Error| {
        anyhow!(
            "could not write {}: {e}. Check that the folder is writable, then run `preci doctor`",
            path.display()
        )
    };
    let _lock = lock(&path).map_err(failed)?;
    let mut file = match read_json::<File>(&path) {
        Saved::Found(file) => file,
        Saved::Missing => File::default(),
        Saved::Damaged => {
            let _ = std::fs::copy(&path, path.with_extension("json.bak"));
            File::default()
        }
    };
    let done = edit(&mut file);
    preci_core::atomic::write(&path, serde_json::to_vec_pretty(&file)?).map_err(failed)?;
    Ok(done)
}

/// Whether a person let agents approve check commands in `repo`.
pub(crate) fn is_on(repo: &Repo) -> bool {
    load(Some(repo)).on_in(Some(&repo_key(repo)))
}

/// Whether it is on for all repos on this computer.
pub(crate) fn is_on_for_all(repo: Option<&Repo>) -> bool {
    load(repo).all
}

/// Turn the switch. Only `preci approve agents on` may pass `on`, after the person said yes.
pub(crate) fn turn(repo: Option<&Repo>, all_repos: bool, on: bool) -> Result<()> {
    let key = repo.map(repo_key);
    change(repo, |file| match (all_repos, key) {
        // What was said for single repos before is gone with it.
        (true, _) => {
            file.all = on;
            file.repos.clear();
        }
        (false, Some(key)) if on || file.all => {
            file.repos.insert(key, on);
        }
        (false, Some(key)) => {
            file.repos.remove(&key);
        }
        (false, None) => {}
    })
}

/// The code under which `hash` is shown in `repo`: the one of the last showing when it showed the
/// same, else a new one. It is random, so nobody can know it before preci has shown it.
pub(crate) fn code_for(repo: &Repo, hash: &str) -> Result<String> {
    let key = repo_key(repo);
    if let Some(shown) = load(Some(repo)).shown.get(&key)
        && shown.hash == hash
    {
        return Ok(shown.code.clone());
    }
    let mut bytes = [0u8; 6];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("no random numbers: {e}"))?;
    let code: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let shown = Shown {
        code: code.clone(),
        hash: hash.to_string(),
    };
    change(Some(repo), |file| {
        file.shown.insert(key, shown);
    })?;
    Ok(code)
}

fn matches(file: &File, key: &str, (code, hash): (&str, &str)) -> bool {
    let shown = file.shown.get(key);
    shown.is_some_and(|shown| shown.code == code && shown.hash == hash)
}

/// Whether `code` is the one under which all of `hash` was shown in `repo`.
pub(crate) fn is_shown(repo: &Repo, code: &str, hash: &str) -> bool {
    matches(&load(Some(repo)), &repo_key(repo), (code, hash))
}

/// Whether an agent may approve in the repo of `r`: the switch is on, and no org has a say.
pub(crate) fn may(repo: &Repo, r: &crate::resolve::Resolved) -> bool {
    is_on(repo) && !crate::resolve::org_may_have_a_say(repo, r)
}

/// A person did not say yes to `commands`.
pub(crate) fn refuse(repo: &Repo, commands: Vec<Command>) {
    let key = repo_key(repo);
    // Where preci's folder can't be used, the switch can't be on either.
    let _ = change(Some(repo), |file| {
        let said_no = file.said_no.entry(key).or_default();
        for command in commands {
            if !said_no.contains(&command) {
                said_no.push(command);
            }
        }
    });
}

/// What a person said no to in `repo` and has not said yes to since.
pub(crate) fn refused(repo: &Repo) -> Vec<Command> {
    let mut file = load(Some(repo));
    file.said_no.remove(&repo_key(repo)).unwrap_or_default()
}

/// A person said yes to `commands`, and that is saved.
pub(crate) fn agreed(repo: &Repo, commands: &[Command]) {
    if !refused(repo).iter().any(|no| commands.contains(no)) {
        return;
    }
    let key = repo_key(repo);
    let _ = change(Some(repo), |file| {
        if let Some(said_no) = file.said_no.get_mut(&key) {
            said_no.retain(|no| !commands.contains(no));
        }
    });
}

/// Keep what an agent approved in `repo`, one set for each place that the commands come from. The
/// id takes it back. `shown` is the code and the hash of the showing, which is used up. `None` when
/// the switch is off by now, the code is, or the person has said no to one of them.
pub(crate) fn record(
    repo: &Repo,
    shown: (&str, &str),
    sets: Vec<(Option<RepoName>, Option<String>, Vec<Command>)>,
    reason: &str,
    by: &str,
) -> Result<Option<String>> {
    let key = repo_key(repo);
    let at = now_text();
    let nanos = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
    let id = {
        let commands: Vec<&Vec<Command>> = sets.iter().map(|set| &set.2).collect();
        canonical_hash(&(nanos.to_string(), &key, commands))
    };
    let id = format!("a_{}", &id[..8]);
    change(Some(repo), |file| {
        if !file.on_in(Some(&key)) || !matches(file, &key, shown) {
            return None;
        }
        // The person may have said no since the caller looked.
        let no = file.said_no.get(&key).map_or(&[][..], Vec::as_slice);
        let refused = sets.iter().any(|(shared, _, commands)| {
            let asked: Vec<&Command> = commands.iter().collect();
            crate::trust::said_no(repo, shared.as_ref(), no, &asked)
        });
        if refused {
            return None;
        }
        file.shown.remove(&key);
        for (shared, commit, commands) in sets {
            file.approvals.push(Yes {
                id: id.clone(),
                at: at.clone(),
                repo: key.clone(),
                shared: shared.map(|name| name.to_string()),
                commit,
                commands,
                reason: reason.to_string(),
                by: by.to_string(),
                taken_back: None,
                heard_back: false,
            });
        }
        Some(id.clone())
    })
}

/// The approvals of agents that stand in `repo`.
pub(crate) fn standing(repo: &Repo) -> Vec<Yes> {
    let key = repo_key(repo);
    let mut all = load(Some(repo)).approvals;
    all.retain(|yes| yes.repo == key && yes.taken_back.is_none());
    all
}

/// What a person is shown: the approvals that stand, and those that were taken back before anybody
/// told them.
pub(crate) fn to_tell(repo: &Repo) -> Vec<Yes> {
    let key = repo_key(repo);
    let mut all = load(Some(repo)).approvals;
    all.retain(|yes| yes.repo == key && !(yes.taken_back.is_some() && yes.heard_back));
    all
}

/// A person was told that `ids` were taken back.
pub(crate) fn heard_back(repo: &Repo, ids: &[String]) {
    let _ = change(Some(repo), |file| {
        for yes in &mut file.approvals {
            if yes.taken_back.is_some() && ids.contains(&yes.id) {
                yes.heard_back = true;
            }
        }
    });
}

/// When and what, for each set that stands for commands from `shared`.
pub(crate) fn sets(repo: &Repo, shared: Option<&RepoName>) -> Vec<(String, Vec<Command>)> {
    let shared = shared.map(ToString::to_string);
    let of = standing(repo)
        .into_iter()
        .filter(|yes| yes.shared == shared);
    of.map(|yes| (yes.at, yes.commands)).collect()
}

/// Take back the approval `id`, or all that stand in `repo`. Returns the ids.
pub(crate) fn take_back(repo: &Repo, id: Option<&str>) -> Result<Vec<String>> {
    let key = repo_key(repo);
    let wanted =
        |yes: &Yes| yes.repo == key && yes.taken_back.is_none() && id.is_none_or(|id| yes.id == id);
    if !standing(repo).iter().any(wanted) {
        return Ok(Vec::new());
    }
    change(Some(repo), |file| {
        let mut ids: Vec<String> = Vec::new();
        for yes in file.approvals.iter_mut().filter(|yes| wanted(yes)) {
            yes.taken_back = Some(now_text());
            if !ids.contains(&yes.id) {
                ids.push(yes.id.clone());
            }
        }
        ids
    })
}
