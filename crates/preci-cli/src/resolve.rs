//! Which checks to run, and whether they are the ones the base branch and the org or the shared
//! checks define (spec §6.3 and §8).

use preci_core::proc::{Held as _, Input};
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::contacts::{self, Held};
use crate::main_branch;
use crate::pipeline::PipelineError;
use crate::shared;
use crate::trust::{
    APPROVE, Command, Own, Source, add_missing, check_command, commands_of, through_proxy,
};
use crate::verify::fork::{fetch_tip, is_shallow};
use anyhow::{Result, anyhow};
use indexmap::IndexMap;
use preci_client::bundle::{BundleState, Current, bundle_with_notes};
use preci_core::config::{
    CheckDef, Config, ConfigError, GuardMode, Mode, OrgRef, Trigger, Where, parse_config,
};
use preci_core::git::{self, GitError, Object, Repo};
use preci_core::hash::canonical_hash;
use preci_core::policy::{
    Effective, NoEffect, Off, OrgPolicy, PolicyLayer, PolicySet, Stage, check_names, effective,
    same_commands, switch_off,
};
use preci_core::repo_name::RepoName;
use preci_core::report::{CheckResult, CheckStatus, Compliance, OffCheck, count_of};
use preci_core::retry::again;
use preci_discover::DiscoverError;

const REPO_CONFIG: &str = ".preci.yml";

/// What preci does about detected checks, and what `preci init` writes.
pub const DEFAULT_MODE: Mode = Mode::Block;
pub const DEFAULT_GUARD: GuardMode = GuardMode::Warn;

/// What to run, and how it relates to the approved config.
pub struct Resolved {
    /// What to say about shared checks or a server that the default branch names or dropped.
    pub addresses: Vec<String>,
    pub config: Config,
    pub compliance: Compliance,
    pub base: Option<String>,
    /// Set when the repo belongs to an org and there is a policy to apply.
    pub org: Option<OrgContext>,
    /// Set when the repo uses shared checks and there is a copy of them.
    pub shared: Option<SharedContext>,
    /// That the shared checks do not run, and why.
    pub shared_missing: Option<String>,
    /// That these are not the newest checks of the default branch, and why.
    pub broken: Option<String>,
    /// Set when the repo belongs to an org and there is no policy to apply.
    pub no_policy: Option<NoPolicy>,
    /// Where the config comes from, as far as an error later in a push needs to know.
    pub basis: Basis,
    /// The checks that are off, by name. They are not in `config`.
    pub off: BTreeMap<String, Off>,
    /// The file each check comes from. Empty without an org and shared checks.
    pub origins: BTreeMap<String, String>,
    /// Remarks for a person. In an org repo each ends with a command.
    pub notes: Vec<String>,
    /// The hash of `config`. In an org repo, what the server compares: it leaves out the `org`
    /// block and the `warn` that stage `report` applies here, and covers the protected paths.
    pub hash: String,
    /// The approved commands that a person has to agree to. See [`crate::trust`].
    pub sources: Vec<Source>,
    /// Set when these are checks that were approved earlier, because newer ones wait: what to say.
    pub waits: Option<String>,
}

impl Resolved {
    /// Say that these stand in for `newer`, which wait for a person. The result is no pass of the
    /// checks of the default branch as they are now.
    pub(crate) fn held_back(&mut self, repo: &Repo, newer: &Config, said_no: bool) {
        let changed = |(name, def): (&String, &CheckDef)| {
            let before = self.config.checks.get(name);
            let same = before.is_some_and(|b| {
                check_command(b, &b.run, false) == check_command(def, &def.run, false)
            });
            (!same && def.r#where != Where::Remote).then(|| format!("`{name}`"))
        };
        let names: Vec<String> = newer.checks.iter().filter_map(changed).collect();
        let names = match names.is_empty() {
            true => String::new(),
            false => format!(" ({})", names.join(", ")),
        };
        let branch = repo.default_branch().ok().flatten();
        let branch = branch.as_deref().unwrap_or("the default branch");
        let line = match (said_no, crate::agent_yes::may(repo, self)) {
            (true, _) => format!(
                "newer checks from {branch} wait for a person{names}, who said no to one of their commands when preci asked, so the ones approved earlier ran. Ask the user to run in a terminal: {APPROVE}"
            ),
            (false, false) => format!(
                "newer checks from {branch} wait for a person{names}, so the ones approved earlier ran. Ask the user to run in a terminal: {APPROVE}"
            ),
            (false, true) => format!(
                "newer checks from {branch} are not approved yet{names}, so the ones approved earlier ran. A person lets agents approve them: {APPROVE}"
            ),
        };
        // The human view shows the notes, an agent's the remarks.
        self.notes.insert(0, line.clone());
        self.waits = Some(line);
        self.compliance = Compliance::Stale;
    }

    /// What the org policy or the shared checks say for this repo, without edits made here.
    pub fn approved(&self) -> Option<&Effective> {
        let org = self.org.as_ref().map(|org| &org.approved);
        org.or(self.shared.as_ref().map(|shared| &shared.approved))
    }

    /// `file` for a person: with the repo it is in, unless that is this one.
    pub fn place(&self, file: &str) -> String {
        match (&self.shared, &self.org) {
            _ if file == REPO_CONFIG => file.to_string(),
            (Some(shared), _) => format!("{file} in {}", shared::shown(&shared.repo)),
            (None, Some(_)) => format!("{file} in the org policy"),
            (None, None) => file.to_string(),
        }
    }

    /// What the result of a run can't say by itself. See [`Remarks::lines`].
    pub fn remarks(&self) -> Remarks {
        let approved = self.approved();
        Remarks {
            old: self.shared.as_ref().and_then(|shared| shared.old.clone()),
            broken: self.broken.clone(),
            no_effect: approved.map_or_else(Vec::new, |a| a.no_effect.clone()),
            whose: if self.org.is_some() {
                "org's"
            } else {
                "shared"
            },
            edited: self.compliance == Compliance::Modified,
            waits: self.waits.clone(),
        }
    }

    /// The checks of this repo that are off. A name that is off without there being such a check
    /// here is left out.
    pub fn off_checks(&self) -> Vec<OffCheck> {
        let defined = self.off.iter().filter(|(_, off)| off.def.is_some());
        defined
            .map(|(name, off)| OffCheck {
                name: name.clone(),
                by: self.place(&off.file),
                reason: off.reason.clone(),
                again: off.again.clone(),
            })
            .collect()
    }
}

/// See [`Resolved::basis`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// Neither the default branch nor the working copy has a `.preci.yml`. The checks were found.
    Found,
    /// The approved config, and an org policy or shared checks in it are the newest ones.
    Approved,
    /// An edited config, one that nobody approved yet, or one with an old or missing part.
    Unsure,
}

impl Resolved {
    /// Whether a push goes ahead when an error leaves these checks without a result.
    pub fn errors_pass(&self) -> bool {
        match self.basis {
            Basis::Found => true,
            Basis::Approved => self.config.mode != Mode::Block,
            Basis::Unsure => false,
        }
    }
}

/// The config can't be used until a person changes something, and it isn't preci's own failure.
/// A hook stops the push for it and says why.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Blocked(pub String);

/// Something here can't be read, so preci doesn't know which checks count. That holds a push, too.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Unread(pub String);

/// A file that preci only searches for checks can't be read, in a repo without a `.preci.yml`. Such a
/// repo doesn't use preci, so this holds no push.
#[derive(Debug, thiserror::Error)]
#[error("preci looked for checks here, because there is no .preci.yml, and {0}")]
pub struct Unsearched(pub String);

/// There is no org policy to go by. The checks of the repo's own `.preci.yml` run then. When it has
/// none, nobody knows whether the policy has some: that is not the same as "no checks".
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("preci doesn't know which checks count here, because it has no org policy to go by: {why}")]
pub struct NoPolicy {
    /// Ends in a command.
    pub why: String,
    /// Without a login, or while the server is down, everybody must still be able to push. A push
    /// goes ahead then and says that nothing was checked.
    pub push_goes_ahead: bool,
}

