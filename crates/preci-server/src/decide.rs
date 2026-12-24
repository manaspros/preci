//! What `preci/verified` says, from the facts alone.
//!
//! Every path to [`Decision::Success`] is in [`decide`]. A fact that is missing or doubtful never
//! leads there.

pub mod proof;

use std::collections::{BTreeMap, BTreeSet};

use preci_attest::statement::{Outcome, RunResult};
use preci_core::config::{CheckDef, HostedJob, Os, Where};
use preci_core::policy::{Effective, Stage};
use preci_core::report::{Compliance, GuardFlag, GuardRule};

use crate::forge::Kind;
use crate::github::WorkflowJob;
use crate::intake::Accepted;
use crate::savings::RanWhy;
use proof::{Claims, Evidence, Proof, judge};

/// Where a guard flag about no file in particular belongs: whoever owns the checks approves it.
pub(crate) const WHOLE_REPO: &str = ".preci.yml";
const HONESTY: &str = "This shows who claimed which result. It doesn't prove the run was honest.";
/// Rules of the test guard that read the changed lines. Only a developer's computer does that.
const UNGUARDED: &str = "Without a local result, the test guard saw only file names: deleted test files and protected files. It didn't look for skipped or removed tests, fewer assertions, new lint or type suppressions, or a lower test count.";

#[derive(Debug, Clone)]
pub struct Facts {
    pub forge: Kind,
    /// The commit that is decided about.
    pub head: String,
    pub now: i64,
    pub first_seen: i64,
    /// Never `Draft`: nothing is decided then.
    pub stage: Stage,
    /// Seconds after `first_seen` until hosted CI takes over.
    pub fallback_after: i64,
    pub expected_hash: String,
    /// `None` only where the forge can't tell it for any commit. Then the result has to be for
    /// exactly `head`.
    pub tree: Option<String>,
    /// The commit where the branch left the default branch.
    pub fork_point: String,
    /// The same for the default branch that this commit passed against, if it passed before.
    /// Merging a part of the branch moves the point, and that takes no pass back.
    pub passed_from: Option<String>,
    pub policy: Effective,
    pub attestation: Option<Accepted>,
    /// About what `attestation` claims.
    pub evidence: Evidence,
    pub runs: Vec<HostedRun>,
    /// File names of the listed workflows that differ from the default branch, such as `ci.yml`.
    pub changed_workflows: BTreeSet<String>,
    /// Files that those include or call and that differ too, as paths: on GitHub the repo's own
    /// actions and reusable workflows.
    pub changed_includes: BTreeSet<String>,
    /// Workflows of which preci can't see all, and why. Each is in `changed_workflows` too, because
    /// nothing says that it is unchanged.
    pub hidden_workflows: BTreeMap<String, String>,
    /// The commands that bring the default branch's versions in, when it changed some of those files
    /// after this branch left it, or some are [`Facts::outdated`].
    pub behind: Option<String>,
    /// Test files and protected files that the default branch changed after this one left it.
    pub outdated: BTreeSet<String>,
    /// What the server found in the list of changed files. It doesn't depend on a submission.
    pub found: Vec<GuardFlag>,
    /// Owners approved every file in [`needs_owner`].
    pub overridden: bool,
    /// Without that approval: which one is missing, for the check's text.
    pub approval_missing: String,
    /// No approval is possible before there is a CODEOWNERS file.
    pub no_owners: bool,
    pub from_fork: bool,
    pub spot: bool,
    pub device_active: bool,
    /// The PR changes `.preci.yml`, so a plain `preci verify` would be `modified`.
    pub changes_config: bool,
}

#[derive(Debug, Clone)]
pub struct HostedRun {
    /// `None` while GitHub hasn't said which run it started.
    pub run_id: Option<u64>,
    pub workflow: String,
    pub legs: Vec<HostedJob>,
    pub why: RanWhy,
    pub finished: bool,
    pub jobs: Vec<WorkflowJob>,
}

