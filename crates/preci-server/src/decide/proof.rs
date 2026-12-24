//! Whether a check in a submission counts as passed.
//!
//! A submission is the word of a laptop. Four kinds of claims are compared with what the server
//! knows itself: results of build hosts, evals, excused tests, and conditions. A claim that doesn't
//! fit makes the whole submission worthless, and what the server can't find out is never a pass.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use preci_attest::statement::{CheckOutcome, Outcome, Platform, RunResult, RunStatement};
use preci_core::config::{CheckDef, CheckKind, EvalSpec, Where};
use preci_core::policy::Effective;
use preci_core::repo_name::RepoName;
use preci_core::report::{Compliance, EvalResult, EvalVerdict};
use preci_when::{Change, When};

use super::Facts;
use crate::hosts::{HostRefusal, HostRun};
use crate::intake::Accepted;
use crate::llm_proxy::RunReceipts;

/// How long the conditions of one commit may take together.
const CONDITIONS_TIME: Duration = Duration::from_secs(10);

/// By check that has a condition: why it is needed, or `None` when its condition is false.
pub type Needs = BTreeMap<String, Option<String>>;

/// What the server looked up about the claims of the submission in [`Facts`].
#[derive(Debug, Clone)]
pub struct Evidence {
    pub repo: RepoName,
    pub host_runs: Vec<HostRun>,
    /// Why a host result in the submission can't be used. `host_runs` is empty then.
    pub host_problem: Option<HostRefusal>,
    pub receipts: Vec<RunReceipts>,
    pub needs: Arc<Needs>,
}

impl Evidence {
    /// For a commit without a submission, or one that claims nothing of this kind.
    pub fn none(repo: RepoName) -> Evidence {
        Evidence {
            repo,
            host_runs: Vec::new(),
            host_problem: None,
            receipts: Vec::new(),
            needs: Arc::default(),
        }
    }
}

/// A submission, and what the server knows about the things it claims.
#[derive(Debug, Clone)]
pub struct Claims<'a> {
    pub policy: &'a Effective,
    pub repo: &'a RepoName,
    /// By the server's clock.
    pub now: i64,
    pub run: &'a RunStatement,
    /// Who submitted it.
    pub device_id: &'a str,
    pub expected_hash: &'a str,
    /// The commit's files. `None` only where the forge can't tell.
    pub tree: Option<&'a str>,
    /// The commits that the change may be compared with.
    pub bases: [Option<&'a str>; 2],
    pub host_runs: &'a [HostRun],
    /// Why a host result in the submission can't be used. `host_runs` is empty then.
    pub host_problem: Option<HostRefusal>,
    pub receipts: &'a [RunReceipts],
    pub needs: Arc<Needs>,
}

impl<'a> Claims<'a> {
    /// The submission in `f`, if there is one.
    pub fn of(f: &'a Facts) -> Option<Claims<'a>> {
        f.attestation.as_ref().map(|a| Claims::made_by(f, a))
    }

    pub(super) fn made_by(f: &'a Facts, a: &'a Accepted) -> Claims<'a> {
        Claims {
            policy: &f.policy,
            repo: &f.evidence.repo,
            now: f.now,
            run: &a.statement,
            device_id: &a.device_id,
            expected_hash: &f.expected_hash,
            tree: f.tree.as_deref(),
            bases: [Some(&f.fork_point), f.passed_from.as_deref()],
            host_runs: &f.evidence.host_runs,
            host_problem: f.evidence.host_problem,
            receipts: &f.evidence.receipts,
            needs: Arc::clone(&f.evidence.needs),
        }
    }
}

/// What the server makes of one check.
#[derive(Debug, Clone, PartialEq)]
pub enum Proof<'a> {
    Passed(Vec<Ran<'a>>),
    /// The approved condition is false for this change, as the server found out itself.
    NotNeeded,
    /// Nothing proves it. The text says why, if there is more to say than that.
    Open(String),
    /// The submission claims something that isn't so, or that can't be checked.
    Refused(String),
}

impl Proof<'_> {
    pub fn counts(&self) -> bool {
        matches!(self, Proof::Passed(_) | Proof::NotNeeded)
    }
}

/// One run of a check that passed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ran<'a> {
    pub outcome: &'a CheckOutcome,
    /// Of the machine that ran it.
    pub platform: &'a Platform,
    /// `None`: the laptop that sent the submission.
    pub host: Option<&'a HostRun>,
}

/// The first claim that makes the submission worthless.
pub fn refusal(c: &Claims<'_>) -> Option<String> {
    if let Some(problem) = c.host_problem {
        return Some(refused_host(problem).into());
    }
    c.policy
        .config
        .checks
        .keys()
        .find_map(|check| match judge(c, check) {
            Proof::Refused(why) => Some(why),
            _ => None,
        })
}