/// An error of git where "there is none" would change which checks run.
pub(crate) fn read<T>(answer: git::Result<T>) -> Result<T> {
    answer.map_err(|e| {
        let cause = e.in_short();
        let cause = cause.trim_end_matches('.');
        Unread(match e {
            // Says which command helps.
            GitError::NotTrusted { .. } | GitError::Spawn(_) | GitError::Filter { .. } => {
                format!("{cause}.")
            }
            _ => format!(
                "git could not tell which checks count here: {cause}. Try again. If it happens again, run `preci doctor`."
            ),
        })
        .into()
    })
}

/// The commit that is checked out. A repo without one has nothing to check.
pub(crate) fn head_of(repo: &Repo) -> Result<String> {
    read(repo.head_if_any())?.ok_or_else(|| PipelineError::NoCommits.into())
}

/// The org policy that applies to a repo.
pub struct OrgContext {
    pub server: String,
    pub repo: RepoName,
    pub bundle_version: u64,
    pub stage: Stage,
    pub approved: Effective,
    pub protected: Vec<String>,
    /// Why the server won't take a result for this commit, and the command that helps: the default
    /// branch has another `.preci.yml` by now than this branch started from, or the two have no
    /// commit in common.
    pub outdated: Option<String>,
}

/// The shared checks that a repo uses.
pub struct SharedContext {
    /// See [`shared::Current::old`].
    pub old: Option<String>,
    /// The central repo.
    pub repo: RepoName,
    /// Its commit that is in use.
    pub commit: String,
    pub stage: Stage,
    pub approved: Effective,
}

/// What a commit has as `.preci.yml`. `None`: no such file. The error says why nobody can tell, which
/// is something else: a commit that is not here, or a file that a clone without all files lacks.
type Text = Result<Option<String>, String>;

/// The default branch, as far as this computer knows it.
struct Main {
    /// Its name here, such as `origin/main`.
    branch: Option<String>,
    /// The commit to read it at: see [`Main::of`].
    tip: Option<String>,
    /// The commit the change is measured against: the merge-base of `HEAD` and the branch. `None`
    /// when there is no default branch or no common history (a shallow clone, a new repo).
    base: Option<String>,
    /// `.preci.yml` at `tip`.
    now: Text,
    /// The same at `base`, once someone needs it.
    before: OnceCell<Text>,
}

/// The `.preci.yml` that everybody goes by.
#[derive(Default)]
struct Approved {
    text: Option<String>,
    /// Why it isn't the one on the default branch now.
    note: Option<String>,
}

impl Main {
    /// The commit that [`ask_for_tip`] or [`main_branch::look`] found, unless the local copy of the
    /// branch has moved past it since. One that was ahead already is wrong: the server sees the
    /// remote.
    ///
    /// Nothing here goes over the network, also in a clone without all files.
    fn of(repo: &Repo) -> Result<Main> {
        let quiet = &repo.offline();
        let known = read(main_branch::known(quiet))?;
        let asked = {
            let tips = TIPS.lock().unwrap_or_else(PoisonError::into_inner);
            tips.get(&repo.root).cloned()
        };
        let (id, local) = match asked {
            Some(Tip { id, local }) => (Some(id), local),
            None => (known.tip, known.local),
        };
        let mut main = Main {
            branch: known.branch.clone(),
            tip: None,
            base: None,
            now: Ok(None),
            before: OnceCell::new(),
        };
        let Some(branch) = known.branch else {
            return Ok(main);
        };
        let own = known.own.as_deref().unwrap_or(&branch);
        // In full: a tag named like the branch must not be read for it.
        let (full, own_full) = (read(quiet.exact(&branch))?, read(quiet.exact(own))?);
        let spec = |id: &str| (format!("{id}^{{commit}}"), format!("{id}:{REPO_CONFIG}"));
        // An empty name is there to keep the places: it stands for nothing.
        let (tip, tip_file) = spec(id.as_deref().unwrap_or("0000000"));
        let (local_tip, local_file) = spec(&full);
        let (own_tip, own_file) = spec(&own_full);
        let mut names = vec![&*tip, &tip_file, &local_tip, &local_file];
        if own != branch {
            names.extend([&*own_tip, &own_file]);
        }
        let mut found = read(quiet.objects(&names))?.into_iter();
        let mut next = || {
            let (commit, file) = (found.next().flatten(), found.next().flatten());
            commit.map(|commit| (commit.id, file))
        };
        let (tip, here, own_here) = (next(), next(), next());
        // Not the older one that is here: nobody would hear of it.
        if let (Some(id), None) = (&id, &tip) {
            return Err(Blocked(format!(
                "git can't read {id}, the newest commit of `{branch}`, so nobody can tell which checks count. Run `git fetch`, then try again."
            ))
            .into());
        }
        let here_id = here.as_ref().map(|(id, _)| id.clone());
        let is_past = |tip: &str| {
            let moved = here_id.is_some() && here_id != local && here_id.as_deref() != Some(tip);
            Ok::<_, anyhow::Error>(moved && !known.renamed && read(quiet.is_ancestor(tip, &full))?)
        };
        let found = match tip {
            Some(tip) if !is_past(&tip.0)? => Some(tip),
            _ => here,
        };
        let found = found.or_else(|| {
            // A fork whose parent was never fetched.
            main.branch = known.own.clone();
            own_here
        });
        let Some((tip, file)) = found else {
            main.now = Err("no commit of it is here".into());
            return Ok(main);
        };
        main.now = text_of(quiet, &tip, file);
        main.base = read(quiet.merge_base(&tip))?;
        main.tip = Some(tip);
        Ok(main)
    }

    fn at_base(&self, repo: &Repo) -> &Text {
        self.before.get_or_init(|| match &self.base {
            None => Ok(None),
            Some(base) if Some(base) == self.tip.as_ref() => self.now.clone(),
            Some(base) => read_at(&repo.offline(), base),
        })
    }

    /// The approved `.preci.yml`: the one on the default branch now, wherever this branch started, so
    /// that everybody runs the same. What a branch changes is still counted from `base`.
    ///
    /// When it can't be used, the one that this branch started from counts, also if that means there
    /// was none: a mistake that someone merged would stop everyone's pushes otherwise. The note says
    /// so. When nobody can tell what is there, that is an error, because the push would choose its
    /// own checks otherwise.
    fn approved(&self, repo: &Repo) -> Result<Approved> {
        let branch = self.branch.as_deref().unwrap_or_default();
        let (why, broken) = match &self.now {
            Ok(None) => return Ok(Approved::default()),
            Ok(Some(text)) => match parse_config(text) {
                Ok(_) => {
                    return Ok(Approved {
                        text: Some(text.clone()),
                        note: None,
                    });
                }
                Err(why) => (why.to_string(), Some(text)),
            },
            Err(why) => (why.clone(), None),
        };
        // A sentence goes on after it.
        let why = why.lines().next().unwrap_or_default().trim_end_matches('.');
        let as_it_is = |text: &String| Approved {
            text: Some(text.clone()),
            note: None,
        };
        let older = match (self.at_base(repo), &self.base) {
            _ if self.base == self.tip => None,
            (Ok(Some(text)), _) => parse_config(text).is_ok().then(|| Some(text.clone())),
            // The branch began before the file did. Only with a mistake in it is that sure.
            (Ok(None), Some(_)) if broken.is_some() => Some(None),
            _ => None,
        };
        match (older, broken) {
            (Some(text), Some(_)) => {
                let used = match text {
                    Some(_) => "the one from where this branch began is used",
                    None => "this branch, which began before it, goes on without it",
                };
                Ok(Approved {
                    text,
                    note: Some(format!(
                        "the .preci.yml on `{branch}` can't be read, so {used}. The reason: {why}. Correct it there, or run `preci propose` with a correct one."
                    )),
                })
            }
            (Some(text), None) => {
                // A fetch gets no file into a clone without all files; this does.
                let at = self.tip.as_deref().unwrap_or(branch);
                Ok(Approved {
                    text,
                    note: Some(format!(
                        "the newest .preci.yml of `{branch}` is not on this computer, so the one from where this branch began is used. The reason: {why}. To get it, run `git show {at}:{REPO_CONFIG}`"
                    )),
                })
            }
            // A person repairs it here.
            (None, Some(text)) => Ok(as_it_is(text)),
            (None, None) => {
                let at = self.tip.as_deref().unwrap_or(branch);
                Err(Blocked(format!(
                    "the .preci.yml of `{branch}` is not on this computer, so nobody can tell which checks count ({why}). Get it with `git show {at}:{REPO_CONFIG}`, then push again."
                ))
                .into())
            }
        }
    }
}