/// Texts are plain, without markup. `next` is one command, or empty where the forge has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Waiting {
        why: String,
        dispatch: Vec<(HostedJob, RanWhy)>,
    },
    Success {
        summary: String,
    },
    Failure {
        why: String,
        next: String,
    },
    ActionRequired {
        why: String,
        next: String,
    },
}

impl Decision {
    /// What the `heads.decision` column holds. These words are stored, so they stay the same.
    pub fn word(&self) -> &'static str {
        match self {
            Self::Waiting { .. } => "waiting",
            Self::Success { .. } => "success",
            Self::Failure { .. } => "failure",
            Self::ActionRequired { .. } => "action_required",
        }
    }
}

/// The first rule that matches decides.
pub fn decide(f: &Facts) -> Decision {
    // 1. Nothing was submitted, and there is still time.
    if f.attestation.is_none() && window_open(f) {
        return Decision::Waiting {
            why: format!(
                "Waiting for a local result. Without one, hosted CI starts {} minutes after the commit was first seen.",
                f.fallback_after / 60
            ),
            dispatch: Vec::new(),
        };
    }
    if let Some(a) = &f.attestation {
        // 2. The submission can't count. Hosted CI never makes up for it.
        if let Some((why, next)) = distrust(f, a) {
            return Decision::Failure { why, next };
        }
    }
    // Nobody can approve what the PR doesn't show: that it lacks what the default branch has.
    if let (Some(update), false) = (&f.behind, f.outdated.is_empty()) {
        return Decision::ActionRequired {
            why: format!(
                "The default branch changed test files or protected files after this branch left it: {}. Update this branch.",
                some(&f.outdated)
            ),
            next: update.clone(),
        };
    }
    if let Some(a) = &f.attestation {
        // 3. The guard compared with another commit, so it saw other changes than this PR has.
        if !right_base(f, a) {
            return Decision::ActionRequired {
                why: format!(
                    "The local run didn't compare this commit with {}, where the branch left the default branch, so the test guard may have missed changes.",
                    f.fork_point.get(..7).unwrap_or(&f.fork_point)
                ),
                next: verify(f).into(),
            };
        }
        // The guard found something, whatever `guard` says about blocking the push.
        if let Some(flagged) = flagged(f) {
            return flagged;
        }
    }

    // 4. A fork's PR can't have the spot check it was picked for.
    if picked_fork(f) && !f.overridden {
        return Decision::ActionRequired {
            why: format!(
                "The local result is good, and this PR was picked for a spot check, but hosted CI can't be started for a PR from a fork. A code owner has to look at it instead. {}",
                f.approval_missing
            ),
            next: approve(f).into(),
        };
    }

    // A build host's check that nothing has proven can't be made up for, so hosted CI would run for
    // nothing.
    let on_hosts = unproven(f, |def| {
        def.r#where == Where::Host && def.replaces.is_empty()
    });
    if !on_hosts.is_empty() {
        return Decision::ActionRequired {
            why: format!(
                "These required checks have to pass on a build host first: {}.",
                join(on_hosts.iter().map(String::as_str))
            ),
            next: verify(f).into(),
        };
    }

    let needed = needed(f);
    let states: Vec<LegState> = needed.iter().map(|leg| leg_state(f, leg)).collect();
    // 5. The branch of a fork can't be started here.
    if f.from_fork && states.contains(&LegState::NotRun) {
        return Decision::ActionRequired {
            why: format!(
                "Hosted CI can't be started for a PR from a fork, and it is needed for: {}. A maintainer can check out this PR and verify it on a machine that covers these jobs.",
                names(&needed)
            ),
            next: verify(f).into(),
        };
    }
    // 6. A PR can't weaken the workflow that judges it.
    let changed: BTreeSet<&str> = needed
        .iter()
        .map(workflow_of)
        .filter(|file| f.changed_workflows.contains(*file))
        .collect();
    if let (Some(update), false) = (&f.behind, needed.is_empty()) {
        let old = changed
            .iter()
            .copied()
            .chain(f.changed_includes.iter().map(String::as_str));
        let old = join(old);
        if !old.is_empty() {
            return Decision::ActionRequired {
                why: format!(
                    "The workflows that have to check this commit aren't the ones on the default branch now: {old}. Update this branch."
                ),
                next: update.clone(),
            };
        }
    }
    if !needed.is_empty() && !f.overridden {
        let hidden = changed
            .iter()
            .find_map(|file| f.hidden_workflows.get(*file));
        if let Some(why) = hidden {
            return Decision::ActionRequired {
                why: format!(
                    "Hosted CI has to check this PR, but preci can't see everything that decides what it runs: {why}. So an owner has to look at it. {}",
                    f.approval_missing
                ),
                next: approve(f).into(),
            };
        }
        let changed = join(
            changed
                .into_iter()
                .chain(f.changed_includes.iter().map(String::as_str)),
        );
        if !changed.is_empty() {
            return Decision::ActionRequired {
                why: format!(
                    "This PR changes a workflow that has to check it: {changed}. {}",
                    f.approval_missing
                ),
                next: approve(f).into(),
            };
        }
    }
    // 7. Hosted jobs that haven't finished.
    let unfinished: Vec<&HostedJob> = needed
        .iter()
        .zip(&states)
        .filter(|(_, state)| matches!(state, LegState::NotRun | LegState::Running))
        .map(|(leg, _)| leg)
        .collect();
    if !unfinished.is_empty() {
        let covered = covered_now(f);
        let to_start = needed
            .iter()
            .zip(&states)
            // In stage `report` the workflows still start on their own.
            .filter(|(_, state)| **state == LegState::NotRun && f.stage == Stage::Enforce)
            .map(|(leg, _)| {
                let why = if f.attestation.is_none() {
                    RanWhy::Fallback
                } else if covered.contains(leg) {
                    RanWhy::SpotCheck
                } else {
                    RanWhy::Uncovered
                };
                (leg.clone(), why)
            })
            .collect();
        let reason = if f.attestation.is_none() {
            "No local result arrived in time."
        } else if f.spot {
            "The local result is good, and this PR was picked for a spot check."
        } else {
            "The local result doesn't cover every hosted job."
        };
        return Decision::Waiting {
            why: format!(
                "{reason} Waiting for hosted CI: {}.",
                join(unfinished.iter().map(|leg| leg.name.as_str()))
            ),
            dispatch: to_start,
        };
    }
    // 8. Hosted jobs that didn't pass.
    for (leg, state) in needed.iter().zip(&states) {
        if let LegState::Bad { run_id, conclusion } = state {
            return hosted_failure(f.forge, leg, *run_id, conclusion.as_deref());
        }
    }
    // 9. Required checks that nothing has proven, such as those skipped on a machine that can't
    // run them. Why they were skipped is the client's word, so it isn't asked for.
    let unproven = unproven(f, |_| true);
    if !unproven.is_empty() {
        return Decision::ActionRequired {
            why: format!(
                "These required checks haven't passed yet, and no hosted job stands in for them: {}.",
                join(unproven.iter().map(String::as_str))
            ),
            next: verify(f).into(),
        };
    }
    let locally = passed_locally(f);
    if !any_counts(f) && needed.is_empty() {
        return Decision::ActionRequired {
            why: "No check has passed for this commit, so there is nothing to verify it by.".into(),
            next: verify(f).into(),
        };
    }
    // 10. As rule 3, but hosted CI didn't have to wait for the approval.
    if let Some(flagged) = flagged(f) {
        return flagged;
    }
    // 11.
    Decision::Success {
        summary: summary(f, &locally, &needed),
    }
}