/// What the submission proves about `check`.
pub fn judge<'a>(c: &Claims<'a>, check: &str) -> Proof<'a> {
    let Some(def) = c.policy.config.checks.get(check) else {
        return Proof::Open(String::new());
    };
    let Some(own) = only(c.run, check) else {
        return Proof::Open("the local result doesn't say anything clear about it".into());
    };
    let mut open = String::new();
    if own.status == Outcome::Skipped && def.when.is_some() {
        match c.needs.get(check) {
            Some(None) => return Proof::NotNeeded,
            Some(Some(why)) => open.clone_from(why),
            None => open = "its condition wasn't evaluated".into(),
        }
    }

    let ran = if def.r#where == Where::Host {
        if let Some(problem) = c.host_problem {
            return Proof::Refused(refused_host(problem).into());
        }
        let said = |host: &&HostRun| {
            let checks = &host.statement.predicate.checks;
            checks.iter().any(|o| o.name == check)
        };
        let mut ran = Vec::new();
        for host in c.host_runs.iter().filter(said) {
            match on_host(c, def, check, host) {
                Ok(run) => ran.push(run),
                Err(why) => return Proof::Refused(why),
            }
        }
        ran
    } else if own.status == Outcome::Skipped {
        Vec::new()
    } else {
        vec![Ran {
            outcome: own,
            platform: &c.run.predicate.platform,
            host: None,
        }]
    };
    if ran.is_empty() {
        if own.status == Outcome::Skipped {
            return Proof::Open(open);
        }
        return Proof::Refused(format!(
            "{check} has to run on a build host, and the local result came without a signed result from one. What the developer's computer says about it doesn't count."
        ));
    }
    for run in &ran {
        if let Some(why) = fault(c, def, check, run) {
            return Proof::Refused(why);
        }
    }
    Proof::Passed(ran)
}

/// What the check's text says about the four kinds, beyond which checks passed.
pub fn notes(c: &Claims<'_>) -> Vec<String> {
    let mut notes = Vec::new();
    let mut not_needed = Vec::new();
    for check in c.policy.config.checks.keys() {
        let ran = match judge(c, check) {
            Proof::Passed(ran) => ran,
            Proof::NotNeeded => {
                not_needed.push(check.as_str());
                continue;
            }
            Proof::Open(_) | Proof::Refused(_) => continue,
        };
        let mut hosts = BTreeSet::new();
        let mut excused = BTreeSet::new();
        let mut unclear = false;
        for run in ran {
            hosts.extend(run.host.map(|h| h.name.as_str()));
            excused.extend(&run.outcome.quarantined);
            let verdict = run.outcome.eval.as_ref().map(|e| e.verdict);
            unclear |= is_eval(c, check) && verdict == Some(EvalVerdict::Inconclusive);
        }
        if !hosts.is_empty() {
            notes.push(format!("{check} ran on the build host {}.", join(hosts)));
        }
        for test in excused {
            let until = last_day(c, check, test).unwrap_or_default();
            notes.push(format!(
                "A test of {check} failed and is quarantined until {until}: {test}."
            ));
        }
        if unclear {
            notes.push(format!(
                "The eval {check} can't tell whether the score dropped: too few cases, or too much noise. The org policy lets that pass."
            ));
        }
    }
    if !not_needed.is_empty() {
        notes.push(format!(
            "Not needed for this change, by their approved condition: {}.",
            join(not_needed)
        ));
    }
    notes
}

/// The outcome of `check`, if there is exactly one.
fn only<'a>(run: &'a RunStatement, check: &str) -> Option<&'a CheckOutcome> {
    let mut found = run.predicate.checks.iter().filter(|o| o.name == check);
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

fn is_eval(c: &Claims<'_>, check: &str) -> bool {
    let def = c.policy.config.checks.get(check);
    def.is_some_and(|def| def.kind == CheckKind::Eval)
}

// ---- 1. build hosts ---------------------------------------------------------