/// `file` is what git gave for `.preci.yml` at the commit `rev`.
fn text_of(quiet: &Repo, rev: &str, file: Option<Object>) -> Text {
    if let Some(file) = file {
        return String::from_utf8(file.content)
            .map(Some)
            .map_err(|_| "it is not UTF-8 text".to_string());
    }
    match quiet.has_file(rev, REPO_CONFIG) {
        Ok(false) => Ok(None),
        Ok(true) => Err("this clone lacks some files, and this one could not be fetched".into()),
        Err(e) => Err(format!("git can't read that commit: {e}")),
    }
}

fn read_at(quiet: &Repo, rev: &str) -> Text {
    let spec = format!("{rev}:{REPO_CONFIG}");
    let found = quiet.objects(&[&spec]).map_err(|e| e.to_string())?;
    text_of(quiet, rev, found.into_iter().next().flatten())
}

/// The commit the change is measured against, see [`Main::base`], and the default branch.
pub(crate) fn base_and_branch(repo: &Repo) -> Option<(String, String)> {
    let main = Main::of(repo).ok()?;
    Some((main.base?, main.branch?))
}

/// The newest commit of the remote's default branch, as far as it is known here. `None` when that is
/// a local branch.
pub(crate) fn tip(repo: &Repo) -> Option<String> {
    let main = Main::of(repo).ok()?;
    main.branch?.contains('/').then_some(())?;
    main.tip
}

/// The default branch's newest commit as the remote gave it.
#[derive(Clone)]
struct Tip {
    id: String,
    /// The commit of the local copy of the branch at that time.
    local: Option<String>,
}

/// By repo. Nothing is kept when the remote gave no answer.
static TIPS: Mutex<BTreeMap<PathBuf, Tip>> = Mutex::new(BTreeMap::new());

/// Asks the remote for its default branch, so that [`resolve`] measures against what the server
/// sees from now on, not against an old `origin/main`. No ref moves. The error says what to do; the
/// local copy of the branch is used then.
pub(crate) fn ask_for_tip(repo: &Repo) -> Result<String, String> {
    // Without the local commit, nobody could tell later whether the branch moved past the tip.
    let local = main_branch::known(repo).and_then(|known| match known.branch {
        Some(branch) => repo.commit_of(&branch),
        None => Ok(None),
    });
    let (tip, local) = match local {
        Ok(local) => (fetch_tip(repo), local),
        Err(e) => (Err(e.to_string()), None),
    };
    let mut tips = TIPS.lock().unwrap_or_else(PoisonError::into_inner);
    match &tip {
        Ok(id) => {
            let id = id.clone();
            tips.insert(repo.root.clone(), Tip { id, local });
        }
        Err(_) => {
            tips.remove(&repo.root);
        }
    }
    tip
}

/// Whether a remote has `commit`, as far as this computer knows.
pub(crate) fn on_a_remote(repo: &Repo, commit: &str) -> bool {
    if preci_agents::signoff::is_pushed(repo, commit).unwrap_or(false) {
        return true;
    }
    // The answer of the remote can be newer than the local copy of its branch.
    let tips = TIPS.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(tip) = tips.get(&repo.root).map(|tip| tip.id.clone()) else {
        return false;
    };
    drop(tips);
    let mut ask = repo.command();
    let asked = ask.args(["merge-base", "--is-ancestor", commit, &tip]);
    asked
        .held_output(Input::Nothing)
        .is_ok_and(|out| out.status.success())
}

/// The commit whose own failures may be called "also fails on the base branch", given the commit
/// `base` that the change is measured against. `None` when that is only `HEAD` itself: a commit
/// made on `main` in a repo without a remote is part of the local `main`, so comparing the two
/// would blame the base for everything the commit broke.
pub(crate) fn label_base(repo: &Repo, head: &str, base: Option<&str>) -> Option<String> {
    let base = base?;
    let branch = repo.default_branch().ok().flatten()?;
    let current = repo.current_branch().ok().flatten();
    let itself = base == head
        && matches!(branch.as_str(), "main" | "master")
        && current.is_none_or(|c| c == branch);
    (!itself).then(|| base.to_string())
}

/// [`resolve`] for callers that need only the config.
pub fn resolve_config(repo: &Repo) -> Result<(Config, Compliance, Option<String>)> {
    let r = resolve(repo)?;
    Ok((r.config, r.compliance, r.base))
}

/// Work out the config to run, how it relates to the approved one, and the base commit.
///
/// A repo belongs to an org when `.preci.yml` at the tip of its default branch has an `org`
/// block, and it uses shared checks when that file has `shared`. Neither is ever read from anywhere
/// else: a feature branch could name other keys or another repo. Without them, nothing here touches
/// the network.
pub fn resolve(repo: &Repo) -> Result<Resolved> {
    let working = read_working_copy(repo)?;
    resolve_with(repo, |_| working.clone())
}

/// [`resolve`] as if the working copy's `.preci.yml` were the one of the base branch.
pub fn resolve_approved(repo: &Repo) -> Result<Resolved> {
    resolve_with(repo, |at_base| at_base.cloned())
}

/// What a push is checked with: the version on the default branch now, so that a push can't choose its
/// own checks. The first `.preci.yml` of a repo is used as it is written, and so is one that repairs a
/// file which can't be read.
pub fn resolve_for_push(repo: &Repo) -> Result<Resolved> {
    match has_approved(repo)? {
        true => resolve_approved(repo),
        false => resolve(repo),
    }
}

/// Whether the default branch has a `.preci.yml` that can be used. Also when nobody can tell what is
/// in it: then it is not up to the push.
pub(crate) fn has_approved(repo: &Repo) -> Result<bool> {
    Ok(match Main::of(repo)?.approved(repo) {
        Ok(approved) => approved
            .text
            .is_some_and(|text| parse_config(&text).is_ok()),
        Err(_) => true,
    })
}

/// Whether the remote's default branch contains `rev`, as far as it is known here.
pub(crate) fn is_on_main(repo: &Repo, rev: &str) -> bool {
    tip(repo).is_some_and(|tip| contains(repo, &tip, rev).unwrap_or(false))
}

/// Whether the default branch surely has no `.preci.yml` at all.
pub(crate) fn has_no_config(repo: &Repo) -> bool {
    let approved = Main::of(repo).and_then(|main| main.approved(repo));
    approved.is_ok_and(|approved| approved.text.is_none())
}

/// `.preci.yml` at `rev`. `None` when it isn't there, or without a `rev`.
pub(crate) fn config_at(repo: &Repo, rev: Option<&str>) -> Result<Option<String>> {
    match rev {
        Some(rev) => read(repo.show(rev, REPO_CONFIG)),
        None => Ok(None),
    }
}

/// `working` gives the working copy's `.preci.yml` from the one on the base branch.
fn resolve_with(
    repo: &Repo,
    working: impl Fn(Option<&String>) -> Option<String>,
) -> Result<Resolved> {
    preci_core::proc::tripwire("config");
    resolve_from(repo, Main::of(repo)?, working)
}

/// The checks as the default branch had them at `commit`, the whole `.preci.yml` and nothing of
/// the one now or of the one here. `None` when it can't be read.
pub(crate) fn resolve_at(repo: &Repo, commit: &str) -> Result<Option<Resolved>> {
    let Ok(Some(text)) = read_at(&repo.offline(), commit) else {
        return Ok(None);
    };
    if parse_config(&text).is_err() {
        return Ok(None);
    }
    let mut main = Main::of(repo)?;
    // Asked before that text stands in for what the checkout itself names.
    if !home_of(repo, &main, Some(&text))?.held.is_empty() {
        return Ok(None);
    }
    main.now = Ok(Some(text.clone()));
    main.before = OnceCell::from(Ok(Some(text.clone())));
    resolve_from(repo, main, move |_| Some(text.clone())).map(Some)
}