/// The required checks among those that `which` picks that nothing has proven, with what is known
/// about each.
fn unproven(f: &Facts, which: impl Fn(&CheckDef) -> bool) -> Vec<String> {
    let checks = f.policy.config.checks.iter();
    checks
        .filter(|(name, def)| def.required && which(def) && !is_proven(f, name, &def.replaces))
        .map(|(name, def)| {
            let place = where_it_runs(def).map(|place| format!("runs on {place}"));
            let why = Claims::of(f).and_then(|claims| match judge(&claims, name) {
                Proof::Open(why) => Some(why).filter(|why| !why.is_empty()),
                _ => None,
            });
            let known: Vec<String> = place.into_iter().chain(why).collect();
            if known.is_empty() {
                name.clone()
            } else {
                format!("{name} ({})", known.join("; "))
            }
        })
        .collect()
}

/// Every guard flag: the submission's, those of its build hosts, and what the server found itself.
fn guard(f: &Facts) -> Vec<&GuardFlag> {
    let submitted = f.attestation.iter();
    let on_hosts = f.evidence.host_runs.iter();
    submitted
        .flat_map(|a| &a.statement.predicate.guard)
        .chain(on_hosts.flat_map(|host| &host.statement.predicate.guard))
        .chain(&f.found)
        .collect()
}