/// The host's run of `check`, if it speaks for this commit and the approved checks.
fn on_host<'a>(
    c: &Claims<'_>,
    def: &CheckDef,
    check: &str,
    host: &'a HostRun,
) -> Result<Ran<'a>, String> {
    let name = &host.name;
    let run = &host.statement.predicate;
    if host.device_id == c.device_id || run.device_id != host.device_id {
        return Err(refused_host(HostRefusal::NotAHost).into());
    }
    if RepoName::parse(&host.statement.repo).as_ref() != Some(c.repo) {
        return Err(refused_host(HostRefusal::WrongRepo).into());
    }
    let other_files = c.tree.is_some_and(|tree| run.tree != tree);
    if host.statement.commit != c.run.commit || other_files {
        return Err(refused_host(HostRefusal::WrongCommit).into());
    }
    let approved = run.compliance == Compliance::Compliant
        && !c.expected_hash.is_empty()
        && run.config_hash == c.expected_hash;
    if !approved {
        // A host that refuses a job signs that as well, without a config.
        return Err(format!(
            "The build host {name} didn't run the approved version of {check}. It may still have an older org policy, or have refused the job."
        ));
    }
    if !def.os.is_empty() && !def.os.contains(&run.platform.os) {
        return Err(format!(
            "The build host {name} has another operating system than the org policy asks for in {check}."
        ));
    }
    let wanted = def.host.iter().flat_map(|req| &req.labels);
    let missing: Vec<&str> = wanted
        .filter(|label| !host.labels.contains(label))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "The build host {name} doesn't have the labels that {check} asks for: {}. An admin can set them with `preci-server admin hosts assign` on the server.",
            join(missing)
        ));
    }
    let Some(outcome) = only(&host.statement, check) else {
        return Err(format!(
            "The build host {name} reported {check} more than once, so its result isn't clear."
        ));
    };
    if run.result != RunResult::Passed {
        return Err(format!(
            "The run of {check} on the build host {name} didn't pass. Fix what failed and push again."
        ));
    }
    Ok(Ran {
        outcome,
        platform: &run.platform,
        host: Some(host),
    })
}

fn refused_host(why: HostRefusal) -> &'static str {
    match why {
        HostRefusal::NotAHost => {
            "The result of a build host isn't signed by an active build host of this org. It may have been revoked, or suspended together with the person who enrolled it. An admin can see that with `preci-server admin devices list` on the server."
        }
        HostRefusal::NotAssigned => {
            "The result of a build host comes from one that may not run this repo. An admin can assign the repo to it with `preci-server admin hosts assign` on the server."
        }
        HostRefusal::BadSignature => {
            "The signature on a build host's result isn't valid, so somebody else may have made it."
        }
        HostRefusal::UnknownJob => {
            "The local result has a build host's result that the host never reported to this server."
        }
        HostRefusal::WrongCommit => "A build host's result in the submission is for other files.",
        HostRefusal::WrongRepo => "A build host's result in the submission is for another repo.",
        HostRefusal::WrongAsker => {
            "A build host's result in the submission was made for another computer."
        }
        HostRefusal::Reused => {
            "A build host's result in the submission was already used by another one."
        }
    }
}

// ---- 2. evals, and 3. quarantine --------------------------------------------

/// Why one run of a check isn't a pass.
fn fault(c: &Claims<'_>, def: &CheckDef, check: &str, run: &Ran<'_>) -> Option<String> {
    let outcome = run.outcome;
    match outcome.status {
        Outcome::Passed => {}
        Outcome::Failed => return Some(format!("{check} failed. Fix it and push again.")),
        Outcome::TimedOut => return Some(format!("{check} timed out.")),
        Outcome::Skipped => return Some(format!("{check} was skipped where it should have run.")),
    }
    if def.kind == CheckKind::Eval {
        let Some(spec) = &def.eval else {
            return Some(format!(
                "The approved check {check} is an eval without an eval block, so it can't be judged. Add one."
            ));
        };
        let Some(eval) = &outcome.eval else {
            return Some(format!(
                "{check} is an eval, and the result has no scores for it."
            ));
        };
        let by = run.host.map_or(c.device_id, |host| &host.device_id);
        if let Some(why) = eval_fault(c, check, spec, eval, by) {
            return Some(why);
        }
    }
    if outcome.quarantined.is_empty() {
        return None;
    }
    // Only these can have failed tests with names.
    if !matches!(def.kind, CheckKind::Test | CheckKind::Other) {
        return Some(format!(
            "The result excuses failures of {check}, but the org's quarantine is for tests, and {check} isn't a test check."
        ));
    }
    let unlisted: Vec<&str> = outcome
        .quarantined
        .iter()
        .map(String::as_str)
        .filter(|test| test.trim().is_empty() || !c.policy.quarantined(check, test, c.now))
        .collect();
    (!unlisted.is_empty()).then(|| {
        format!(
            "Failed tests of {check} were excused, but the org's quarantine doesn't list them, or no longer does: {}. Fix them, or have the quarantine renewed in the policy repo.",
            join(unlisted)
        )
    })
}

fn last_day(c: &Claims<'_>, check: &str, test: &str) -> Option<String> {
    let entries = c.policy.quarantine.iter();
    entries
        .filter(|q| q.check == check && q.test == test && q.counts(c.now))
        .map(|q| q.until.clone())
        .max()
}