/// Whether the `.preci.yml` of `commit` can be read, or surely is not there.
pub(crate) fn reads_whole(repo: &Repo, commit: &str) -> bool {
    match read_at(&repo.offline(), commit) {
        Ok(Some(text)) => parse_config(&text).is_ok(),
        Ok(None) => true,
        Err(_) => false,
    }
}

/// The commit of the default branch as known here, and the one where this branch started from it.
pub(crate) fn main_commits(repo: &Repo) -> Result<(Option<String>, Option<String>)> {
    let main = Main::of(repo)?;
    Ok((main.tip, main.base))
}

/// Whether the history of `newer` has `older`.
pub(crate) fn contains(repo: &Repo, newer: &str, older: &str) -> Result<bool> {
    read(repo.offline().is_ancestor(older, newer))
}

fn resolve_from(
    repo: &Repo,
    main: Main,
    working: impl Fn(Option<&String>) -> Option<String>,
) -> Result<Resolved> {
    let Approved {
        text: approved,
        note: broken,
    } = main.approved(repo)?;
    let home = home_of(repo, &main, approved.as_deref())?;
    let Home {
        config: home,
        held,
        removed,
    } = home;
    let before = || main.at_base(repo).as_ref().ok().cloned().flatten();
    if let Some((home, branch)) = &home
        && let Some(org) = &home.org
    {
        // Never "no file" for one that can't be read: that would take the repo's own checks away.
        let at_base = main.at_base(repo).clone().map_err(|why| {
            let base = main.base.as_deref().unwrap_or("HEAD");
            Blocked(format!(
                "the .preci.yml where this branch began is not on this computer, so nobody can tell which checks count ({why}). Get it with `git show {base}:{REPO_CONFIG}`, then push again."
            ))
        })?;
        // The server goes by the default branch as it is now, mistakes included.
        let on_tip = main.now.clone().ok().flatten().or(approved);
        let mut resolved = in_org(
            repo,
            main.base.clone(),
            at_base,
            on_tip,
            working,
            org,
            branch,
        )?;
        if let Some(shared) = &home.shared {
            resolved.notes.push(format!(
                "`shared` is not used, because the signed policy of `org.server` counts here. Remove one of the two from .preci.yml (shared: {}), then run `preci propose`.",
                shared::shown(shared)
            ));
        }
        resolved.notes.extend(broken.clone());
        resolved.broken = broken;
        say_held(&mut resolved, &held, removed);
        return Ok(resolved);
    }
    let local = working(approved.as_ref());
    // A file that nobody edited here is no edit, although the default branch has a newer one by now.
    let local = match same_text(approved.as_ref(), local.as_ref())
        || same_text(before().as_ref(), local.as_ref())
    {
        true => approved.clone(),
        false => local,
    };
    let mut resolved = match home {
        Some((
            Config {
                shared: Some(shared),
                ..
            },
            branch,
        )) => with_shared(repo, &main, approved, local, &shared, &branch)?,
        _ => without_org(repo, &main, approved, local)?,
    };
    resolved.notes.extend(broken.clone());
    resolved.broken = broken.or(resolved.broken);
    say_held(&mut resolved, &held, removed);
    Ok(resolved)
}

/// A run that goes by another address than the default branch names is not one of its checks.
fn say_held(resolved: &mut Resolved, held: &[Held], removed: Vec<String>) {
    if !held.is_empty() {
        resolved.compliance = Compliance::Modified;
    }
    resolved.addresses = held.iter().map(Held::line).chain(removed).collect();
}

fn same_text(a: Option<&String>, b: Option<&String>) -> bool {
    a.map(|text| lines(text)) == b.map(|text| lines(text))
}

/// [`with_org`] with the `.preci.yml` that the server goes by.
fn in_org(
    repo: &Repo,
    base: Option<String>,
    at_base: Option<String>,
    on_tip: Option<String>,
    working: impl Fn(Option<&String>) -> Option<String>,
    org: &OrgRef,
    branch: &str,
) -> Result<Resolved> {
    // Without the commit where the branch started, a shallow clone can't tell whether it is
    // outdated. Signing asks for the history then.
    let unknown = base.is_none();
    let head = read(repo.head_if_any())?;
    let unrelated = unknown && head.is_some() && !is_shallow(repo);
    let current = unknown
        || same_checks(at_base.as_deref(), on_tip.as_deref())
        || same_checks(
            config_at(repo, head.as_deref())?.as_deref(),
            on_tip.as_deref(),
        );
    // A file that nobody edited here is no edit, although the default branch has a newer comment
    // or key by now.
    let untouched = same_text(at_base.as_ref(), working(at_base.as_ref()).as_ref());
    let (approved, outdated) = if unrelated {
        (on_tip, Some(no_common_commit(branch)))
    } else if current {
        (on_tip, None)
    } else {
        (at_base, Some(update_branch(branch)))
    };
    let working = if untouched {
        approved.clone()
    } else {
        working(approved.as_ref())
    };
    let mut resolved = with_org(repo, base, approved, working, org, branch)?;
    if let (Some(why), Some(org)) = (outdated, &mut resolved.org) {
        resolved.notes.push(why.clone());
        if resolved.compliance == Compliance::Compliant {
            resolved.compliance = Compliance::Stale;
        }
        org.outdated = Some(why);
    }
    Ok(resolved)
}

/// Whether two versions of `.preci.yml` ask for the same, as the server compares them. The `org`
/// block counts from the default branch alone.
fn same_checks(a: Option<&str>, b: Option<&str>) -> bool {
    let read = |text: Option<&str>| {
        let config = parse_config(text.unwrap_or("version: 1")).ok()?;
        Some(Config {
            org: None,
            ..config
        })
    };
    a == b || read(a).is_some_and(|a| read(b).is_some_and(|b| a == b))
}

/// `branch` is a remote's default branch, such as `origin/main`.
fn update_branch(branch: &str) -> String {
    format!(
        "`.preci.yml` on the default branch changed after this branch left it, so the server can't take a result for this commit. Update this branch: {}.",
        merge_command(branch, "")
    )
}

/// As [`update_branch`], when the two share no history.
pub(crate) fn no_common_commit(branch: &str) -> String {
    format!(
        "this branch and the default branch have no commit in common, so nothing says what this branch changes. Merge the default branch into it: {}.",
        merge_command(branch, "--allow-unrelated-histories ")
    )
}

fn merge_command(branch: &str, option: &str) -> String {
    let remote = branch.split('/').next().unwrap_or_default();
    // By `HEAD`, because the default branch may have another name by now.
    format!("`git fetch {remote} HEAD && git merge {option}FETCH_HEAD`")
}

/// The `org` block of this repo and the default branch it was read from.
pub fn org_of(repo: &Repo) -> Result<Option<(OrgRef, String)>> {
    let main = Main::of(repo)?;
    let home = home_of(repo, &main, main.approved(repo)?.text.as_deref())?.config;
    Ok(home.and_then(|(config, branch)| Some((config.org?, branch))))
}

/// The central repo whose checks this repo uses. `None` also when an org policy counts instead.
pub fn shared_of(repo: &Repo) -> Result<Option<RepoName>> {
    let main = Main::of(repo)?;
    let home = home_of(repo, &main, main.approved(repo)?.text.as_deref())?;
    let home = home.config.map(|(config, _)| config);
    Ok(home.filter(|c| c.org.is_none()).and_then(|c| c.shared))
}

/// Whether an org has a say in this repo, or might: with a policy, with one that can't be had, or
/// with a server that only the default branch names. Where that can't be told, it might.
pub(crate) fn org_may_have_a_say(repo: &Repo, r: &Resolved) -> bool {
    // A file that can't be read may be the one that brings the `org`.
    if r.org.is_some() || r.no_policy.is_some() || r.broken.is_some() {
        return true;
    }
    let home =
        Main::of(repo).and_then(|main| home_of(repo, &main, main.approved(repo)?.text.as_deref()));
    let Ok(home) = home else {
        return true;
    };
    let held = home.held.iter().any(|held| match held {
        Held::Server { .. } => true,
        Held::Shared { .. } => false,
    });
    held || home.config.is_some_and(|(config, _)| config.org.is_some())
}