fn flagged(f: &Facts) -> Option<Decision> {
    let guard = guard(f);
    (!guard.is_empty() && !f.overridden).then(|| Decision::ActionRequired {
        why: format!(
            "The test guard flagged this change: {}. {}",
            flags(f.forge, &guard),
            f.approval_missing
        ),
        next: approve(f).into(),
    })
}

/// The hosted jobs this submission stands in for, and the rest.
///
/// A job claimed by several checks is covered only if all of them passed, each on the job's OS and
/// with the job's tool versions, or aren't needed for this change.
pub fn covered(f: &Facts) -> (Vec<HostedJob>, Vec<HostedJob>) {
    covered_by(f, |_| true)
}

/// The covered jobs whose checks all ran on the computer that sent the submission. If hosted CI
/// fails one of these, that computer was wrong.
pub fn vouched_for(f: &Facts) -> Vec<HostedJob> {
    let own = |proof: &Proof<'_>| match proof {
        Proof::Passed(ran) => ran.iter().all(|run| run.host.is_none()),
        _ => false,
    };
    covered_by(f, own).0
}

/// The covered jobs whose checks all ran somewhere.
pub fn ran_elsewhere(f: &Facts) -> Vec<HostedJob> {
    covered_by(f, |proof| matches!(proof, Proof::Passed(_))).0
}