/// Why an eval that is said to have passed doesn't count. `by` is the device that ran it.
fn eval_fault(
    c: &Claims<'_>,
    check: &str,
    spec: &EvalSpec,
    eval: &EvalResult,
    by: &str,
) -> Option<String> {
    let low = |bp: i32| {
        let minimum = spec.min_score.map(|points| i32::from(points) * 100);
        minimum.is_some_and(|minimum| bp < minimum)
    };
    if eval.verdict.fails(spec.on_inconclusive) || low(eval.head_bp) {
        let what = match eval.verdict {
            EvalVerdict::Partial => {
                "wasn't measured completely, for example because its budget was spent"
            }
            EvalVerdict::Regressed => "scored lower than the base branch",
            EvalVerdict::Inconclusive => {
                "can't tell whether the score dropped, and the org policy doesn't let that pass. More cases help"
            }
            _ => "scored under the minimum",
        };
        return Some(format!("The eval {check} {what}."));
    }
    if eval.trials != spec.trials {
        return Some(format!(
            "The eval {check} ran {} trials, and the approved number is {}.",
            eval.trials, spec.trials
        ));
    }
    // Every approved check exists for the base as well, so "nothing to compare with" isn't true.
    let base = eval.base_commit.as_deref();
    let Some(base) = base.filter(|base| c.bases.contains(&Some(*base))) else {
        return Some(format!(
            "The eval {check} wasn't compared with the commit where this branch left the default branch."
        ));
    };
    let proxy = c.policy.model_proxy.as_ref();
    if !proxy.is_some_and(|proxy| proxy.required) {
        return None;
    }
    receipts_fault(c, check, spec, eval, base, by)
}

/// Why the server's own receipts don't bear out the model calls of an eval.
fn receipts_fault(
    c: &Claims<'_>,
    check: &str,
    spec: &EvalSpec,
    eval: &EvalResult,
    base: &str,
    by: &str,
) -> Option<String> {
    let no = |what: &str| {
        Some(format!(
            "The org policy wants the model calls of {check} to go through this server, and {what}."
        ))
    };
    if eval.proxy_runs.is_empty() {
        return no("the result names none that did");
    }
    let repo = c.repo.to_string();
    let mut seen = BTreeSet::new();
    let mut tokens = 0u64;
    // The trials of the change in which the server saw a call.
    let mut trials = BTreeSet::new();
    for id in &eval.proxy_runs {
        if !seen.insert(id) {
            return no("the result names one run of them twice");
        }
        let Some(receipts) = c.receipts.iter().find(|r| r.run == *id) else {
            return no("the server has no record of a run that the result names");
        };
        if receipts.device_id != by {
            return no("a run that the result names was made by another computer");
        }
        if receipts.repo != repo || receipts.check != check {
            return no("a run that the result names was for another repo or check");
        }
        if receipts.commit != c.run.commit && receipts.commit != base {
            return no("a run that the result names was for another commit");
        }
        if receipts.commit == c.run.commit && receipts.calls > 0 {
            trials.insert(receipts.trial);
        }
        tokens = tokens.saturating_add(receipts.tokens);
    }
    // A base that was measured earlier has no runs, so only the change is counted.
    if !(1..=spec.trials).all(|trial| trials.contains(&trial)) {
        return no("the server didn't see calls for every trial of this commit");
    }
    if tokens != eval.tokens {
        return no(&format!(
            "the server counted {tokens} tokens where the result says {}",
            eval.tokens
        ));
    }
    None
}

// ---- 4. conditions ----------------------------------------------------------

/// Evaluates every condition once. `files` is the forge's own list, or `None` when it is unknown or
/// cut off. `branches` has the branch of every open PR of the commit.
pub fn needs(
    policy: &Effective,
    repo: &RepoName,
    files: Option<&[String]>,
    branches: &[String],
) -> Needs {
    let start = Instant::now();
    let checks = policy.config.checks.iter();
    let conditions = checks.filter_map(|(name, def)| Some((name, def.when.as_deref()?)));
    conditions
        .map(|(name, when)| {
            let need = if start.elapsed() > CONDITIONS_TIME {
                Some("the conditions of the other checks took too long".into())
            } else {
                needed(repo, files, branches, when)
            };
            (name.clone(), need)
        })
        .collect()
}

/// Why the check is needed. `None` when its condition is false for every branch of the commit.
fn needed(
    repo: &RepoName,
    files: Option<&[String]>,
    branches: &[String],
    when: &str,
) -> Option<String> {
    let condition = match When::parse(when) {
        Ok(condition) => condition,
        Err(error) => return Some(format!("its condition {error}")),
    };
    let Some(files) = files else {
        return Some("the list of changed files isn't known, or is too long to be complete".into());
    };
    if branches.is_empty() || branches.iter().any(String::is_empty) {
        return Some("the branch isn't known".into());
    }
    let holds = branches.iter().any(|branch| {
        condition.holds(&Change {
            repo: repo.short().into(),
            branch: branch.clone(),
            files: Some(files.to_vec()),
        })
    });
    holds.then(|| "its condition isn't false for this change".into())
}

fn join<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    items.into_iter().collect::<Vec<_>>().join(", ")
}