/// The addresses of the default branch that a person has to approve before preci contacts them.
pub(crate) fn held_addresses(repo: &Repo) -> Result<Vec<Held>> {
    let main = Main::of(repo)?;
    Ok(home_of(repo, &main, main.approved(repo)?.text.as_deref())?.held)
}

struct Home {
    /// Where the policy is, with only addresses that may be contacted, and the default branch.
    config: Option<(Config, String)>,
    held: Vec<Held>,
    /// What the default branch has dropped, which the checkout still has.
    removed: Vec<String>,
}

/// What the approved `.preci.yml` says about where the policy is.
fn home_of(repo: &Repo, main: &Main, approved: Option<&str>) -> Result<Home> {
    let mut home = Home {
        config: None,
        held: Vec::new(),
        removed: Vec::new(),
    };
    let (Some(branch), Some(text)) = (main.branch.clone(), approved) else {
        return Ok(home);
    };
    let mut config = match parse_config(text) {
        Ok(config) => config,
        // A policy must not go missing because of a mistake elsewhere in the file.
        Err(e)
            if text
                .lines()
                .any(|l| l.starts_with("org:") || l.starts_with("shared:")) =>
        {
            return Err(e.into());
        }
        Err(_) => return Ok(home),
    };
    // What the checkout itself names, and the person has in front of them.
    let working = read_working_copy(repo).ok().flatten();
    let before = main.at_base(repo).as_ref().ok().cloned().flatten();
    let here: Vec<Config> = [working, before]
        .into_iter()
        .flatten()
        .filter_map(|text| parse_config(&text).ok())
        .collect();
    (home.held, home.removed) = contacts::hold_new(repo, &mut config, &here);
    home.config = Some((config, branch));
    Ok(home)
}

/// Precedence without an org: `.preci.yml` on the default branch (`at_base`), then the repo's CI entry point,
/// then workflow `run:` steps, with the scripts of the repo for what these lack (both come from
/// `preci_discover`).
///
/// A working-copy `.preci.yml` that differs from the base one runs instead, marked
/// [`Compliance::Modified`]. One that matches is [`Compliance::Compliant`]. With no `.preci.yml`
/// on the base (or no base at all) the result is [`Compliance::Unknown`].
///
/// Checks that were detected (no `.preci.yml` anywhere) run with `mode: block` and `guard: warn`:
/// a failing check blocks the push, a guard finding is only shown. `mode: warn` in a `.preci.yml`
/// opts out.
fn without_org(
    repo: &Repo,
    main: &Main,
    at_base: Option<String>,
    working: Option<String>,
) -> Result<Resolved> {
    let mut old = None;
    // When the base file can't be used, the working copy is likely a repair of it, and may hold
    // commands that came with a pull.
    let mut source = at_base.as_deref().and_then(|text| {
        let repaired = || parse_config(working.as_deref()?).ok();
        let config = parse_config(text).ok().or_else(repaired)?;
        let own = checkout(repo, main, |config| {
            Some(commands_of(&switch_off(config).0))
        });
        own_source(repo, commands_of(&switch_off(&config).0), Own::AtFirst(own))
    });
    let mut basis = Basis::Unsure;
    // What the default branch names already, a held address too, needs no `preci propose`.
    let there = at_base.as_deref().and_then(|text| parse_config(text).ok());
    let (config, compliance) = match (at_base, working) {
        (Some(on_base), Some(local)) => {
            if lines(&on_base) == lines(&local) {
                (parse_config(&on_base)?, Compliance::Compliant)
            } else {
                (parse_config(&local)?, Compliance::Modified)
            }
        }
        // The file was deleted locally: the base definition still runs.
        (Some(on_base), None) => (
            parse_config(&on_base).map_err(ConfigError::deleted_here)?,
            Compliance::Modified,
        ),
        (None, Some(local)) => (parse_config(&local)?, Compliance::Unknown),
        (None, None) => {
            basis = Basis::Found;
            let found = discovered(repo, main)?;
            old = found.old;
            source = found.own.and_then(|own| {
                let commands = commands_of(&found.config);
                own_source(repo, commands, Own::Always(own)).map(|source| Source {
                    from: "the workflows on the default branch".into(),
                    ..source
                })
            });
            (found.config, Compliance::Unknown)
        }
    };
    if compliance == Compliance::Compliant {
        basis = Basis::Approved;
    }
    let mut notes: Vec<String> = old.iter().cloned().collect();
    if config.org.is_some() {
        config.check_names()?;
        if there.as_ref().is_none_or(|there| there.org != config.org) {
            notes.push(
            "the `org` block in .preci.yml counts once it is on the default branch. To get it there, run `preci propose`."
                    .to_string(),
            );
        }
    } else if let Some(shared) = &config.shared {
        config.check_names()?;
        if there
            .as_ref()
            .is_none_or(|there| there.shared != config.shared)
        {
            notes.push(format!(
            "`shared` in .preci.yml counts once it is on the default branch, so the shared checks of {} do not run yet. To get it there, run `preci propose`.",
            shared::shown(shared)
            ));
        }
    }
    let hash = canonical_hash(&config);
    let (config, off) = switch_off(&config);
    notes.extend(same_commands(&off));
    Ok(Resolved {
        waits: None,
        addresses: Vec::new(),
        hash,
        config,
        compliance,
        base: main.base.clone(),
        org: None,
        shared: None,
        shared_missing: None,
        broken: old,
        no_policy: None,
        basis,
        off,
        origins: BTreeMap::new(),
        notes,
        sources: source.into_iter().collect(),
    })
}

/// Commands of the repo itself. `own` are those that the person already has.
fn own_source(repo: &Repo, commands: Vec<Command>, own: Own) -> Option<Source> {
    has_remote(repo).then(|| Source {
        commands,
        from: "`.preci.yml` on the default branch".into(),
        own,
        shared: None,
    })
}

/// The commands that the person has in the own checkout, as `commands` finds them in a `.preci.yml`:
/// those of the commit where the branch began, and those of the file here. Never those of the newest
/// commit of the default branch, which nobody here has seen.
fn checkout(
    repo: &Repo,
    main: &Main,
    commands: impl Fn(&Config) -> Option<Vec<Command>>,
) -> Vec<Command> {
    let before = main.at_base(repo).as_ref().ok().cloned().flatten();
    let here = read_working_copy(repo).ok().flatten();
    let texts = before.into_iter().chain(here);
    let configs = texts.filter_map(|text| parse_config(&text).ok());
    let mut all: Vec<Command> = Vec::new();
    for list in configs.filter_map(|c| commands(&c)) {
        add_missing(&mut all, &list);
    }
    all.sort();
    all
}

/// Without any remote, the default branch is a local one that holds the developer's own commits:
/// nothing arrived from anyone else. When git can't tell, commands are asked about.
fn has_remote(repo: &Repo) -> bool {
    let out = repo.command().arg("remote").held_output(Input::Nothing);
    out.map_or(true, |o| !o.status.success() || !o.stdout.is_empty())
}

/// `.preci.yml` on the base branch and here.
struct Files {
    on_base: Config,
    /// The one here differs, or one of the two is missing.
    edited: bool,
    /// The one here, if it differs.
    local: Option<Config>,
}

fn read_files(at_base: Option<&str>, working: Option<&str>) -> Result<Files> {
    let edited = match (at_base, working) {
        (Some(on_base), Some(local)) => lines(on_base) != lines(local),
        (None, None) => false,
        _ => true,
    };
    let local = match working {
        Some(text) if edited => Some(parse_config(text)?),
        _ => None,
    };
    let on_base = match at_base.map(parse_config) {
        Some(Ok(config)) => config,
        None => parse_config("version: 1")?,
        // The edit may be what repairs the file, so it must be possible to check it.
        Some(Err(e)) => match &local {
            Some(local) => local.clone(),
            None if working.is_none() => return Err(e.deleted_here().into()),
            None => return Err(e.into()),
        },
    };
    Ok(Files {
        on_base,
        edited,
        local,
    })
}