fn covered_by(f: &Facts, counts: impl Fn(&Proof<'_>) -> bool) -> (Vec<HostedJob>, Vec<HostedJob>) {
    let claims = Claims::of(f);
    let is_covered = |job: &HostedJob| {
        let Some(claims) = &claims else { return false };
        f.policy.covers(&job.id, |check| {
            let proof = judge(claims, check);
            let fits = match &proof {
                Proof::Passed(ran) => ran.iter().all(|run| {
                    let unknown = BTreeMap::new();
                    let tools = run.outcome.toolchain.as_ref().unwrap_or(&unknown);
                    run.platform.os == job.os && toolchain_matches(&job.toolchain, tools)
                }),
                Proof::NotNeeded => true,
                Proof::Open(_) | Proof::Refused(_) => false,
            };
            fits && counts(&proof)
        })
    };
    f.policy.config.hosted.iter().cloned().partition(is_covered)
}

/// Percent of a device's submissions that hosted CI re-runs. `device_submissions` counts the
/// earlier ones. A `base` of 0 turns spot checks off.
pub fn spot_rate(base: u8, device_submissions: u64, agent: bool) -> u8 {
    if base == 0 {
        return 0;
    }
    let by_agent = if agent { 20 } else { 0 };
    let new_device = if device_submissions < 10 { 30 } else { 0 };
    base.max(by_agent).max(new_device).min(100)
}

/// Whether there is a submission that counts as a passing run of the approved checks.
pub fn trusted(f: &Facts) -> bool {
    f.attestation
        .as_ref()
        .is_some_and(|a| distrust(f, a).is_none() && right_base(f, a))
}

/// Whether the run compared the commit with the one where its branch left the default branch.
fn right_base(f: &Facts, a: &Accepted) -> bool {
    let base = &a.statement.predicate.base_commit;
    *base == f.fork_point || Some(base) == f.passed_from.as_ref()
}

/// The hosted jobs that must pass on GitHub: those the submission doesn't cover, or all of them
/// without a submission or for a spot check.
///
/// A job that already failed there is needed as well: a local claim doesn't outweigh it.
pub fn needed(f: &Facts) -> Vec<HostedJob> {
    let covered = if f.spot && !f.from_fork {
        Vec::new()
    } else {
        covered_now(f)
    };
    let hosted = &f.policy.config.hosted;
    let is_needed = |leg: &&HostedJob| !covered.contains(leg) || failed_there(f, leg);
    hosted.iter().filter(is_needed).cloned().collect()
}

/// Whether an owner's look has to replace a spot check.
pub(crate) fn picked_fork(f: &Facts) -> bool {
    f.spot && f.from_fork && !covered_now(f).is_empty()
}

/// The files that an owner must approve before this commit can pass.
pub fn needs_owner(f: &Facts) -> Vec<String> {
    let guard = guard(f)
        .into_iter()
        .map(|flag| flag.file.clone().unwrap_or_else(|| WHOLE_REPO.into()));
    let needed = needed(f);
    let workflows = needed
        .iter()
        .map(workflow_of)
        .filter(|file| f.changed_workflows.contains(*file))
        .map(|file| workflow_path(f.forge, file));
    let includes = f.changed_includes.iter().filter(|_| !needed.is_empty());
    let files: BTreeSet<String> = guard
        .chain(workflows)
        .chain(includes.cloned())
        .chain(picked_fork(f).then(|| WHOLE_REPO.into()))
        .collect();
    files.into_iter().collect()
}

/// `ci.yml` of `ci.yml/test`.
pub fn workflow_of(job: &HostedJob) -> &str {
    job.id.split_once('/').map_or(&job.id, |(file, _)| file)
}

/// Where a workflow's file is. GitLab and Bitbucket have one for the whole repo, whatever a hosted
/// id says.
pub fn workflow_path(forge: Kind, file: &str) -> String {
    match forge {
        Kind::Github => format!(".github/workflows/{file}"),
        Kind::Gitlab => ".gitlab-ci.yml".into(),
        Kind::Bitbucket => "bitbucket-pipelines.yml".into(),
    }
}

/// Lets a PR through that an owner has to approve. Bitbucket has neither labels nor a command.
fn override_command(forge: Kind) -> &'static str {
    match forge {
        Kind::Github => "gh pr edit --add-label preci-override",
        Kind::Gitlab => "glab mr update --label preci-override",
        Kind::Bitbucket => "",
    }
}

/// Whether two entries name the same job and matrix leg.
pub fn same_leg(a: &HostedJob, b: &HostedJob) -> bool {
    a.id == b.id && a.leg == b.leg
}

fn window_open(f: &Facts) -> bool {
    f.now < f.first_seen.saturating_add(f.fallback_after)
}

/// How to get the approval.
fn approve(f: &Facts) -> &'static str {
    match (f.no_owners, f.forge) {
        (false, forge) => override_command(forge),
        (true, Kind::Github) => {
            "mkdir -p .github && echo \"* @your-org/your-team\" >> .github/CODEOWNERS"
        }
        (true, Kind::Gitlab) => "echo \"* @your-group\" >> CODEOWNERS",
        (true, Kind::Bitbucket) => {
            "mkdir -p .bitbucket && echo \"* @{uuid-of-a-person}\" >> .bitbucket/CODEOWNERS"
        }
    }
}

fn verify(f: &Facts) -> &'static str {
    if f.changes_config {
        "preci verify --approved"
    } else {
        "preci verify"
    }
}

