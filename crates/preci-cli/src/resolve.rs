//! Which checks to run, and whether they are the ones the base branch and the org or the shared
//! checks define (spec §6.3 and §8).

use preci_core::proc::{Held, Input};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::pipeline::PipelineError;
use crate::shared;
use crate::trust::{Source, commands_of, through_proxy};
use crate::verify::fork::{fetch_tip, is_shallow};
use anyhow::{Result, anyhow};
use indexmap::IndexMap;
use preci_client::bundle::{BundleState, Current, bundle_with_notes};
use preci_core::config::{Config, ConfigError, GuardMode, Mode, OrgRef, Trigger, parse_config};
use preci_core::git::{self, GitError, Repo};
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
    pub config: Config,
    pub compliance: Compliance,
    pub base: Option<String>,
    /// Set when the repo belongs to an org and there is a policy to apply.
    pub org: Option<OrgContext>,
    /// Set when the repo uses shared checks and there is a copy of them.
    pub shared: Option<SharedContext>,
    /// That the shared checks do not run, and why.
    pub shared_missing: Option<String>,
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
}

impl Resolved {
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
            no_effect: approved.map_or_else(Vec::new, |a| a.no_effect.clone()),
            whose: if self.org.is_some() {
                "org's"
            } else {
                "shared"
            },
            edited: self.compliance == Compliance::Modified,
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

/// The commit the change is measured against: the merge-base of `HEAD` and the default branch.
/// `None` when there is no default branch or no common history (a shallow clone, a new repo).
fn base_commit(repo: &Repo) -> Result<Option<String>> {
    let Some(branch) = read(repo.default_branch())? else {
        return Ok(None);
    };
    read(repo.merge_base(&tip_of(repo, &branch)?))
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
    let local = repo.default_branch().and_then(|branch| match branch {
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

/// What to read the default `branch` by: the commit that [`ask_for_tip`] found, unless the local
/// copy has moved past it since. One that was ahead already is wrong: the server sees the remote.
fn tip_of(repo: &Repo, branch: &str) -> Result<String> {
    let tips = TIPS.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(tip) = tips.get(&repo.root).cloned() else {
        return Ok(branch.to_string());
    };
    drop(tips);
    if read(repo.commit_of(branch))? == tip.local {
        return Ok(tip.id);
    }
    Ok(match read(repo.is_ancestor(&tip.id, branch))? {
        true => branch.to_string(),
        false => tip.id,
    })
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

/// What a push is checked with: the version on the base branch, so that a push can't choose its own
/// checks. The first `.preci.yml` of a repo is used as it is written, and so is one that repairs a
/// file which can't be read.
pub fn resolve_for_push(repo: &Repo) -> Result<Resolved> {
    match has_approved(repo)? {
        true => resolve_approved(repo),
        false => resolve(repo),
    }
}

/// Whether the base branch has a `.preci.yml` that can be used.
pub(crate) fn has_approved(repo: &Repo) -> Result<bool> {
    let text = config_at(repo, base_commit(repo)?.as_deref())?;
    Ok(text.is_some_and(|text| parse_config(&text).is_ok()))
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
    let base = base_commit(repo)?;
    let at_base = config_at(repo, base.as_deref())?;
    let Some((home, branch)) = home_of(repo)? else {
        let working = working(at_base.as_ref());
        return without_org(repo, base, at_base, working);
    };
    match (&home.org, &home.shared) {
        (Some(org), shared) => {
            let mut resolved = in_org(repo, base, at_base, working, org, &branch)?;
            if let Some(shared) = shared {
                resolved.notes.push(format!(
                    "`shared` is not used, because the signed policy of `org.server` counts here. Remove one of the two from .preci.yml (shared: {}), then run `preci propose`.",
                    shared::shown(shared)
                ));
            }
            Ok(resolved)
        }
        (None, Some(shared)) => {
            let working = working(at_base.as_ref());
            with_shared(repo, base, at_base, working, shared, &branch)
        }
        (None, None) => {
            let working = working(at_base.as_ref());
            without_org(repo, base, at_base, working)
        }
    }
}

/// [`with_org`] with the `.preci.yml` that the server goes by.
fn in_org(
    repo: &Repo,
    base: Option<String>,
    at_base: Option<String>,
    working: impl Fn(Option<&String>) -> Option<String>,
    org: &OrgRef,
    branch: &str,
) -> Result<Resolved> {
    // The server goes by the default branch as it is now. A branch chooses where it starts, so an
    // older version there proves nothing.
    let on_tip = config_at(repo, Some(&tip_of(repo, branch)?))?;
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
    let untouched = match (&at_base, working(at_base.as_ref())) {
        (Some(on_base), Some(local)) => lines(on_base) == lines(&local),
        (None, None) => true,
        _ => false,
    };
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
    Ok(home_of(repo)?.and_then(|(config, branch)| Some((config.org?, branch))))
}

/// The central repo whose checks this repo uses. `None` also when an org policy counts instead.
pub fn shared_of(repo: &Repo) -> Result<Option<RepoName>> {
    let home = home_of(repo)?.map(|(config, _)| config);
    Ok(home.filter(|c| c.org.is_none()).and_then(|c| c.shared))
}

/// `.preci.yml` at the tip of the default branch, and that branch.
fn home_of(repo: &Repo) -> Result<Option<(Config, String)>> {
    let Some(branch) = read(repo.default_branch())? else {
        return Ok(None);
    };
    let tip = tip_of(repo, &branch)?;
    let Some(text) = config_at(repo, Some(&tip))? else {
        return Ok(None);
    };
    match parse_config(&text) {
        Ok(config) => Ok(Some((config, branch))),
        // A policy must not go missing because of a mistake elsewhere in the file.
        Err(e)
            if text
                .lines()
                .any(|l| l.starts_with("org:") || l.starts_with("shared:")) =>
        {
            Err(e.into())
        }
        Err(_) => Ok(None),
    }
}

/// Precedence without an org: `.preci.yml` on the base branch, then the repo's CI entry point,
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
    base: Option<String>,
    at_base: Option<String>,
    working: Option<String>,
) -> Result<Resolved> {
    // When the base file can't be used, the working copy is likely a repair of it, and may hold
    // commands that came with a pull.
    let source = at_base.as_deref().and_then(|text| {
        let repaired = || parse_config(working.as_deref()?).ok();
        let config = parse_config(text).ok().or_else(repaired)?;
        own_source(repo, commands_of(&switch_off(&config).0))
    });
    let mut basis = Basis::Unsure;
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
            (discovered(repo)?, Compliance::Unknown)
        }
    };
    if compliance == Compliance::Compliant {
        basis = Basis::Approved;
    }
    let mut notes = Vec::new();
    if config.org.is_some() {
        config.check_names()?;
        notes.push(
            "the `org` block in .preci.yml counts once it is on the default branch. To get it there, run `preci propose`."
                .to_string(),
        );
    } else if let Some(shared) = &config.shared {
        config.check_names()?;
        notes.push(format!(
            "`shared` in .preci.yml counts once it is on the default branch, so the shared checks of {} do not run yet. To get it there, run `preci propose`.",
            shared::shown(shared)
        ));
    }
    let hash = canonical_hash(&config);
    let (config, off) = switch_off(&config);
    notes.extend(same_commands(&off));
    Ok(Resolved {
        hash,
        config,
        compliance,
        base,
        org: None,
        shared: None,
        shared_missing: None,
        no_policy: None,
        basis,
        off,
        origins: BTreeMap::new(),
        notes,
        sources: source.into_iter().collect(),
    })
}

/// Commands of the repo's own `.preci.yml`. The first ones seen need no approval.
fn own_source(repo: &Repo, commands: Vec<crate::trust::Command>) -> Option<Source> {
    has_remote(repo).then(|| Source {
        commands,
        from: "`.preci.yml` on the default branch".into(),
        baseline: true,
        shared: None,
    })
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
    no_effect: Vec<NoEffect>,
    whose: &'static str,
    /// Something else than the approved checks may have run.
    edited: bool,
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
        self.old.iter().cloned().chain(tried).collect()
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
    base: Option<String>,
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
                "this preci can't read them. Update preci, then run `preci doctor`. The reason: {e}"
            )),
        });
    let (copy, mut set) = match read {
        Ok(read) => read,
        Err(why) => {
            let config = local.unwrap_or_else(|| on_base.clone());
            return without_shared(repo, config, &on_base, base, edited, &shown, &why);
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
        baseline: false,
        shared: Some(central.clone()),
    };
    let hash = running.hash();
    let mut config = running.config;
    if stage == Stage::Report {
        config.mode = Mode::Warn;
        config.guard = GuardMode::Warn;
    }
    Ok(Resolved {
        config,
        compliance,
        base,
        notes,
        hash,
        off: running.off,
        origins: running.origins,
        sources: std::iter::once(there)
            .chain(own_source(repo, from_here))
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
    base: Option<String>,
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
        hash,
        config,
        compliance: if edited {
            Compliance::Modified
        } else {
            Compliance::Unknown
        },
        base,
        org: None,
        shared: None,
        notes: same_commands(&off),
        off,
        origins: BTreeMap::new(),
        sources: own_source(repo, commands_of(&switch_off(on_base).0))
            .into_iter()
            .collect(),
        shared_missing: Some(missing),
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
        config,
        compliance,
        base,
        notes,
        hash,
        off: running.off,
        origins: running.origins,
        shared: None,
        shared_missing: None,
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
            baseline: false,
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
        off,
        origins: BTreeMap::new(),
        sources: vec![Source {
            commands: commands_of(&switch_off(on_base).0),
            from: "`.preci.yml` on the default branch".into(),
            baseline: false,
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

fn discovered(repo: &Repo) -> Result<Config> {
    let found = preci_discover::discover(repo).map_err(|e| match e {
        DiscoverError::Config(_) => anyhow::Error::from(e),
        e => Unsearched(e.to_string()).into(),
    })?;
    let found = preci_discover::grouped(found);
    // As in the file that `preci init` writes.
    let checks = found.into_iter().filter(|c| c.is_check());
    let checks: IndexMap<_, _> = checks.map(|c| (c.name, c.def)).collect();
    Ok(Config {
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
        shared: None,
        disabled: vec![],
    })
}