const EDITED_NOTE: &str = "your .preci.yml gives other checks than the approved ones, so this result can't be verified. To change them for everyone, run `preci propose`.";

/// What a run has to say about the shared checks it used.
pub struct Remarks {
    old: Option<String>,
    broken: Option<String>,
    no_effect: Vec<NoEffect>,
    whose: &'static str,
    /// Something else than the approved checks may have run.
    edited: bool,
    /// See [`Resolved::waits`].
    waits: Option<String>,
}

impl Remarks {
    /// See [`preci_core::report::RunReport::checks_notes`]. `checks` are those of the run.
    pub fn lines(&self, checks: &[CheckResult]) -> Vec<String> {
        const NAMED: usize = 2;
        let whose = self.whose;
        let mut checks_named = Vec::new();
        let mut tried = Vec::new();
        for NoEffect { check, what } in &self.no_effect {
            let Some(name) = check else {
                tried.push(format!("no effect in .preci.yml: {what}"));
                continue;
            };
            // One line for each check: the first setting stands for the others.
            if checks_named.contains(&name) {
                continue;
            }
            checks_named.push(name);
            let now = match self.ran(name, checks) {
                true => "ran",
                false => "stays as it is",
            };
            tried.push(format!(
                "the {whose} `{name}` {now}, .preci.yml can't change it: {what}"
            ));
        }
        let more = tried.len().saturating_sub(NAMED);
        tried.truncate(NAMED);
        if more > 0 {
            tried.push(format!(
                "{} in .preci.yml without effect: run `preci status`",
                count_of(more, "more setting")
            ));
        }
        let first = self
            .waits
            .iter()
            .chain(&self.broken)
            .chain(&self.old)
            .cloned();
        first.chain(tried).collect()
    }

    /// For the human view, whose notes already say which settings have no effect: which of those
    /// checks ran all the same.
    pub fn ran_anyway(&self, checks: &[CheckResult]) -> Option<String> {
        let mut names: Vec<String> = Vec::new();
        for name in self.no_effect.iter().filter_map(|n| n.check.as_ref()) {
            if !names.contains(name) && self.ran(name, checks) {
                names.push(name.clone());
            }
        }
        let shown: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
        let what = if names.len() == 1 { "it" } else { "them" };
        (!names.is_empty()).then(|| {
            format!(
                "the {} {} ran, .preci.yml can't change {what}",
                self.whose,
                shown.join(", ")
            )
        })
    }

    /// Whether the approved check `name` ran, or an earlier pass of it counted.
    fn ran(&self, name: &str, checks: &[CheckResult]) -> bool {
        let mut found = checks.iter().filter(|c| c.name == name);
        !self.edited && found.any(|c| !matches!(c.status, CheckStatus::Skipped(_)))
    }
}

/// What runs here, and whether that is something else than `approved`.
fn running(
    approved: &Effective,
    files: (&Config, Option<&Config>),
    edited: bool,
    notes: &mut Vec<String>,
) -> Result<(Effective, bool)> {
    let (on_base, local) = files;
    let running = match local {
        Some(local) => with_edits(approved, on_base, local),
        None => approved.clone(),
    };
    check_names(&running.config).map_err(|e| Blocked(e.to_string()))?;
    for note in same_commands(&running.off) {
        if !notes.contains(&note) {
            notes.push(note);
        }
    }
    let modified = (edited && local.is_none()) || running.hash() != approved.hash();
    if modified {
        notes.push(EDITED_NOTE.to_string());
    }
    Ok((running, modified))
}

/// The approved config is the shared checks with the base branch's `.preci.yml` merged into them, as
/// with an org policy. There is no server, so merging to the central repo's default branch is what
/// releases a version, and a file without `stage` counts as `enforce`.
fn with_shared(
    repo: &Repo,
    main: &Main,
    at_base: Option<String>,
    working: Option<String>,
    central: &RepoName,
    branch: &str,
) -> Result<Resolved> {
    let Files {
        edited,
        local,
        on_base,
    } = read_files(at_base.as_deref(), working.as_deref())?;
    let shown = shared::shown(central);
    let current = shared::current(central, repo);
    let read = current
        .copy
        .and_then(|copy| match PolicySet::from_files(&copy.files) {
            Ok(set) => Ok((copy, set)),
            // This preci is older than the one that saved the copy.
            Err(e) => Err(format!(
                "this preci can't read them. The reason: {e}. Update preci, then run `preci doctor`"
            )),
        });
    let (copy, mut set) = match read {
        Ok(read) => read,
        Err(why) => {
            let config = local.unwrap_or_else(|| on_base.clone());
            return without_shared(repo, config, &on_base, main, edited, &shown, &why);
        }
    };
    let mut notes = current.notes;
    let name = name_of(repo, branch)?
        // No file can be for this one, which leaves `org.yml`.
        .or_else(|| RepoName::parse("none.invalid/none/none"))
        .ok_or_else(|| anyhow!("this repo has no name. Run `preci doctor`"))?;
    let refused = |e: preci_core::policy::PolicyError| Blocked(e.to_string());
    let nothing = parse_config("version: 1")?;
    let stage = effective(&set, &name, &nothing)
        .map_err(refused)?
        .stage_set
        .unwrap_or(Stage::Enforce);
    if stage == Stage::Draft {
        set = nothing_from(&set);
        notes.push(format!(
            "the shared checks of {shown} say `stage: draft`, so none of them run. To use them, remove that line there, then run `preci propose` in that repo."
        ));
    }
    if set.org.model_proxy.take().is_some() {
        notes.push(format!(
            "`model_proxy` in org.yml of {shown} needs a preci server, so it does nothing here, and evals call their models directly. To see where each check comes from, run `preci status`."
        ));
    }
    let theirs = commands_of(&effective(&set, &name, &nothing).map_err(refused)?.config);
    let approved = effective(&set, &name, &on_base).map_err(refused)?;
    notes.extend(approved.notes.iter().cloned());

    let (running, modified) = running(&approved, (&on_base, local.as_ref()), edited, &mut notes)?;
    let compliance = match (modified, current.newest) {
        (true, _) => Compliance::Modified,
        (false, false) => Compliance::Stale,
        (false, true) => Compliance::Compliant,
    };
    let (from_there, from_here) = commands_of(&approved.config)
        .into_iter()
        .partition(|command| theirs.contains(command));
    let there = Source {
        commands: from_there,
        from: format!("the shared checks of {shown} (version {})", copy.short()),
        own: Own::Nothing,
        shared: Some(central.clone()),
    };
    let own = checkout(repo, main, |config| {
        Some(commands_of(&effective(&set, &name, config).ok()?.config))
    });
    let hash = running.hash();
    let mut config = running.config;
    if stage == Stage::Report {
        config.mode = Mode::Warn;
        config.guard = GuardMode::Warn;
    }
    Ok(Resolved {
        waits: None,
        addresses: Vec::new(),
        config,
        compliance,
        base: main.base.clone(),
        notes,
        hash,
        off: running.off,
        origins: running.origins,
        sources: std::iter::once(there)
            .chain(own_source(repo, from_here, Own::AtFirst(own)))
            .collect(),
        org: None,
        shared: Some(SharedContext {
            repo: central.clone(),
            commit: copy.commit,
            old: current.old,
            stage,
            approved,
        }),
        shared_missing: None,
        broken: None,
        no_policy: None,
        basis: match compliance {
            Compliance::Compliant => Basis::Approved,
            _ => Basis::Unsure,
        },
    })
}