/// Why a submission can't count, and the next command.
fn distrust(f: &Facts, a: &Accepted) -> Option<(String, String)> {
    let run = &a.statement.predicate;
    let no = |why: String| Some((why, verify(f).to_string()));
    if !f.device_active {
        return Some((
            "The device that sent this result is suspended or revoked, so its results don't count. A suspension holds for every device of the same person until an admin restores one of them.".into(),
            "preci doctor".into(),
        ));
    }
    match &f.tree {
        Some(tree) if tree.is_empty() || run.tree != *tree => {
            return no("The local run checked other files than this commit has.".into());
        }
        Some(_) => {}
        None if f.head.is_empty() || a.statement.commit != f.head => {
            return no(format!(
                "The local run was for another commit than this one. {}",
                uncompared(f.forge)
            ));
        }
        None => {}
    }
    match run.compliance {
        Compliance::Compliant => {}
        Compliance::Modified => {
            return no("The local run used an edited .preci.yml, not the approved checks.".into());
        }
        Compliance::Stale | Compliance::Unknown => {
            return no("The local run didn't use the current org policy.".into());
        }
    }
    if f.expected_hash.is_empty() || run.config_hash != f.expected_hash {
        return no("The local run used other checks than the approved ones. If the default branch changed .preci.yml, update this branch first.".into());
    }
    let mut seen = BTreeSet::new();
    for check in &run.checks {
        if !f.policy.config.checks.contains_key(&check.name) || !seen.insert(&check.name) {
            return no(format!(
                "The local result lists the check {}, which isn't in the approved checks or is there twice.",
                check.name
            ));
        }
    }
    let failed: Vec<&str> = run
        .checks
        .iter()
        .filter(|check| matches!(check.status, Outcome::Failed | Outcome::TimedOut))
        .map(|check| check.name.as_str())
        .collect();
    if !failed.is_empty() {
        return no(format!(
            "These checks failed in the local run: {}. Fix them and push again.",
            join(failed)
        ));
    }
    let required = f
        .policy
        .config
        .checks
        .iter()
        .filter(|(_, def)| def.required);
    let missing: Vec<&str> = required
        .map(|(name, _)| name.as_str())
        .filter(|name| !run.checks.iter().any(|check| check.name == *name))
        .collect();
    if !missing.is_empty() {
        return no(format!(
            "The local result says nothing about these required checks: {}.",
            join(missing)
        ));
    }
    if run.result != RunResult::Passed {
        return no("The local run failed.".into());
    }
    proof::refusal(&Claims::made_by(f, a)).and_then(no)
}

/// Said wherever a result counts, or doesn't, by its commit alone.
fn uncompared(forge: Kind) -> String {
    format!(
        "{} doesn't tell what is in a commit, so the files couldn't be compared, only the commit's ID.",
        forge.name()
    )
}

/// The checks that passed on the computer that sent the submission.
fn passed_locally(f: &Facts) -> Vec<&str> {
    let Some(claims) = Claims::of(f) else {
        return Vec::new();
    };
    let own = |name: &&str| match judge(&claims, name) {
        Proof::Passed(ran) => ran.iter().all(|run| run.host.is_none()),
        _ => false,
    };
    let checks = f.policy.config.checks.keys();
    checks.map(String::as_str).filter(own).collect()
}

/// Whether the submission proves anything about a check.
fn any_counts(f: &Facts) -> bool {
    let mut checks = f.policy.config.checks.keys();
    Claims::of(f).is_some_and(|claims| checks.any(|check| judge(&claims, check).counts()))
}

fn covered_now(f: &Facts) -> Vec<HostedJob> {
    covered(f).0
}