/// There is no copy of the shared checks: the repo's own run, and the result says that the others
/// did not.
fn without_shared(
    repo: &Repo,
    config: Config,
    on_base: &Config,
    main: &Main,
    edited: bool,
    shown: &str,
    why: &str,
) -> Result<Resolved> {
    let missing = format!("the shared checks of {shown} did not run: {why}");
    check_names(&config)
        .map_err(|e| anyhow!("{e}\nThe shared checks may define it, but {missing}"))?;
    let hash = canonical_hash(&config);
    let (config, off) = switch_off(&config);
    Ok(Resolved {
        waits: None,
        addresses: Vec::new(),
        hash,
        config,
        compliance: if edited {
            Compliance::Modified
        } else {
            Compliance::Unknown
        },
        base: main.base.clone(),
        org: None,
        shared: None,
        notes: same_commands(&off),
        off,
        origins: BTreeMap::new(),
        sources: {
            let of = |config: &Config| commands_of(&switch_off(config).0);
            let own = checkout(repo, main, |config| Some(of(config)));
            let source = own_source(repo, of(on_base), Own::AtFirst(own));
            source.into_iter().collect()
        },
        shared_missing: Some(missing),
        broken: None,
        no_policy: None,
        basis: Basis::Unsure,
    })
}

/// The approved config is the org policy with the base branch's `.preci.yml` merged into it. A
/// working-copy edit still runs, as [`Compliance::Modified`]. Detection is off (DECISIONS.md: the
/// server could not compute the hash).
fn with_org(
    repo: &Repo,
    base: Option<String>,
    at_base: Option<String>,
    working: Option<String>,
    org: &OrgRef,
    branch: &str,
) -> Result<Resolved> {
    let Files {
        edited,
        local,
        on_base,
    } = read_files(at_base.as_deref(), working.as_deref())?;
    let given = |why: String, push_goes_ahead: bool| {
        let config = local.clone().unwrap_or_else(|| on_base.clone());
        let missing = NoPolicy {
            why,
            push_goes_ahead,
        };
        without_policy(config, &on_base, base.clone(), edited, missing)
    };

    let Some(name) = name_of(repo, branch)? else {
        return given(
            "this repo's default branch does not come from a hosted remote, or the web address of that remote has a port of its own, which preci does not support. So the repo's name is not known. Check `git remote -v`, then run `preci doctor`."
                .into(),
            // The server can't know this repo by a name either, so it never has a policy for it.
            true,
        );
    };
    let current = latest(org);
    let bundle = match &current.state {
        // This repo had a policy. What it said is not known, so its own checks are not enough.
        BundleState::None(why) if current.unreadable => {
            return Err(
                Unread(format!("preci doesn't know which checks count here: {why}")).into(),
            );
        }
        BundleState::None(why) => return given(why.clone(), current.never_had),
        BundleState::Fresh(b) | BundleState::Cached(b) | BundleState::Expired(b) => b,
    };

    let mut set = PolicySet::from_files(&bundle.files).map_err(|e| {
        Blocked(format!(
            "this preci can't read the org policy (version {}): {e}\nIt may need a newer preci. Update it, then run `preci doctor`.",
            bundle.version
        ))
    })?;
    let refused = |e: preci_core::policy::PolicyError| Blocked(e.to_string());
    // Asked without `.preci.yml`: a mistake there must not depend on the policy's stage.
    let stage = effective(&set, &name, &parse_config("version: 1")?)
        .map_err(refused)?
        .stage;
    if stage == Stage::Draft {
        set = nothing_from(&set);
    } else if let problems = set.problems()
        && !problems.is_empty()
    {
        return Err(Blocked(problems.join("\n")).into());
    }
    let approved = effective(&set, &name, &on_base).map_err(refused)?;

    let mut notes = current.notes.clone();
    notes.extend(approved.notes.iter().cloned());
    let (running, modified) = running(&approved, (&on_base, local.as_ref()), edited, &mut notes)?;
    let newer = current.server_version.filter(|v| *v > bundle.version);
    let compliance = if modified {
        Compliance::Modified
    } else if matches!(current.state, BundleState::Expired(_)) {
        Compliance::Stale
    } else if let Some(newer) = newer {
        notes.push(format!(
            "this computer uses org policy version {}, and the server has version {newer}. Run `preci doctor`.",
            bundle.version
        ));
        Compliance::Stale
    } else {
        Compliance::Compliant
    };

    let hash = running.hash();
    let mut config = running.config;
    if stage == Stage::Report {
        config.mode = Mode::Warn;
        config.guard = GuardMode::Warn;
    }
    let from = match stage {
        Stage::Draft => "`.preci.yml` on the default branch".to_string(),
        _ => format!(
            "the org policy (version {}) and `.preci.yml` on the default branch",
            bundle.version
        ),
    };
    Ok(Resolved {
        waits: None,
        addresses: Vec::new(),
        config,
        compliance,
        base,
        notes,
        hash,
        off: running.off,
        origins: running.origins,
        shared: None,
        shared_missing: None,
        broken: None,
        no_policy: None,
        basis: match (&current.state, modified) {
            (BundleState::Fresh(_), false) => Basis::Approved,
            _ => Basis::Unsure,
        },
        sources: vec![Source {
            commands: through_proxy(
                commands_of(&approved.config),
                approved.model_proxy.as_ref().map(|_| &org.server),
            ),
            from,
            own: Own::Nothing,
            shared: None,
        }],
        org: Some(OrgContext {
            server: org.server.clone(),
            repo: name,
            bundle_version: bundle.version,
            stage,
            protected: approved.protected.clone(),
            approved,
            outdated: None,
        }),
    })
}

/// An org repo whose policy can't be had: its own `.preci.yml` runs.
fn without_policy(
    config: Config,
    on_base: &Config,
    base: Option<String>,
    edited: bool,
    missing: NoPolicy,
) -> Result<Resolved> {
    let why = &missing.why;
    check_names(&config).map_err(|e| {
        let problem =
            format!("{e}\nThe org policy may define it, but there is no policy to look in: {why}");
        // The policy may well define the name, and a server that is down must not hold a push.
        match missing.push_goes_ahead {
            true => anyhow!(problem),
            false => Blocked(problem).into(),
        }
    })?;
    let hash = canonical_hash(&config);
    let (config, off) = switch_off(&config);
    Ok(Resolved {
        waits: None,
        addresses: Vec::new(),
        hash,
        config,
        compliance: if edited {
            Compliance::Modified
        } else {
            Compliance::Unknown
        },
        base,
        org: None,
        notes: vec![format!(
            "the org policy is not used, only this repo's .preci.yml: {why}"
        )],
        shared: None,
        shared_missing: None,
        broken: None,
        off,
        origins: BTreeMap::new(),
        sources: vec![Source {
            commands: commands_of(&switch_off(on_base).0),
            from: "`.preci.yml` on the default branch".into(),
            own: Own::Nothing,
            shared: None,
        }],
        no_policy: Some(missing),
        basis: Basis::Unsure,
    })
}

/// The hosted repo that `branch` comes from.
fn name_of(repo: &Repo, branch: &str) -> Result<Option<RepoName>> {
    let Some((remote, _)) = branch.split_once('/') else {
        return Ok(None);
    };
    Ok(read(RepoName::read_of_remote(repo, remote))?.and_then(without_alias))
}

/// A host without a dot is an alias from someone's SSH config (`git@github-work:acme/app`), which
/// the server can't know. `.preci.yml` names no GitHub host, so it is taken to be github.com.
fn without_alias(name: RepoName) -> Option<RepoName> {
    let full = name.to_string();
    let host = full.split('/').next().unwrap_or_default();
    if host.contains('.') {
        Some(name)
    } else {
        RepoName::parse(name.slug())
    }
}

/// `set` as if it had no rules, for a policy that is only a draft.
fn nothing_from(set: &PolicySet) -> PolicySet {
    PolicySet {
        org: OrgPolicy {
            layer: PolicyLayer::default(),
            model_proxy: None,
            ..set.org.clone()
        },
        teams: BTreeMap::new(),
        repos: BTreeMap::new(),
        quarantine: Vec::new(),
    }
}