/// Every version the job names must be there, compared part by part: `22` matches `22.14.0`, and
/// doesn't match `220.1`.
fn toolchain_matches(wanted: &BTreeMap<String, String>, found: &BTreeMap<String, String>) -> bool {
    let parts = |version: &str| -> Vec<String> {
        let version = version.trim();
        let version = version.strip_prefix('v').unwrap_or(version);
        version.split('.').map(str::to_string).collect()
    };
    wanted.iter().all(|(tool, version)| {
        found.get(tool).is_some_and(|found| {
            let (wanted, found) = (parts(version), parts(found));
            found.starts_with(&wanted)
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LegState {
    NotRun,
    Running,
    Passed,
    /// `conclusion` is `None` when the run has no such job, or GitHub gave no conclusion.
    Bad {
        run_id: Option<u64>,
        conclusion: Option<String>,
    },
}

fn leg_state(f: &Facts, leg: &HostedJob) -> LegState {
    let runs: Vec<&HostedRun> = f
        .runs
        .iter()
        // Runs that people started prove something only while nothing is enforced.
        .filter(|run| run.why != RanWhy::Shadow || f.stage == Stage::Report)
        .filter(|run| run.workflow == workflow_of(leg))
        .filter(|run| run.legs.iter().any(|other| same_leg(other, leg)))
        .collect();
    if runs.is_empty() {
        return LegState::NotRun;
    }
    if runs.iter().any(|run| !run.finished) {
        return LegState::Running;
    }
    for run in runs {
        let bad = |conclusion| LegState::Bad {
            run_id: run.run_id,
            conclusion,
        };
        let mut jobs = run
            .jobs
            .iter()
            .filter(|job| job.name == leg.name)
            .peekable();
        if jobs.peek().is_none() {
            return bad(None);
        }
        // Only `success`: GitHub also counts `skipped` and `neutral` as passing.
        if let Some(job) = jobs.find(|job| job.conclusion.as_deref() != Some("success")) {
            return bad(job.conclusion.clone());
        }
    }
    LegState::Passed
}

fn failed_there(f: &Facts, leg: &HostedJob) -> bool {
    matches!(
        leg_state(f, leg),
        LegState::Bad { conclusion: Some(how), .. } if how == "failure" || how == "timed_out"
    )
}

/// Whether the submission proves the check, or every hosted job it replaces passed on GitHub.
fn is_proven(f: &Facts, check: &str, replaces: &[String]) -> bool {
    if Claims::of(f).is_some_and(|claims| judge(&claims, check).counts()) {
        return true;
    }
    !replaces.is_empty()
        && replaces.iter().all(|id| {
            let mut legs = f.policy.config.hosted.iter().filter(|leg| leg.id == *id);
            let passed = |leg: &HostedJob| leg_state(f, leg) == LegState::Passed;
            legs.next().is_some_and(passed) && legs.all(passed)
        })
}

/// Where a check that not every machine can run has to run.
fn where_it_runs(def: &CheckDef) -> Option<String> {
    let systems: Vec<&str> = def.os.iter().map(|os| os_name(*os)).collect();
    let systems = systems.join(" or ");
    match def.r#where {
        Where::Remote => Some("hosted CI only".into()),
        Where::Host => {
            let labels = def.host.iter().flat_map(|host| &host.labels);
            let wanted = labels.map(String::as_str).chain(Some(&*systems));
            let wanted = join(wanted.filter(|text| !text.is_empty()));
            Some(if wanted.is_empty() {
                "a build host".into()
            } else {
                format!("a build host with {wanted}")
            })
        }
        _ => Some(systems).filter(|systems| !systems.is_empty()),
    }
}

fn os_name(os: Os) -> &'static str {
    match os {
        Os::Linux => "Linux",
        Os::Macos => "macOS",
        Os::Windows => "Windows",
    }
}

fn hosted_failure(
    forge: Kind,
    leg: &HostedJob,
    run_id: Option<u64>,
    conclusion: Option<&str>,
) -> Decision {
    let jobs = |id| format!("glab ci get --pipeline-id {id} --with-job-details");
    let place = match (forge, run_id) {
        (Kind::Bitbucket, Some(id)) => format!(" See pipeline {id} in Bitbucket."),
        _ => String::new(),
    };
    let Some(conclusion) = conclusion else {
        return Decision::Failure {
            why: format!(
                "Hosted CI has no finished job named \"{}\", which the org policy or .preci.yml lists for {}.{place}",
                leg.name, leg.id
            ),
            next: match (forge, run_id) {
                (Kind::Github, _) => "preci policy workflows".into(),
                (Kind::Gitlab, Some(id)) => jobs(id),
                (Kind::Gitlab, None) => "glab ci list".into(),
                (Kind::Bitbucket, _) => String::new(),
            },
        };
    };
    let what = match conclusion {
        "failure" => "failed".to_string(),
        "timed_out" => "timed out".to_string(),
        other => format!("ended as \"{other}\", which isn't a pass"),
    };
    Decision::Failure {
        why: format!("The hosted job {} {what}.{place}", leg.name),
        next: match (forge, run_id) {
            (Kind::Github, Some(id)) => format!("gh run view {id} --log-failed"),
            (Kind::Github, None) => "gh run list".into(),
            (Kind::Gitlab, Some(id)) => jobs(id),
            (Kind::Gitlab, None) => "glab ci list".into(),
            (Kind::Bitbucket, _) => String::new(),
        },
    }
}

fn flags(forge: Kind, guard: &[&GuardFlag]) -> String {
    let more = format!("more files changed than {} lists", forge.name());
    let mut files: Vec<&str> = Vec::new();
    for flag in guard {
        // The words of a submission aren't repeated, only its file names.
        let file = flag.file.as_deref().unwrap_or(match flag.rule {
            GuardRule::TestFileDeleted => &more,
            GuardRule::ProtectedFileEdited => "a protected pattern that isn't valid",
            _ => "fewer tests ran than before",
        });
        if !files.contains(&file) {
            files.push(file);
        }
    }
    join(files)
}

/// The first few of these files, and how many more there are.
fn some(files: &BTreeSet<String>) -> String {
    const SHOWN: usize = 5;
    let mut shown: Vec<String> = files.iter().take(SHOWN).cloned().collect();
    if files.len() > SHOWN {
        shown.push(format!("{} more", files.len() - SHOWN));
    }
    join(shown.iter().map(String::as_str))
}

fn summary(f: &Facts, locally: &[&str], needed: &[HostedJob]) -> String {
    let mut lines = Vec::new();
    if let Some(a) = &f.attestation
        && !locally.is_empty()
    {
        let os = os_name(a.statement.predicate.platform.os);
        lines.push(format!(
            "Passed on a developer's machine ({os}): {}.",
            join(locally.iter().copied())
        ));
        if f.tree.is_none() {
            lines.push(uncompared(f.forge));
        }
    }
    if let Some(claims) = Claims::of(f) {
        lines.extend(proof::notes(&claims));
    }
    if !needed.is_empty() {
        lines.push(format!("Passed on hosted CI: {}.", names(needed)));
    }
    let optional: Vec<&str> = f
        .policy
        .config
        .checks
        .iter()
        .filter(|(name, def)| !def.required && !is_proven(f, name, &def.replaces))
        .map(|(name, _)| name.as_str())
        .collect();
    if !optional.is_empty() {
        lines.push(format!(
            "Optional checks that didn't run: {}.",
            join(optional)
        ));
    }
    let skipped: Vec<HostedJob> = f
        .policy
        .config
        .hosted
        .iter()
        .filter(|leg| !needed.contains(leg) && leg_state(f, leg) == LegState::NotRun)
        .cloned()
        .collect();
    if !skipped.is_empty() && f.stage == Stage::Enforce {
        lines.push(format!(
            "Hosted jobs that didn't have to run: {}.",
            names(&skipped)
        ));
    }
    if picked_fork(f) {
        lines.push("Picked for a spot check, which a PR from a fork can't have. A code owner approved it instead.".into());
    }
    if f.overridden && !needs_owner(f).is_empty() {
        lines.push(format!(
            "Approved by a code owner: {}.",
            join(needs_owner(f).iter().map(String::as_str))
        ));
    }
    lines.push(match f.attestation {
        Some(_) => HONESTY.into(),
        None => UNGUARDED.into(),
    });
    lines.join("\n")
}

fn names(legs: &[HostedJob]) -> String {
    join(legs.iter().map(|leg| leg.name.as_str()))
}

fn join<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    items.into_iter().collect::<Vec<_>>().join(", ")
}