/// `approved` with what the developer changed in the working copy. Their edit runs as written,
/// also where the policy would refuse it: it is their computer, and the label says so. Only what is
/// off above this repo stays off, whatever the edit brings.
fn with_edits(approved: &Effective, on_base: &Config, local: &Config) -> Effective {
    let mut running = approved.clone();
    let mut checks = approved.config.checks.clone();
    let mut off = approved.off.clone();
    for (name, off) in &mut off {
        checks.extend(off.def.take().map(|def| (name.clone(), def)));
    }
    for (name, def) in &local.checks {
        if on_base.checks.get(name) != Some(def) {
            checks.insert(name.clone(), def.clone());
        }
    }
    for name in on_base.checks.keys() {
        // One that is off above stays known, so that its command is recognized under another name.
        let off_above = approved
            .off
            .get(name)
            .is_some_and(|off| off.file != REPO_CONFIG);
        let gone = !local.checks.contains_key(name) && !approved.from_policy.contains(name);
        if gone && !off_above {
            checks.shift_remove(name);
        }
    }
    off.retain(|_, off| off.file != REPO_CONFIG);
    for entry in &local.disabled {
        // The policy's own checks can only be turned off there.
        if !approved.from_policy.contains(&entry.check) {
            off.entry(entry.check.clone()).or_insert_with(|| Off {
                file: REPO_CONFIG.to_string(),
                reason: entry.reason.clone(),
                def: None,
                again: Vec::new(),
            });
        }
    }
    for name in checks.keys() {
        let here = || REPO_CONFIG.to_string();
        running.origins.entry(name.clone()).or_insert_with(here);
    }
    running.set_checks(checks, off);
    let config = &mut running.config;
    if local.mode_set != on_base.mode_set {
        config.mode = local.mode;
    }
    if local.guard != on_base.guard {
        config.guard = local.guard;
    }
    if local.triggers != on_base.triggers {
        config.triggers = local.triggers.clone();
    }
    edit_list(&mut config.setup, &on_base.setup, &local.setup);
    edit_list(&mut config.hosted, &on_base.hosted, &local.hosted);
    running
}

/// Take out of `list` what the edit removed, and add what it added.
fn edit_list<T: Clone + PartialEq>(list: &mut Vec<T>, before: &[T], after: &[T]) {
    list.retain(|item| !before.contains(item) || after.contains(item));
    for item in after {
        if !before.contains(item) && !list.contains(item) {
            list.push(item.clone());
        }
    }
}

/// How long a fetched policy is good for within one process. A hook resolves the config two or
/// three times, and each fetch can wait seconds for a server that is down.
const KEEP_POLICY: Duration = Duration::from_secs(60);

static KEPT: Mutex<Option<(OrgRef, Instant, Current)>> = Mutex::new(None);

/// Ask the server again next time. For a process that does one piece of work after another.
pub(crate) fn forget_policy() {
    *KEPT.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

fn latest(org: &OrgRef) -> Current {
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((of, at, current)) = &*kept
        && of == org
        && at.elapsed() < KEEP_POLICY
    {
        return current.clone();
    }
    let current = bundle_with_notes(org, true);
    *kept = Some((org.clone(), Instant::now(), current.clone()));
    current
}

/// Text with line endings normalised, so a CRLF checkout does not look like an edit.
fn lines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn read_working_copy(repo: &Repo) -> Result<Option<String>> {
    let path = repo.root.join(".preci.yml");
    let read = again(|| match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    });
    read.map_err(|e| {
        let what = format!("could not read {}: {e}", path.display());
        match e.kind() {
            std::io::ErrorKind::InvalidData => Blocked(format!(
                "{what}. Save it as UTF-8, then run `preci doctor`."
            ))
            .into(),
            _ => Unread(format!(
                "{what}. Check its permissions, then run `preci doctor`."
            ))
            .into(),
        }
    })
}

/// What [`discovered`] found.
struct Detected {
    config: Config,
    /// The commands that are in the checkout. `None` when all of them are.
    own: Option<Vec<Command>>,
    /// Why the newest workflows don't count, if there are newer ones.
    old: Option<String>,
}

/// Workflows are read from the default branch as it is now, as `.preci.yml` is, unless this branch
/// changes one. The other places where checks are found are the project's own files, which belong to
/// the change.
fn discovered(repo: &Repo, main: &Main) -> Result<Detected> {
    use crate::drift::Newer;
    // Not `discover`: a `.preci.yml` here is one that the default branch has removed.
    let here = preci_discover::discover_detected(repo).map_err(|e| match e {
        DiscoverError::Config(_) => anyhow::Error::from(e),
        e => Unsearched(e.to_string()).into(),
    })?;
    let newer = match (&main.base, &main.tip) {
        (Some(base), Some(tip)) if base != tip => {
            crate::drift::newer_workflows(&repo.offline(), base, tip)
        }
        _ => Newer::No,
    };
    let branch = main.branch.as_deref().unwrap_or_default();
    let old = match newer {
        Newer::No => None,
        Newer::Edited => Some(format!(
            "the workflows on `{branch}` have changed since this branch began, and it changes them as well, so the checks are the ones of its own workflows"
        )),
        Newer::Unknown(why) => Some(format!(
            "the newest workflows on `{branch}` can't be used, so the checks are the ones from where this branch began. The reason: {why}. To see them, run `git show {branch}`"
        )),
        Newer::These(files) => match preci_discover::discover_with_workflows(repo, &files) {
            Ok(found) => {
                // What a step runs is in the workflow. The other places are files of the checkout.
                let mut own = commands_of(&detected(here));
                let elsewhere = found.iter().cloned();
                let elsewhere = elsewhere.filter(|c| c.source != preci_discover::Source::Workflow);
                own.extend(commands_of(&detected(elsewhere.collect())));
                return Ok(Detected {
                    config: detected(found),
                    own: Some(own),
                    old: None,
                });
            }
            Err(e) => Some(format!(
                "a workflow on `{branch}` can't be used, so the checks are the ones from where this branch began. The reason: {e}. To see the workflows, run `git show {branch}:.github/workflows`"
            )),
        },
    };
    let old = old.or_else(|| not_compared(repo, main, &here));
    Ok(Detected {
        config: detected(here),
        own: None,
        old,
    })
}

/// Says that nobody can tell whether the workflows here are old ones.
fn not_compared(
    repo: &Repo,
    main: &Main,
    here: &[preci_discover::DiscoveredCheck],
) -> Option<String> {
    let workflows = here
        .iter()
        .any(|c| c.source == preci_discover::Source::Workflow);
    if main.base.is_some() || main.tip.is_none() || !workflows || repo.head().is_err() {
        return None;
    }
    let branch = main.branch.as_deref().unwrap_or_default();
    Some(if is_shallow(repo) {
        format!(
            "this clone doesn't have the history to tell where this branch left `{branch}`, so the checks are the ones of its own workflows. To get the history, run `git fetch --unshallow`"
        )
    } else {
        format!(
            "this branch and `{branch}` have no commit in common, so the checks are the ones of its own workflows. To join them, run {}",
            merge_command(branch, "--allow-unrelated-histories ")
        )
    })
}

/// As in the file that `preci init` writes.
fn detected(found: Vec<preci_discover::DiscoveredCheck>) -> Config {
    let found = preci_discover::grouped(found);
    let checks = found.into_iter().filter(|c| c.is_check());
    let checks: IndexMap<_, _> = checks.map(|c| (c.name, c.def)).collect();
    Config {
        version: preci_core::config::CONFIG_VERSION,
        checks,
        triggers: vec![Trigger::Push, Trigger::Pr],
        mode: DEFAULT_MODE,
        guard: DEFAULT_GUARD,
        mode_set: None,
        guard_set: None,
        required_set: Default::default(),
        on_no_resources: Default::default(),
        org: None,
        setup: vec![],
        setup_inputs: vec![],
        hosted: vec![],
        hosted_pull_requests: Default::default(),
        clean: false,
        pass_env: vec![],
        shared: None,
        disabled: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newest_commit_that_git_cannot_read_is_an_error() {
        let fx = preci_testkit::fixture("empty");
        let id = "1".repeat(40);
        let tip = Tip {
            id: id.clone(),
            local: None,
        };
        TIPS.lock().unwrap().insert(fx.repo.root.clone(), tip);
        let why = Main::of(&fx.repo).err().map(|e| e.to_string());
        assert!(why.as_ref().is_some_and(|why| why.contains(&id)), "{why:?}");
    }
}
