//! The run pipeline: resolve, discover, skip, inject reporters, execute, rerun, parse,
//! fingerprint and classify, guard, save, prune. Rendering is left to the caller.

use preci_core::proc::{Held, Input};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use indexmap::IndexMap;
use preci_attest::dsse::Envelope;
use preci_core::config::{
    CheckDef, CheckKind, GuardMode, Mode, OnNoResources, Os, ReportSpec, Trigger, Where,
};
use preci_core::git::Repo;
use preci_core::inside;
use preci_core::paths::{CheckDir, PreciPaths};
use preci_core::policy::Effective;
use preci_core::repo_name::RepoName;
use preci_core::report::{
    CheckResult, CheckStatus, Chosen, EvalResult, Failure, GuardFlag, GuardRule, InputChanges,
    NotStarted, Novelty, OffCheck, OnBase, OpenChanges, ResourceUse, RunId, RunReport, SkipReason,
};
use preci_digest::{
    ParseInput, RanTests, Seen, fallback_failures, missing_program, parse_in, real_failures,
};
use preci_flaky::{History, fingerprint};
use preci_index::Index;
use preci_runner::cache::{Counted, PassCache, Snapshot, affected};
use preci_runner::{
    CheckExecution, Deadline, ExecPlan, ReadVanished, RunEvent, RunOptions, execute,
};

use crate::hint::{WRITABLE, hinted};
use crate::prep::{self, Prepared};
use crate::probe::BaseWorktree;
use crate::resolve::{
    OrgContext, Remarks, Resolved, head_of, label_base, resolve, resolve_for_push,
};
use crate::trust::Admission;
use crate::verify::clean_env::{CleanEnv, Env, command_text};
use crate::verify::worktree::MadeWith;

mod condition;
mod evals;
mod hosts;
mod known_tool;
mod on_base;
mod org_proxy;
mod passes;
pub(crate) mod progress;
mod quarantine;
pub(crate) mod shared;
mod tries;

use condition::{Answer, Facts};
use passes::Passes;
use tries::{Found, Read, Reader, Tries};

/// Retention applied after every run (spec §6.6).
const KEEP_RUNS: usize = 50;
const KEEP_BYTES: u64 = 500 * 1024 * 1024;
/// Most failures a base probe is attempted for, and how long it may take in total.
const PROBE_MAX_FAILURES: usize = 5;
const PROBE_BUDGET: Duration = Duration::from_secs(120);

/// Called for every run event (a check starts, prints a line, finishes).
pub type EventSink = Arc<dyn Fn(RunEvent) + Send + Sync>;

#[derive(Clone, Default)]
pub struct PipelineOpts {
    /// Run only these checks, whatever their `paths` say. Empty means all of them.
    pub only: Vec<String>,
    /// Run every check, also those whose `paths` no changed file matches.
    pub all: bool,
    /// The agent event that started the run. A trigger the config does not list runs nothing.
    pub trigger: Option<Trigger>,
    /// The caller will show agent output. Kept in the run's metadata.
    pub agent: bool,
    /// Use this run id (a detached run gets its id before the child starts).
    pub run_id: Option<String>,
    /// Progress events, for a spinner.
    pub on_event: Option<EventSink>,
    /// Check a clean copy of `HEAD`, with a short list of variables. A push or a pull request does
    /// that by itself when the config says `clean: true`.
    pub clean: bool,
    /// Check this clean checkout instead of the working copy. Set by [`crate::verify`].
    pub at: Option<VerifiedAt>,
    /// Run the checks of the base branch, whatever the working copy's `.preci.yml` says. See
    /// [`crate::resolve::resolve_for_push`].
    pub approved: bool,
    /// Take no saved pass. The passes of this run are saved.
    pub fresh: bool,
    /// When a push stops waiting. What is done by then counts, the rest is reported as not checked.
    pub deadline: Option<Deadline>,
    /// Set by the pipeline itself.
    pub failed_there: Option<shared::FailedThere>,
}

impl PipelineOpts {
    /// Whether the result says something to others about the commit. Every check then runs: no
    /// cached pass, no `paths` filter, and no approval given on this computer.
    pub(crate) fn proves(&self) -> bool {
        self.at.as_ref().is_some_and(|at| at.why != Why::Run)
    }

    /// The environment of the checks, when they don't get that of this process.
    fn clean_env(&self) -> Option<&CleanEnv> {
        self.at.as_ref()?.clean_env.as_ref()
    }
}

/// What a run on a clean checkout is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// `preci run --clean`: like any run, only somewhere else.
    Run,
    /// `preci verify`.
    Proof,
    /// The job of a build host.
    Host,
}

/// A clean checkout of one commit.
#[derive(Debug, Clone)]
pub struct VerifiedAt {
    pub root: PathBuf,
    pub commit: String,
    /// Files that git calls changed right after it wrote them, by the hash of what it wrote. A
    /// file that `.gitattributes` calls `text` but that was committed with CRLF is one.
    pub odd: BTreeMap<String, String>,
    pub why: Why,
    /// What its packages come from.
    pub(crate) made_with: MadeWith,
    /// See [`RunOptions::env`]. Holds for reruns and for the base commit, too.
    pub(crate) env: Env,
    /// On a laptop, where `env` is from.
    pub(crate) clean_env: Option<CleanEnv>,
    /// Folders with packages that the working copy has and this one doesn't, for lack of a `setup`.
    pub lacks: Vec<String>,
    /// Remarks for everyone who reads the result.
    pub notes: Vec<String>,
    /// What the working copy has and the commit doesn't. For whoever is at this computer.
    pub not_committed: Option<String>,
    /// Remarks for the human view.
    pub asides: Vec<String>,
}

/// Everything a caller needs to show and act on a finished run.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub report: RunReport,
    pub mode: Mode,
    /// Remarks for the human view (modified config, no base, guard note, probe problems).
    pub notes: Vec<String>,
    /// 0 pass, 1 checks failed, 2 guard block, 3 timeout.
    pub exit_code: i32,
    /// What build hosts signed about checks of this run.
    pub host_runs: Vec<Envelope>,
}

#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error(
        "this repo has no commits yet, so there is nothing to check. Make a first commit, then run `preci run`."
    )]
    NoCommits,
    #[error(
        "no checks to run here: there is no .preci.yml, CI entry point, workflow or test script. Run `preci init` to set some up."
    )]
    NoChecks,
    #[error(
        "`--only` named `{unknown}`, but this repo's checks are: {available}. Run `{rerun}` with one of those."
    )]
    UnknownCheck {
        unknown: String,
        available: String,
        rerun: String,
    },
    #[error(
        "`--only` named `{name}`, which does not run, because {by} turned it off: {reason}. To run the other checks, run `preci run`."
    )]
    CheckOff {
        name: String,
        by: String,
        reason: String,
    },
    #[error("every check of this repo is off: {0}. To see them, run `preci status`.")]
    AllOff(String),
    /// Commands from the org policy, the shared checks or a changed base `.preci.yml` wait for a person. Exit code 2.
    #[error("{0}")]
    NotApproved(String),
}

/// Run the pipeline and return the report.
pub async fn run_pipeline(repo: &Repo, opts: PipelineOpts) -> Result<RunReport> {
    Ok(run_pipeline_full(repo, opts).await?.report)
}

/// Run the pipeline and return the report with its exit code and notes.
pub async fn run_pipeline_full(repo: &Repo, mut opts: PipelineOpts) -> Result<RunOutcome> {
    head_of(repo)?;
    if opts.at.is_none() {
        crate::main_branch::look(repo);
    }
    let resolved = match opts.approved {
        true => resolve_for_push(repo)?,
        false => resolve(repo)?,
    };
    // Before anything can run, whatever `--only` and the trigger select below.
    let resolved = match crate::trust::admit(
        repo,
        &resolved,
        opts.trigger.unwrap_or(preci_core::config::Trigger::Push),
    )? {
        Admission::All => resolved,
        Admission::Earlier(earlier) => *earlier,
        Admission::Nothing(all) => {
            let may = crate::agent_yes::may(repo, &resolved);
            let mut message = all.message_for(may);
            for line in &resolved.addresses {
                message.push('\n');
                message.push_str(line);
            }
            return Err(PipelineError::NotApproved(message).into());
        }
    };
    if opts.clean || (opts.trigger.is_some() && resolved.config.clean) {
        return Box::pin(crate::verify::run_clean(repo, resolved, opts)).await;
    }
    // Held until the report is saved.
    let _lead = match shared::join(repo, &resolved, &mut opts).await {
        shared::Shared::Took(outcome) => return Ok(*outcome),
        shared::Shared::Run(lead) => lead,
    };
    Box::pin(run_resolved(repo, resolved, opts)).await
}

/// Run the checks of `resolved`, all of which are approved.
///
/// Its future is large, and so is that of a clean run. Callers box them: on Windows the main thread has
/// 1 MB of stack, and a debug build was 45 KB short of it.
pub(crate) async fn run_resolved(
    repo: &Repo,
    resolved: Resolved,
    opts: PipelineOpts,
) -> Result<RunOutcome> {
    let head = match &opts.at {
        Some(at) => at.commit.clone(),
        None => head_of(repo)?,
    };
    let paths = PreciPaths::for_repo(repo);
    exclude_scratch_dir(repo);
    let approved = resolved.approved().cloned();
    let off = resolved.off_checks();
    let remarks = resolved.remarks();
    let Resolved {
        config,
        compliance,
        base: base_sha,
        org,
        shared: _,
        shared_missing,
        broken: _,
        no_policy,
        off: _,
        origins,
        mut notes,
        addresses,
        hash: config_hash,
        sources: _,
        waits: _,
        basis: _,
    } = resolved;
    if config.checks.is_empty()
        && let Some(missing) = no_policy
    {
        return Err(missing.into());
    }
    // Otherwise there is something to say about the checks that did not run.
    if config.checks.is_empty() && off.is_empty() && shared_missing.is_none() {
        return Err(PipelineError::NoChecks.into());
    }
    if compliance == preci_core::report::Compliance::Unknown
        && !repo.root.join(".preci.yml").exists()
    {
        notes.push(crate::output::DETECTED_NOTE.to_string());
    }
    let on_no_resources = crate::machine::on_no_resources(repo, &config, compliance);
    let mut selected: IndexMap<String, CheckDef> = config.checks.clone();
    // They stand in for steps on GitHub, which have this. It is part of what a result is about.
    let workflows = crate::cmd::hosted::workflow_texts(repo);
    for name in
        preci_discover::skip::stand_ins(&repo.root, &workflows, &config, crate::hosted_mark::here())
    {
        if let Some(def) = selected.get_mut(&name) {
            def.env.entry("CI".into()).or_insert_with(|| "true".into());
        }
    }
    if !opts.only.is_empty() {
        for name in &opts.only {
            if let Some(off) = off.iter().find(|off| off.name == *name) {
                return Err(PipelineError::CheckOff {
                    name: name.clone(),
                    by: off.by.clone(),
                    reason: off.reason.clone(),
                }
                .into());
            }
            if !config.checks.contains_key(name) {
                let available: Vec<&str> = config.checks.keys().map(String::as_str).collect();
                return Err(PipelineError::UnknownCheck {
                    unknown: name.clone(),
                    available: available.join(", "),
                    rerun: available.first().map_or_else(
                        || preci_digest::command::again(opts.at.is_some()).to_string(),
                        |name| preci_digest::command::rerun_in(opts.at.is_some(), name),
                    ),
                }
                .into());
            }
        }
        selected.retain(|name, _| opts.only.contains(name));
    }
    let partial = selected.len() < config.checks.len();
    let chosen = match () {
        () if !opts.only.is_empty() => Chosen::Named,
        () if opts.all || opts.proves() => Chosen::All,
        () => Chosen::Changed,
    };
    if let Some(t) = opts.trigger
        && !config.triggers.contains(&t)
    {
        notes.push(format!(
            "the {t:?} trigger is not enabled in this config, so no checks ran"
        ));
        selected.clear();
    }

    if org.is_some() {
        notes.extend(alias_note(repo));
    }
    // From the repo itself: a clean checkout is on no branch.
    let facts = Facts::of(
        repo,
        org.as_ref().map(|o| &o.repo),
        base_sha.as_deref(),
        &head,
        opts.at.is_some(),
        &selected,
    );

    let id = opts.run_id.clone().unwrap_or_else(new_run_id);
    let run_dir = paths.runs.join(&id);
    start_run(&run_dir)?;

    let label_base = label_base(repo, &head, base_sha.as_deref());
    // The checkout shares the repo's commits, state and runs. Only its files are its own.
    let files = match &opts.at {
        Some(at) => repo.linked_worktree(at.root.clone()),
        None => repo.clone(),
    };
    let made = opts.at.as_ref().map(|at| at.made_with.id(repo, &head));
    let made = made.transpose()?;
    let checks_change = change_remark(repo, &opts);
    // A signed run says itself whether the branch is behind.
    let mut main_notes = match !opts.proves() && org.is_none() {
        true => main_notes(repo, approved.as_ref()),
        false => Vec::new(),
    };
    main_notes.extend(addresses);
    if let Some(at) = &opts.at {
        main_notes.extend(at.notes.iter().cloned());
        notes.extend(at.asides.iter().cloned());
    }
    notes.extend(main_notes.iter().cloned());
    let ctx = Ctx {
        checks_change,
        main_notes,
        partial,
        chosen,
        remarks,
        repo: &files,
        home: repo,
        paths: &paths,
        label_base,
        head,
        base_sha,
        compliance,
        config_hash,
        org,
        approved,
        off,
        origins,
        shared_missing,
        mode: config.mode,
        guard_mode: config.guard,
        on_no_resources,
        selected,
        made,
        facts,
        setup: config.setup,
        all_checks: config.checks,
        id: id.clone(),
        run_dir: run_dir.clone(),
        opts,
        whole_reruns: std::sync::Mutex::default(),
    };
    match Box::pin(ctx.run(notes)).await {
        Ok(outcome) => Ok(outcome),
        Err(e) => {
            mark_failed(&run_dir, &format!("{e:#}"));
            Err(e)
        }
    }
}

/// What a push has to say about its own change to the checks.
pub(crate) fn change_remark(repo: &Repo, opts: &PipelineOpts) -> Option<String> {
    opts.approved
        .then(|| crate::ci_change::of_head(repo)?.remark(repo))
        .flatten()
}

/// How the run relates to the default branch as it is now, one line each.
fn main_notes(repo: &Repo, approved: Option<&Effective>) -> Vec<String> {
    let mut lines = crate::main_branch::remarks(repo);
    let known = crate::drift::Known::of(approved);
    lines.extend(crate::drift::note(repo, &known));
    lines
}

struct Ctx<'a> {
    /// Its files are the ones that are checked.
    repo: &'a Repo,
    /// The person's own working copy.
    home: &'a Repo,
    paths: &'a PreciPaths,
    head: String,
    /// What the change is measured against: which files changed, what the guard compares.
    base_sha: Option<String>,
    /// What NEW and BASE-FAILING are relative to; see [`label_base`].
    label_base: Option<String>,
    compliance: preci_core::report::Compliance,
    config_hash: String,
    org: Option<OrgContext>,
    /// What the org policy or the shared checks say.
    approved: Option<Effective>,
    off: Vec<OffCheck>,
    /// See [`Resolved::origins`].
    origins: BTreeMap<String, String>,
    shared_missing: Option<String>,
    /// See [`RunReport::checks_change`].
    checks_change: Option<String>,
    /// About the default branch: see [`main_notes`].
    main_notes: Vec<String>,
    partial: bool,
    chosen: Chosen,
    remarks: Remarks,
    mode: Mode,
    guard_mode: GuardMode,
    on_no_resources: OnNoResources,
    selected: IndexMap<String, CheckDef>,
    /// [`MadeWith::id`] of `head`, on a clean copy.
    made: Option<String>,
    /// What a check's `when` is asked about.
    facts: Facts,
    /// The config's `setup` commands.
    setup: Vec<Vec<String>>,
    /// Those that `--only` left out, too.
    all_checks: IndexMap<String, CheckDef>,
    id: String,
    run_dir: PathBuf,
    opts: PipelineOpts,
    /// Checks that had to be re-run whole because single tests could not be selected.
    whole_reruns: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

/// What an attempt at a check is evidence for, and where to record it.
struct Evidence<'a> {
    before: &'a Snapshot,
    /// The check's input hash in `before`.
    hash: &'a str,
    commit: &'a str,
    history: Option<&'a History>,
    /// See [`Ctx::known_writes`].
    known_writes: &'a BTreeSet<String>,
}

/// One check that went through execution, with what we learned from it.
struct Ran {
    name: String,
    exec: CheckExecution,
    status: CheckStatus,
    failures: Vec<Failure>,
    /// The tests that the run of `failures` names.
    tests: RanTests,
    /// Fingerprints of the failures whose test has passed on a retry, by its name.
    passed_again: HashSet<String>,
    tests_run: Option<u32>,
    /// Why the report that a config names was not read.
    uncounted: Option<String>,
    /// That report, from the repo's root, when the check did not write it.
    unwritten: Option<String>,
    not_started: Option<NotStarted>,
    structured: bool,
    on_base: Option<OnBase>,
    /// Passed on the first try, so its result may be cached.
    clean_pass: bool,
    eval: Option<EvalResult>,
    /// Failed tests that the org excuses, each with its last day.
    quarantined: BTreeMap<String, String>,
    ran_on: Option<String>,
    resources: Option<ResourceUse>,
    /// What a tool found whose failures can be compared with the base.
    found: Option<Found>,
}

impl Ran {
    fn new(exec: CheckExecution) -> Ran {
        Ran {
            name: exec.name.clone(),
            status: exec.status,
            resources: exec.resources.as_deref().cloned(),
            exec,
            failures: Vec::new(),
            tests: RanTests::default(),
            passed_again: HashSet::new(),
            tests_run: None,
            uncounted: None,
            unwritten: None,
            not_started: None,
            structured: false,
            on_base: None,
            clean_pass: false,
            eval: None,
            quarantined: BTreeMap::new(),
            ran_on: None,
            found: None,
        }
    }
}

impl Ran {
    /// What the next run has to know about the tests of this one, when it takes its pass.
    fn counted(&self) -> Counted {
        Counted {
            tests: self.tests_run,
            uncounted: self.uncounted.clone(),
            unwritten: self.unwritten.clone(),
        }
    }

    /// The whole check ran again, and that run counts. The failures from before stay in the report,
    /// as flaky ones when their tests have passed by name.
    fn take_whole_rerun(&mut self, exec: CheckExecution, read: Read) {
        let mut parsed = read.output;
        self.found = read.found;
        self.clean_pass = false;
        if exec.status == CheckStatus::Passed {
            self.tests_run = parsed.tests_run.or(self.tests_run);
            self.status = CheckStatus::Passed;
            return;
        }
        // The failures from before must not pass for the reason of this one: a quarantine that
        // lists them would excuse a crash.
        self.structured = parsed.structured && !parsed.failures.is_empty();
        self.tests_run = parsed.tests_run;
        self.tests = parsed.tests;
        self.status = exec.status;
        self.exec.exit_code = exec.exit_code;
        self.resources = exec.resources.as_deref().cloned();
        if self
            .resources
            .as_ref()
            .is_some_and(|r| r.shortage.is_some())
        {
            parsed.failures = crate::machine::found_before(parsed.failures);
            self.structured = parsed.structured && !parsed.failures.is_empty();
            if parsed.failures.is_empty() {
                // This run says nothing, and what failed before has passed on a retry. So the check
                // has no result. The history keeps the flaky ones.
                self.failures.clear();
            }
        }
        // The log is searched and shown by the check's name, so the one that says why the check
        // failed has to be there.
        if std::fs::copy(&exec.log_path, &self.exec.log_path).is_ok() {
            for failure in &mut self.failures {
                failure.log_lines = None;
            }
        }
        let again: HashSet<&str> = parsed
            .failures
            .iter()
            .map(|f| f.fingerprint.as_str())
            .collect();
        self.failures
            .retain(|f| !again.contains(f.fingerprint.as_str()));
        self.failures.extend(parsed.failures);
    }
}

/// See [`Repo::files_id`].
const NO_FILES_ID: &str = "git could not tell which files this run is about, so signoff and the Stop hook don't count it. To see why, run `git status`";

/// Whether this is the second try after a lack of memory. The first one can have ended for a reason of
/// its own, so a pass of the second isn't kept as proof for the next run.
fn retried(resources: Option<&ResourceUse>) -> bool {
    resources.is_some_and(|r| r.retried)
}

impl Ctx<'_> {
    fn run_options(&self) -> RunOptions {
        RunOptions {
            env: self.env().cloned(),
            governed: Some(crate::machine::governed(self.repo, &self.id)),
            deadline: self.opts.deadline,
            ..RunOptions::default()
        }
    }

    /// All that the checks find in their environment, when it is not that of this process.
    fn env(&self) -> Option<&Env> {
        self.opts.at.as_ref().map(|at| &at.env)
    }

    fn time_is_over(&self) -> bool {
        self.opts.deadline.is_some_and(|d| d.is_over())
    }

    /// What the run of a check comes to, before anybody asks whether its failures are new.
    fn entry(&self, exec: CheckExecution, p: &Prepared, read: Read) -> Ran {
        let mut parsed = read.output;
        let mut entry = Ran {
            found: read.found,
            ..Ran::new(exec)
        };
        let short = entry
            .resources
            .as_ref()
            .is_some_and(|r| r.shortage.is_some());
        if entry.exec.unfinished() {
            // Half an output is no result, and half a count would look like lost tests.
            parsed.failures.clear();
            parsed.tests_run = None;
        } else if short {
            parsed.failures = crate::machine::found_before(parsed.failures);
        }
        // Found in the log only: the check did start, so it may have found real problems.
        let mut missing = None;
        entry.not_started = (entry.status == CheckStatus::Failed && !parsed.structured && !short)
            .then(|| {
                // The runner's reason first: in a folder that does not exist, every
                // program looks missing.
                entry
                    .exec
                    .not_started
                    .clone()
                    .or_else(|| p.not_started.clone())
                    .or_else(|| {
                        missing_program(&entry.exec.log_path, entry.exec.exit_code).map(|program| {
                            let why = NotStarted::not_installed(&program);
                            missing = Some(program);
                            why
                        })
                    })
            })
            .flatten();
        if let Some(why) = &mut entry.not_started
            && let Some(env) = self.opts.clean_env()
            && let Some(better) = env.left_out.explain(&why.program)
        {
            *why = better;
        }
        // A check that never ran has no failures: they would blame the user's change.
        entry.failures = match (&entry.not_started, &missing) {
            (Some(_), Some(program)) => real_failures(parsed.failures, program),
            (Some(_), None) => Vec::new(),
            (None, _) => parsed.failures,
        };
        entry.unwritten = parsed.unwritten.take();
        entry.uncounted = parsed.stale.take().or_else(|| p.dropped.clone());
        entry.tests = parsed.tests;
        entry.tests_run = parsed.tests_run;
        entry.structured = parsed.structured;
        entry.clean_pass = entry.status == CheckStatus::Passed;
        entry
    }

    /// The name of `commit` in the history of failures. What fails or passes on a clean copy says
    /// nothing about the working copy, and the other way round.
    fn in_history(&self, commit: &str) -> String {
        match &self.opts.at {
            Some(_) => format!("{commit}+clean"),
            None => commit.to_string(),
        }
    }

    /// Let history say which failures are new, old or flaky.
    fn classify(&self, ran: &mut [Ran], history: &History, hashes: &HashMap<String, String>) {
        let base = self.label_base.as_deref().map(|b| self.in_history(b));
        for entry in ran {
            let hash = hashes.get(&entry.name).cloned().unwrap_or_default();
            for f in &mut entry.failures {
                f.novelty = history
                    .classify(&f.fingerprint, &hash, base.as_deref())
                    .unwrap_or(Novelty::Unknown);
            }
        }
    }

    /// The tool that `check` runs, when its failures can be compared with the base.
    fn known_tool(&self, check: &str) -> Option<known_tool::Known> {
        known_tool::known(&self.repo.root, &self.selected[check])?.ok()
    }

    /// Reports with a path from .preci.yml that more than one check writes, at a time when the other
    /// one can run too.
    fn shared_reports(&self, prepared: &HashMap<String, Prepared>) -> Vec<SharedReport> {
        let mut found: Vec<SharedReport> = Vec::new();
        let written = |name: &String| {
            let p = prepared.get(name).filter(|p| !p.own_report)?;
            let cwd = prep::cwd_of(&self.repo.root, &p.def);
            let path = prep::report_path(&cwd, p.report.as_ref()?);
            let path = known_tool::in_repo(Path::new(""), &path.to_string_lossy())?;
            Some(match cfg!(windows) {
                true => path.to_lowercase(),
                false => path,
            })
        };
        // Only through checks that run now: one that is skipped holds nothing back.
        let waits_for = |name: &String, other: &String| {
            let mut open = vec![name];
            let mut seen = HashSet::new();
            while let Some(name) = open.pop().filter(|n| *n != other) {
                let needs = prepared
                    .get(name)
                    .into_iter()
                    .flat_map(|p| &p.def.depends_on);
                open.extend(needs.filter(|n| prepared.contains_key(*n) && seen.insert(*n)));
            }
            seen.contains(other)
        };
        let names: Vec<&String> = self.selected.keys().collect();
        for (at, one) in names.iter().enumerate() {
            let Some(path) = written(one) else { continue };
            for other in &names[at + 1..] {
                if written(other).as_ref() == Some(&path)
                    && !waits_for(one, other)
                    && !waits_for(other, one)
                {
                    found.push(SharedReport {
                        checks: [(*one).clone(), (*other).clone()],
                    });
                }
            }
        }
        found
    }

    fn runs_on_host(&self, def: &CheckDef) -> bool {
        def.r#where == Where::Host && !self.is_host()
    }

    /// Take those checks out of `cached` that a check needs which runs now. A pass says nothing about
    /// the files that the check left behind: they can be gone, or come from a run with other inputs,
    /// and then the check that uses them would fail or pass for the wrong reason.
    fn run_what_is_needed(&self, skip: &HashMap<String, SkipReason>, cached: &mut HashSet<String>) {
        // A host makes what it needs by itself.
        let mut next: Vec<&String> = self
            .selected
            .iter()
            .filter(|(name, def)| {
                !skip.contains_key(*name) && !cached.contains(*name) && !self.runs_on_host(def)
            })
            .map(|(name, _)| name)
            .collect();
        let mut seen: HashSet<&String> = HashSet::new();
        while let Some(name) = next.pop() {
            let Some(def) = self.selected.get(name).filter(|_| seen.insert(name)) else {
                continue;
            };
            next.extend(&def.depends_on);
            // What ran on a host is not here, and an eval costs money and leaves no files.
            if !self.runs_on_host(def) && def.kind != CheckKind::Eval {
                cached.remove(name);
            }
        }
    }

    /// Whether `setup` makes other packages for this change than on the base. Then every check has
    /// to run: its `paths` don't name the packages that it uses. In the working copy nobody can tell,
    /// because the packages there are from whenever somebody installed them.
    fn other_packages(&self, changed: &preci_core::git::Changed) -> bool {
        let Some(at) = &self.opts.at else {
            return false;
        };
        let setup_of = |text: Option<String>| {
            let config = text.and_then(|text| preci_core::config::parse_config(&text).ok());
            config.map_or_else(Vec::new, |config| config.setup)
        };
        // The checks of the base run then, with its `setup`.
        let edited = !self.opts.approved && {
            let base = self.base_sha.as_deref();
            let there = base.and_then(|b| self.repo.show(b, ".preci.yml").ok().flatten());
            let here = std::fs::read_to_string(self.home.root.join(".preci.yml")).ok();
            setup_of(there) != setup_of(here)
        };
        let submodule = !self.setup.is_empty() && !changed.folders.is_empty();
        edited || submodule || changed.files.iter().any(|f| at.made_with.reads(f))
    }

    async fn run(&self, mut notes: Vec<String>) -> Result<RunOutcome> {
        let started = Instant::now();
        let started_at = now_rfc3339();
        // One line for each report that preci keeps its hands off.
        let mut left_alone = Vec::new();
        let root = self.repo.root.as_path();

        // Steps 1-3: what runs, what is skipped, what is cached.
        // A base that is `HEAD` itself says nothing about what is new: its commits may never have
        // been checked. Then, as without a base, every check runs; the pass cache keeps that cheap.
        let changed = self
            .base_sha
            .as_deref()
            .filter(|b| *b != self.head && !self.opts.proves())
            .and_then(|b| self.repo.changed(b).ok());
        let other_packages = changed.as_ref().is_some_and(|c| self.other_packages(c));
        let base_pushed = self.base_sha.as_deref().is_some_and(|base| {
            let from = self.repo.merge_base(base).ok().flatten();
            let from = from.as_deref().unwrap_or(base);
            // The remote's default branch may have it, although no ref here does yet.
            preci_agents::signoff::is_pushed(self.repo, from).unwrap_or(false)
                || crate::resolve::is_on_main(self.repo, from)
        });
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let before = Snapshot::take(self.repo).map_err(hinted(
            "could not read the files of this repo",
            "Run `git status` to see what is wrong",
        ))?;
        // After `before`: an edit between the two shows up as a change during the run.
        let tree = match &self.opts.at {
            Some(at) => self.repo.tree_of(&at.commit).ok().flatten(),
            None => self.files_id(&mut notes),
        };
        let cache = PassCache::open(self.paths);
        let settings = preci_agents::settings::load_default();
        let mut skip: HashMap<String, SkipReason> = HashMap::new();
        let mut cached: HashSet<String> = HashSet::new();
        let mut hashes: HashMap<String, String> = HashMap::new();
        // Read once: another run may drop the pass while this one goes on.
        let mut counted_before: HashMap<String, Counted> = HashMap::new();
        let mut prepared: HashMap<String, Prepared> = HashMap::new();
        let mut plan_checks: IndexMap<String, CheckDef> = IndexMap::new();
        // These don't go through the runner.
        let mut on_hosts: Vec<String> = Vec::new();
        let mut evals: Vec<String> = Vec::new();
        for (name, def) in &self.selected {
            // Its `os` is that of the host then.
            let on_host = self.runs_on_host(def);
            let reason = if def.r#where == Where::Remote {
                Some(SkipReason::RemoteOnly)
            } else if !on_host && !def.os.is_empty() && !def.os.contains(&current_os()) {
                Some(SkipReason::OsMismatch)
            } else if self.chosen == Chosen::Changed
                && !other_packages
                && changed.as_ref().is_some_and(|c| !affected(def, c))
            {
                Some(SkipReason::PathsUnaffected)
            } else {
                match def
                    .when
                    .as_deref()
                    .map(|w| condition::ask(name, w, &self.facts))
                {
                    Some(Answer::Skip) => Some(SkipReason::Condition),
                    Some(Answer::RunAnyway(why)) => {
                        notes.push(why);
                        None
                    }
                    Some(Answer::Run) | None => None,
                }
            };
            if let Some(reason) = reason {
                skip.insert(name.clone(), reason);
                plan_checks.insert(name.clone(), def.clone());
                continue;
            }
            let hash = self.hash_in(&before, def, &env).map_err(hinted(
                format!("could not hash the inputs of check `{name}`"),
                "Fix its `paths` globs in .preci.yml, then run `preci doctor`",
            ))?;
            // The guard compares the number of tests, so a pass without one is no answer to it.
            let counts = settings.guard && def.kind == CheckKind::Test;
            if !self.opts.proves() && !self.opts.fresh && cache.hit(name, &hash) {
                let counted = cache.counted(name, &hash);
                if counted.is_some() || !counts {
                    cached.insert(name.clone());
                    counted_before.insert(name.clone(), counted.unwrap_or_default());
                }
            }
            hashes.insert(name.clone(), hash);
        }
        self.run_what_is_needed(&skip, &mut cached);
        for (name, def) in &self.selected {
            if skip.contains_key(name) {
                continue;
            }
            if cached.contains(name) {
                skip.insert(name.clone(), SkipReason::PathsUnaffected);
                plan_checks.insert(name.clone(), def.clone());
                continue;
            }
            if !self.opts.proves()
                && let Some(hash) = hashes.get(name)
            {
                cache.forget(name, hash);
            }
            if self.runs_on_host(def) {
                on_hosts.push(name.clone());
                continue;
            }
            if def.kind == CheckKind::Eval {
                evals.push(name.clone());
                continue;
            }
            // Step 4: reporters.
            let mut p = prep::prepare(root, def, self.env());
            let file = self.origins.get(name).map_or(".preci.yml", String::as_str);
            let taken: Vec<String> = self
                .all_checks
                .values()
                .filter_map(|d| {
                    let report = d.report.as_ref()?;
                    Some(prep::spot(d.cwd.as_deref().map(Path::new), &report.path))
                })
                .collect();
            left_alone.extend(prep::guard_report(
                self.repo, name, file, def, &mut p, &taken,
            ));
            plan_checks.insert(name.clone(), p.def.clone());
            prepared.insert(name.clone(), p);
        }

        // Step 5: execute.
        let plan = ExecPlan {
            checks: plan_checks,
            repo_root: root.to_path_buf(),
            run_dir: self.run_dir.clone(),
            skip: skip.clone(),
        };
        let sink = self.opts.on_event.clone();
        let progress = progress::Progress::new(&self.run_dir, prepared.len(), on_hosts.clone());
        let shared_reports = self.shared_reports(&prepared);
        let mut readers = HashMap::new();
        for (name, p) in &prepared {
            let shared = shared_reports.iter().find(|s| s.checks.contains(name));
            let reader = Reader::new(p, self.known_tool(name), shared.map(SharedReport::why));
            readers.insert(name.clone(), reader);
        }
        let tries = Tries::new(self.repo.clone(), root, &self.run_dir, readers);
        let looks = Arc::clone(&tries);
        // Files that `run_on_hosts` and the evals are about are the same ones.
        let passes = Passes::new(
            (!self.opts.proves()).then(|| cache.clone()),
            self.made.clone(),
            self.repo,
            hashes
                .iter()
                .map(|(name, hash)| (name.clone(), (self.selected[name].clone(), hash.clone())))
                .collect(),
            env.clone(),
        );
        let vanished = self.vanished(&tries, &prepared);
        let options = RunOptions {
            findings: Some(Arc::new(move |exec| looks.look(exec))),
            vanished: Some(vanished),
            blocks_nothing: self.static_checks(),
            ..tries.followed(self.run_options())
        };
        let (tell, done) = tokio::sync::mpsc::unbounded_channel();
        let local = async {
            let executions = execute(&plan, &options, |e| {
                if let RunEvent::Finished(done) = &e {
                    // Before anything that needs this check starts, and may write the same file.
                    tries.ended(done);
                }
                progress.hear(&e);
                if let RunEvent::Finished(done) = &e {
                    // A run alone for a missing file is a second try, too.
                    if done.status == CheckStatus::Passed
                        && done.alone_for.is_none()
                        && !retried(done.resources.as_deref())
                    {
                        let read = tries.of(done).map(|read| read.output);
                        let dropped = prepared.get(&done.name).and_then(|p| p.dropped.clone());
                        let counted = read.map(|out| Counted {
                            tests: out.tests_run,
                            uncounted: out.stale.or(dropped),
                            unwritten: out.unwritten,
                        });
                        passes.add(&done.name, counted.unwrap_or_default());
                    }
                    let _ = tell.send(Some(done.clone()));
                }
                if let Some(f) = &sink {
                    f(e);
                }
            })
            .await;
            let _ = tell.send(None);
            executions
        };
        let hosts = async {
            let answered = self.run_on_hosts(&on_hosts, &passes).await;
            progress.hosts_done();
            answered
        };
        let (executions, from_hosts, asked) = tokio::join!(
            local,
            hosts,
            self.ask_meanwhile(done, &tries, &prepared, &hashes, &env),
        );
        passes.finish();
        // The results below are evidence for `before` only if those files are still there. An
        // agent often keeps editing while a background run is going.
        let after = if prepared.is_empty() && on_hosts.is_empty() {
            Some(before.clone())
        } else {
            self.look_again(&mut notes)
        };
        let mut changes = after
            .as_ref()
            .map(|a| before.changes_to(a))
            .unwrap_or_default();
        // The commit name results are filed under in the flaky history. A dirty working tree is
        // not the commit it started from, so its results must not count as that commit's (for
        // the base itself, "fails on base" has to mean the base's own files).
        let history_commit = if before.is_clean() {
            self.in_history(&self.head)
        } else {
            self.in_history(&format!("{}+dirty", self.head))
        };

        // Storage opened once; history is best effort.
        // `preci remove flaky` turns the flaky-test history off: nothing is read from or written
        // to it, so no failure is ever labelled flaky, new or known-failing.
        let index = Index::open(&self.paths.index_db);
        // A signed result is about the files of the commit: a check may change none of them, however
        // often it does.
        let known_writes = match self.opts.proves() {
            true => BTreeSet::new(),
            false => self.known_writes(&index, &prepared),
        };
        changes.settle(&known_writes);
        let valid = after.is_some() && !changes.invalidates();
        let history = match &index {
            Ok(_) if !settings.flaky => None,
            Ok(_) => History::open(&self.paths.index_db)
                .map_err(|e| notes.push(format!("flaky history unavailable: {e:#}")))
                .ok(),
            Err(_) => None,
        };

        // Step 7 (and the fingerprints of step 8): read what each check produced.
        let mut ran: Vec<Ran> = Vec::new();
        for mut exec in executions {
            // One that found no time or memory for its second try is reported as not checked.
            let short = exec
                .resources
                .as_ref()
                .is_some_and(|r| r.shortage.is_some());
            if let Some(file) = exec.alone_for.as_ref().filter(|_| !short) {
                left_alone.push(format!(
                    "`{}` ran once more, alone: it missed `{file}` beside another check, and that \
                     file is not there and not known to git. This result counts",
                    exec.name
                ));
            }
            let name = exec.name.clone();
            let elsewhere = self.failed_there(&mut exec);
            let planned = skip.get(&name).copied();
            let status = match planned {
                Some(_) if cached.contains(&name) => CheckStatus::Cached,
                Some(reason) => CheckStatus::Skipped(reason),
                None => exec.status,
            };
            let read = prepared.get(&name).filter(|_| {
                matches!(
                    status,
                    CheckStatus::Passed | CheckStatus::Failed | CheckStatus::TimedOut
                )
            });
            // A report file is always the one of a run here.
            let read = read.and_then(|p| match elsewhere {
                true => Some((p, tries.log_only(&exec)?)),
                false => Some((p, tries.of(&exec)?)),
            });
            let Some((p, read)) = read else {
                let mut entry = Ran {
                    status,
                    ..Ran::new(exec)
                };
                if status == CheckStatus::Cached
                    && let Some(counted) = counted_before.remove(&name)
                {
                    entry.tests_run = counted.tests;
                    entry.uncounted = counted.uncounted;
                    entry.unwritten = counted.unwritten;
                }
                ran.push(entry);
                continue;
            };
            let mut read = read;
            left_alone.extend(read.output.unread.take());
            let entry = self.entry(exec, p, read);
            if let Some(h) = history.as_ref().filter(|_| valid) {
                for fp in distinct(&entry.failures) {
                    let _ = h.record(fp, &hashes[&name], &history_commit, false);
                }
            }
            ran.push(entry);
        }

        // Step 6: rerun failing checks, to tell flaky tests from real failures. Once the code has
        // changed, another attempt says nothing about the first one.
        for entry in &mut ran {
            let Some(p) = prepared.get(&entry.name) else {
                continue;
            };
            let attempts = self.selected[&entry.name].rerun_failed;
            // One second try for one check.
            if entry.exec.alone_for.is_some()
                || entry.status != CheckStatus::Failed
                || !valid
                || attempts == 0
                || !names_its_tests(entry.structured, p.def.kind, &entry.failures)
                || entry.failures.is_empty()
                || (!self.opts.fresh
                    && known_to_fail(entry, history.as_ref(), &hashes[&entry.name]))
            {
                continue;
            }
            let evidence = Evidence {
                before: &before,
                hash: &hashes[&entry.name],
                commit: &history_commit,
                history: history.as_ref(),
                known_writes: &known_writes,
            };
            changes.merge(Box::pin(self.rerun(entry, p, attempts, &evidence)).await);
        }
        for entry in ran.iter_mut().filter(|_| valid) {
            let Some(p) = prepared.get(&entry.name) else {
                continue;
            };
            let evidence = Evidence {
                before: &before,
                hash: &hashes[&entry.name],
                commit: &history_commit,
                history: history.as_ref(),
                known_writes: &known_writes,
            };
            changes.merge(Box::pin(self.excuse(entry, p, &evidence, &mut notes)).await);
        }
        ran.extend(from_hosts.ran);
        ran.sort_by_key(|r| self.selected.get_index_of(&r.name));
        for entry in &ran {
            if entry.clean_pass
                && !retried(entry.resources.as_ref())
                && entry.exec.alone_for.is_none()
                && !self.opts.proves()
                && let Some(hash) = hashes.get(&entry.name)
                && let Some(now) = &after
                && self
                    .hash_in(now, &self.selected[&entry.name], &env)
                    .is_ok_and(|h| h == *hash)
            {
                cache.record_pass(&entry.name, hash, &entry.counted());
            }
        }

        // Step 8: classify, and probe the base for failures we know nothing about.
        if let Some(h) = &history {
            self.classify(&mut ran, h, &hashes);
            self.new_if_passed_on_base(&mut ran, &cache, &env);
        }
        if valid && !changes.invalidates() {
            let history = history.as_ref();
            self.compare_with_base(&mut ran, &prepared, history, asked, &mut notes)
                .await;
        }
        // Nothing is spent on a run that is red anyway. What was already broken doesn't make it so.
        let red = |r: &Ran| match r.status {
            CheckStatus::Failed => r.on_base != Some(OnBase::Same),
            CheckStatus::TimedOut | CheckStatus::Skipped(SkipReason::DependencyFailed) => true,
            _ => false,
        };
        let blocked = ran.iter().any(red) || !valid || changes.invalidates();
        let mut judged = self.run_evals(&evals, blocked, &hashes, &env, &cache).await;
        if let Some(h) = &history {
            self.classify(&mut judged, h, &hashes);
        }
        ran.extend(judged);
        ran.sort_by_key(|r| self.selected.get_index_of(&r.name));
        let mut probed: HashMap<String, u32> = HashMap::new();
        if let (Some(h), Some(base)) = (&history, self.label_base.as_deref()) {
            probed = self
                .probe_base(&mut ran, &prepared, h, base, &mut notes)
                .await;
        }
        let looked = settings.guard || self.opts.proves();
        let open_changes = self.open_changes(&before);
        // See `count_of_the_base` for which of the two speaks.
        let saved = self.base_counts(index.as_ref().ok(), &ran, open_changes);
        // A check that passed on a second try is green. What failed the first time is not new: the
        // same files have passed.
        for f in ran
            .iter_mut()
            .filter(|r| r.status == CheckStatus::Passed)
            .flat_map(|r| &mut r.failures)
        {
            if f.novelty == Novelty::New {
                f.novelty = Novelty::Unknown;
            }
        }
        if let Ok(set) = self.whole_reruns.lock()
            && !set.is_empty()
        {
            let names: Vec<&str> = set.iter().map(String::as_str).collect();
            notes.push(format!(
                "re-ran the whole of {} instead of only the failing tests: single tests can only be picked when the check, or its package.json script, is one command of a test tool (vitest, jest, mocha, node --test, pytest, unittest, go test, cargo test), not through `make`, and when their names are safe for the shell that gets them",
                names.join(", ")
            ));
        }

        if let Some(org) = &self.org {
            share_fingerprints(org, &self.head, before.is_clean() && valid, &mut ran);
        }

        // Step 9: guard.
        let dropped_cases = evals::dropped_cases(&ran);
        let compared = Compared::of(&ran, &self.selected, &saved, &probed);
        // `preci remove guard` turns the guard off: no rule is evaluated. A signed result always
        // says what the guard found.
        let (mut guard, guard_note): (Vec<GuardFlag>, Option<String>) = if looked {
            preci_guard::evaluate_with_note(
                self.repo,
                self.base_sha.as_deref(),
                &guard_config(self.approved.as_ref()),
                compared.now(),
                compared.base(),
            )
        } else {
            (Vec::new(), None)
        };
        notes.extend(guard_note);
        if looked {
            let hints = compared.hints(&saved, self.opts.at.is_some());
            for flag in guard
                .iter_mut()
                .filter(|f| f.rule == GuardRule::TestCountDrop)
            {
                flag.message.push_str(&hints);
            }
            guard.extend(dropped_cases);
            if let Some(sha) = self.base_sha.as_deref() {
                let clean = self.opts.at.is_some();
                for (name, rel, message) in uncounted_tests(&ran, &self.selected, &saved, clean) {
                    // Held only when the branch itself is why the count is gone.
                    if self.changed_check(sha, name) || rel.is_some_and(|r| self.committed(sha, r))
                    {
                        guard.push(GuardFlag {
                            rule: GuardRule::TestCountDrop,
                            file: None,
                            line: None,
                            message,
                        });
                    } else {
                        left_alone.push(message);
                    }
                }
            }
        }
        let tests_not_compared = looked
            .then(|| self.not_compared(&ran, &saved, &compared, !open_changes.edited))
            .flatten();
        // Whoever only wants warnings hears of it in `preci explain`.
        let tell = self.opts.trigger.is_none() || self.guard_mode == GuardMode::Block;
        left_alone.extend(
            tests_not_compared
                .clone()
                .filter(|_| tell && !self.opts.proves()),
        );
        // Flags a person approved for exactly these inputs no longer block. They stay in the
        // report (`approved`) as the audit trail.
        // They hold on a clean copy, too, so the hashes are those of the working copy.
        let check_hashes: BTreeMap<String, String> = hashes
            .iter()
            .map(|(name, hash)| {
                let plain = before.input_hash(&self.selected[name], &env);
                (name.clone(), plain.unwrap_or_else(|_| hash.clone()))
            })
            .collect();
        let input_hash = match crate::approvals::run_input_hash(
            self.repo,
            self.base_sha.as_deref(),
            &check_hashes,
        ) {
            _ if self.opts.proves() => None,
            Ok(h) => Some(h),
            Err(e) => {
                notes.push(format!(
                    "approvals are off for this run: {e:#}. Run `preci doctor`"
                ));
                None
            }
        };
        let (guard, approved) = match &input_hash {
            Some(h) => crate::approvals::split(self.paths, h, guard),
            None => (guard, Vec::new()),
        };

        // Reruns and base probes take time too, and the run vouches for the code at its end.
        if let Some(end) = self.look_again(&mut notes) {
            changes.merge(before.changes_to(&end));
        }
        // A signed result needs more than that: these are the files of the commit, by content.
        if let Some(at) = &self.opts.at {
            changes.merge(crate::verify::worktree::changes(
                &at.root, &at.commit, &at.odd,
            )?);
        }
        changes.settle(&known_writes);
        changes.executable = self.only_became_executable(&changes);
        // Only now is it known that no file changed while the base was asked.
        if !changes.invalidates() {
            let old = ran.iter().filter(|r| r.on_base == Some(OnBase::Same));
            old.for_each(|r| progress.old(&r.name));
        }
        let wrote = !changes.invalidates() && !changes.is_empty();
        let tree_after = (wrote && !self.opts.proves())
            .then(|| self.files_id(&mut notes))
            .flatten();

        // Without the guard's answer the run proves nothing: signoff and the Stop hook go by `tree`.
        let blind = guard.iter().any(|f| f.rule == GuardRule::CouldNotLook);

        // Step 10: report, index, prune. First what the tools wrote only to their reports goes to
        // the logs, where `preci log` and the search look.
        // Not for evals: their log has the secrets taken out.
        let evals = |name: &str| self.selected[name].kind == CheckKind::Eval;
        for r in ran
            .iter_mut()
            .filter(|r| r.eval.is_none() && !evals(&r.name))
        {
            if let Err(e) = preci_digest::output::keep(&r.exec.log_path, &mut r.failures) {
                notes.push(format!(
                    "could not add the failures of {} to its log: {e}. To see them, use `{}`",
                    r.name,
                    preci_digest::command::digest(&self.id)
                ));
            }
        }
        let mut own_notes = self.missing_in_the_copy(&ran);
        let left = self.opts.at.as_ref();
        if let Some(left) = left.and_then(|at| at.not_committed.clone()) {
            // A push that passes has nothing to say about what somebody is still working on.
            match self.opts.trigger.is_some() && own_notes.is_empty() {
                true => notes.push(left),
                false => own_notes.insert(0, left),
            }
        }
        let news = match self.opts.proves() {
            false => {
                let shared = crate::resolve::shared_of(self.repo).ok().flatten();
                crate::given::news(self.repo, shared.as_ref(), self.opts.agent)
            }
            true => Vec::new(),
        };
        let checks: Vec<CheckResult> = ran
            .into_iter()
            .map(|r| CheckResult {
                status: r.status,
                duration_ms: if matches!(r.status, CheckStatus::Cached | CheckStatus::Skipped(_)) {
                    0
                } else {
                    r.exec.duration_ms
                },
                exit_code: r.exec.exit_code,
                log_path: r.exec.log_path,
                failures: r.failures,
                tests_run: r.tests_run,
                not_started: r.not_started,
                eval: r.eval,
                quarantined: r.quarantined.keys().cloned().collect(),
                on_base: r.on_base,
                central: self.required_centrally(&r.name),
                quarantine_ends: r.quarantined,
                fixable: false,
                name: r.name,
                ran_on: r.ran_on,
                resources: r.resources,
            })
            .map(|mut c| {
                c.fixable = settings.fix
                    && crate::fix::has_findings(&c)
                    && crate::fix::fixable(&self.repo.root, &self.all_checks[&c.name]);
                c
            })
            .collect();
        let report = RunReport {
            id: RunId(self.id.clone()),
            commit: self.head.clone(),
            base: self.base_display(),
            base_pushed,
            hosted: crate::heavy::hosted_unfinished(self.repo, &checks),
            started_at,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            checks_notes: {
                let mut lines = self.remarks.lines(&checks);
                lines.extend(self.main_notes.iter().cloned());
                lines.extend(shared_reports.iter().map(SharedReport::note));
                if tree.is_none() {
                    lines.insert(0, NO_FILES_ID.to_string());
                }
                lines.extend(left_alone.iter().cloned());
                lines.extend(news.iter().cloned());
                lines
            },
            own_notes: own_notes.clone(),
            tests_not_compared,
            worktree: (!self.opts.proves()).then(|| crate::fix::state::key(&self.home.root)),
            tree: tree.filter(|_| !blind),
            open_changes: Some(open_changes),
            tree_after: tree_after.filter(|_| !blind),
            clean: self.opts.at.is_some(),
            checks,
            guard,
            compliance: self.compliance,
            approved,
            changed_during_run: changes,
            guard_mode: self.guard_mode,
            mode: Some(self.mode),
            config_hash: self.config_hash.clone(),
            on_no_resources: self.on_no_resources,
            off: self.off.clone(),
            shared_missing: self.shared_missing.clone(),
            checks_change: self.checks_change.clone(),
            partial: self.partial,
            checks_chosen: self.chosen,
        };
        for n in crate::output::report_notes(&report) {
            if !notes.contains(&n) {
                notes.push(n);
            }
        }
        notes.extend(self.remarks.ran_anyway(&report.checks));
        // The human view shows `notes`, the agent's shows `checks_notes`.
        notes.extend(left_alone);
        notes.extend(own_notes);
        notes.extend(news);
        let exit_code = report.exit_code();
        save_report(
            self.repo,
            &self.run_dir,
            self.opts.agent,
            &report,
            index,
            input_hash.as_deref(),
            &mut notes,
        );
        Ok(RunOutcome {
            report,
            mode: self.mode,
            notes,
            exit_code,
            host_runs: from_hosts.statements,
        })
    }

    /// How the files that this run started with differ from the commit.
    fn open_changes(&self, before: &Snapshot) -> OpenChanges {
        if self.opts.at.is_some() {
            return OpenChanges::default();
        }
        // What a check wrote itself is no edit when somebody has committed its report, and no new file
        // when nobody ignores it. Also that of a check which `--only` left out.
        let reports: HashSet<PathBuf> = self
            .all_checks
            .values()
            .filter_map(|def| {
                let cwd = prep::cwd_of(&self.repo.root, def);
                Some(prep::report_path(&cwd, def.report.as_ref()?))
            })
            .collect();
        let is_report = |path: &str| {
            let path = self.repo.root.join(path);
            path.exists() && reports.iter().any(|r| r.components().eq(path.components()))
        };
        OpenChanges {
            // Without an answer nobody can say that these are the files of the commit.
            edited: before.is_edited(self.repo, is_report).unwrap_or(true),
            added: before.has_new_files(is_report),
        }
    }

    /// The tests that each test check of this run has in the saved runs of the base commit. All of its
    /// runs have the same `.preci.yml`, so also when this branch changed the command of a check, its
    /// count there is the one that must not drop: a new command can leave tests out, too.
    ///
    /// `now` is what this run started with. When it is itself a run of just the base commit, one with
    /// more files says nothing against it.
    fn base_counts(&self, index: Option<&Index>, ran: &[Ran], now: OpenChanges) -> BaseCounts {
        let mut found = BaseCounts::default();
        let Some((index, base)) = index.zip(self.base_sha.as_deref()) else {
            return found;
        };
        let names: Vec<&str> = ran
            .iter()
            .filter(|r| is_result_of_tests(r, &self.selected))
            .map(|r| r.name.as_str())
            .collect();
        if names.is_empty() {
            return found;
        }
        let is_base = base == self.head && now == OpenChanges::default();
        let files = self.repo.tree_of(base).ok().flatten();
        let _ = index.runs_of_commit(base, self.opts.at.is_some(), |run| {
            if !is_base || Files::of(&run, files.as_deref()) == Files::Committed {
                found.take(&run, files.as_deref(), |name| names.contains(&name));
            }
        });
        found.settle();
        found
    }

    /// Why nobody can tell whether this branch has fewer tests than its base, or for which checks.
    /// `is_commit`: no file of the commit is edited here.
    fn not_compared(
        &self,
        ran: &[Ran],
        saved: &BaseCounts,
        compared: &Compared,
        is_commit: bool,
    ) -> Option<String> {
        let sha = self.base_sha.as_deref()?;
        let has_tests = ran.iter().any(|r| is_result_of_tests(r, &self.selected));
        if !has_tests || (sha == self.head && is_commit) {
            return None;
        }
        let short = &sha[..sha.len().min(7)];
        let clean = self.opts.at.is_some();
        let again = preci_digest::command::again(clean);
        let next = format!("Next time you are on it, run `{again}`");
        let listed = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
            names.join(", ")
        };
        let missing: Vec<&str> = counted_checks(ran, &self.selected)
            .into_iter()
            .filter(|name| !compared.tests.contains_key(*name))
            .collect();
        let what = match compared.tests.is_empty() {
            true => "the number of tests was not compared".to_string(),
            false if missing.is_empty() => return None,
            false => format!("the tests of {} were not compared", listed(&missing)),
        };
        if !saved.seen {
            let why = match (saved.only_edited, clean) {
                (true, _) => format!(
                    "files were edited in each run of the base {short}. Next time you are on it without edits, run `{again}`"
                ),
                (false, true) => format!("the base {short} has no clean run yet. {next}"),
                (false, false) => format!("the base {short} has no run yet. {next}"),
            };
            return Some(format!("{what}: {why}"));
        }
        // Nobody can count the tests of any check, here and there. See `uncounted_tests`.
        if missing.is_empty() {
            return None;
        }
        let (without, rest): (Vec<&str>, Vec<&str>) = missing
            .into_iter()
            .partition(|name| saved.without.contains(*name));
        let (new, not_run): (Vec<&str>, Vec<&str>) = rest
            .into_iter()
            .partition(|name| self.is_new_check(sha, name));
        let mut why = Vec::new();
        if !without.is_empty() {
            why.push(format!(
                "the run of the base {short} has no count for {}",
                listed(&without)
            ));
        }
        if !new.is_empty() {
            why.push(format!("the base {short} has no check {}", listed(&new)));
        }
        if !not_run.is_empty() {
            why.push(format!(
                "no run of the base {short} had {}. {next}",
                listed(&not_run)
            ));
        }
        Some(format!("{what}: {}", why.join("; ")))
    }

    /// What a failed check may have needed that only the person's shell or working copy has. Names of
    /// variables, never values.
    fn missing_in_the_copy(&self, ran: &[Ran]) -> Vec<String> {
        let Some(env) = self.opts.clean_env() else {
            return Vec::new();
        };
        let failed: Vec<&Ran> = ran
            .iter()
            .filter(|r| matches!(r.status, CheckStatus::Failed | CheckStatus::TimedOut))
            .collect();
        let mut lines = Vec::new();
        // An eval has the whole environment.
        for r in failed.iter().filter(|r| r.eval.is_none()) {
            let def = &self.selected[&r.name];
            let set = |name: &String| def.env.contains_key(name);
            let command = command_text(def);
            lines.extend(crate::verify::missed(
                env,
                &r.name,
                &command,
                &r.exec.log_path,
                &set,
            ));
        }
        let lacks = self.opts.at.as_ref().map_or(&[][..], |at| &at.lacks);
        if !failed.is_empty() && !lacks.is_empty() {
            lines.push(format!(
                "the clean copy has no {}, because .preci.yml doesn't say how to install it. Add the command, such as `setup: [npm ci]`, then run `preci run --clean`",
                lacks.join(", ")
            ));
        }
        if !failed.is_empty() && !self.opts.proves() {
            let then = match self.opts.trigger {
                Some(Trigger::Push) => "you push again",
                Some(Trigger::Pr) => "you open the pull request again",
                None => "you run `preci run --clean` again",
            };
            lines.push(format!(
                "this ran on a clean copy of the commit, so commit your fix before {then}"
            ));
        }
        lines
    }

    /// The input hash of `def` for the files of `head`. What passed or failed on a clean copy says
    /// nothing about a run with the person's own variables, and the other way round, so the two never
    /// share a hash.
    fn hash_in(
        &self,
        files: &Snapshot,
        def: &CheckDef,
        env: &BTreeMap<String, String>,
    ) -> Result<String> {
        passes::hash_in(self.made.as_deref(), files, def, env)
    }

    /// `exec` wasn't finished here, but another run of the same commit knows that the check fails.
    /// Then it isn't "not finished", and the push waits for the fix.
    fn failed_there(&self, exec: &mut CheckExecution) -> bool {
        let Some(there) = &self.opts.failed_there else {
            return false;
        };
        if !exec.unfinished() || !there.failed.contains(&exec.name) {
            return false;
        }
        let Some(log) = exec.log_path.file_name() else {
            return false;
        };
        let _ = std::fs::copy(there.run_dir.join(log), &exec.log_path);
        exec.resources = None;
        true
    }

    /// For [`RunOptions::vanished`].
    fn vanished(&self, tries: &Arc<Tries>, prepared: &HashMap<String, Prepared>) -> ReadVanished {
        let tries = Arc::clone(tries);
        let repo = self.repo.clone();
        // Lint and format checks only: a test can miss a file for a reason of its own.
        let cwds: HashMap<String, PathBuf> = prepared
            .iter()
            .filter(|(_, p)| p.def.kind == CheckKind::Lint)
            .map(|(name, p)| (name.clone(), prep::cwd_of(&repo.root, &p.def)))
            .collect();
        Arc::new(move |exec| {
            let cwd = cwds.get(&exec.name)?;
            // A check that names a failed test or a finding stands as it is.
            tries.look(exec);
            let read = tries.of(exec)?;
            if read.found.is_some_and(|f| f.is_ok_and(|f| !f.is_empty()))
                || read.output.failures.iter().any(crate::gone::is_finding)
            {
                return None;
            }
            crate::gone::file(&repo, cwd, &exec.log_path)
        })
    }

    /// The checks that only look at the code. What comes after one in a workflow needs none of its
    /// files, so it runs even if this one fails.
    fn static_checks(&self) -> HashSet<String> {
        let looks = |(_, def): &(&String, &CheckDef)| match def.kind {
            CheckKind::Lint | CheckKind::Typecheck => true,
            _ => known_tool::known(&self.repo.root, def).is_some(),
        };
        let checks = self.selected.iter().filter(looks);
        checks.map(|(name, _)| name.clone()).collect()
    }

    /// Whether the rules of an org or a central repo define `check` and require it.
    fn required_centrally(&self, check: &str) -> bool {
        let central = |rules: &Effective| rules.from_policy.contains(check);
        self.selected[check].required && self.approved.as_ref().is_some_and(central)
    }

    /// Failures nobody asked the base about are new after all when their whole check is known to
    /// have passed with exactly the base's files.
    fn new_if_passed_on_base(
        &self,
        ran: &mut [Ran],
        cache: &PassCache,
        env: &BTreeMap<String, String>,
    ) {
        let unknown = |r: &Ran| r.failures.iter().any(|f| f.novelty == Novelty::Unknown);
        let Some(base) = self.label_base.as_deref() else {
            return;
        };
        // A saved pass of the base can be as old as the ones that `--fresh` doesn't take.
        if self.opts.fresh || !ran.iter().any(unknown) {
            return;
        }
        let Ok(files) = Snapshot::of_commit(self.repo, base) else {
            return;
        };
        self.new_if_passed_with(&files, ran, cache, env);
    }

    /// The same with the files of the base.
    fn new_if_passed_with(
        &self,
        files: &Snapshot,
        ran: &mut [Ran],
        cache: &PassCache,
        env: &BTreeMap<String, String>,
    ) {
        let unknown = |r: &Ran| r.failures.iter().any(|f| f.novelty == Novelty::Unknown);
        let made = self.opts.at.as_ref().zip(self.label_base.as_deref());
        let made = made.map(|(at, base)| at.made_with.id(self.home, base));
        let Ok(made) = made.transpose() else {
            return;
        };
        for r in ran.iter_mut().filter(|r| unknown(r)) {
            let passed = passes::hash_in(made.as_deref(), files, &self.selected[&r.name], env)
                .is_ok_and(|h| cache.hit(&r.name, &h));
            if passed {
                for f in &mut r.failures {
                    if f.novelty == Novelty::Unknown {
                        f.novelty = Novelty::New;
                    }
                }
            }
        }
    }

    /// Whether this branch changed how `.preci.yml` defines the check `name`. When that can't be
    /// told, it did not.
    fn changed_check(&self, base: &str, name: &str) -> bool {
        let defined = |text: String| {
            let config = preci_core::config::parse_config(&text).ok()?;
            Some(config.checks.get(name).cloned())
        };
        let before = self.repo.show(base, ".preci.yml").ok().flatten();
        let now = std::fs::read_to_string(self.repo.root.join(".preci.yml")).ok();
        match (before.and_then(defined), now.and_then(defined)) {
            (Some(Some(before)), Some(now)) => now != Some(before),
            _ => false,
        }
    }

    /// Whether `.preci.yml` has the check `name` here, and not in the commit `base`.
    fn is_new_check(&self, base: &str, name: &str) -> bool {
        let has = |text: String| {
            let config = preci_core::config::parse_config(&text).ok()?;
            Some(config.checks.contains_key(name))
        };
        let before = self.repo.show(base, ".preci.yml").ok().flatten();
        let now = std::fs::read_to_string(self.repo.root.join(".preci.yml")).ok();
        before.and_then(has) == Some(false) && now.and_then(has) == Some(true)
    }

    /// Whether the file at `path`, which git tracks here, is not as the base branch has it.
    fn committed(&self, base: &str, path: &str) -> bool {
        let spec = format!(":(literal){path}");
        let out = self
            .repo
            .command()
            .args(["diff", "--quiet", "--end-of-options", base, "--", &spec])
            .held_output(Input::Nothing);
        out.is_ok_and(|out| out.status.code() == Some(1))
    }

    /// See [`Repo::files_id`]. `None`, with a note, when git cannot say.
    fn files_id(&self, notes: &mut Vec<String>) -> Option<String> {
        self.repo
            .files_id()
            .map_err(|e| {
                notes.push(format!("{NO_FILES_ID} ({e})"));
            })
            .ok()
    }

    /// The working tree as it is now. `None`, with a note, when git cannot say.
    fn look_again(&self, notes: &mut Vec<String>) -> Option<Snapshot> {
        Snapshot::take(self.repo)
            .map_err(|e| {
                let note = format!(
                    "could not tell whether files changed during the run ({e:#}). Run `git status`"
                );
                if !notes.contains(&note) {
                    notes.push(note);
                }
            })
            .ok()
    }

    /// Those of the changed files that differ from the commit in one thing: they may be run now.
    /// Only the words of the report depend on it, so a git that can't tell is no error.
    fn only_became_executable(&self, changes: &InputChanges) -> Vec<String> {
        let changed: BTreeSet<&String> = changes.of_commit().collect();
        // Windows has no such right.
        if cfg!(windows) || changed.is_empty() {
            return Vec::new();
        }
        // Lines such as ":100644 100755 <id> <id> M\0<name>".
        let differ = |setting: &str| -> Option<BTreeMap<String, String>> {
            let mut args = vec!["--literal-pathspecs", "-c", setting, "diff", "--raw", "-z"];
            args.extend(["--no-ext-diff", "--no-renames", "--ignore-submodules=all"]);
            args.extend([self.head.as_str(), "--"]);
            args.extend(changed.iter().map(|name| name.as_str()));
            let text = String::from_utf8(self.repo.look(&args).ok()?).ok()?;
            let mut parts = text.split('\0');
            let mut found = BTreeMap::new();
            while let (Some(about), Some(name)) = (parts.next(), parts.next()) {
                found.insert(name.to_string(), about.to_string());
            }
            Some(found)
        };
        let (Some(all), Some(content)) =
            (differ("core.fileMode=true"), differ("core.fileMode=false"))
        else {
            return Vec::new();
        };
        all.into_iter()
            .filter(|(name, about)| {
                about.starts_with(":100644 100755 ") && !content.contains_key(name)
            })
            .map(|(name, _)| name)
            .collect()
    }

    /// The files of the commit that changed during the last run of the same checks: the newest run
    /// with this config in which every check that runs now ran too. One that was cached or skipped
    /// then wrote nothing. A run during which `HEAD` moved did not compare files.
    fn known_writes(
        &self,
        index: &Result<Index>,
        running: &HashMap<String, Prepared>,
    ) -> BTreeSet<String> {
        let ran_all = |r: &RunReport| {
            running.keys().all(|name| {
                r.checks.iter().any(|c| {
                    c.name == *name
                        && !c.could_not_start()
                        && c.not_checked().is_none()
                        && matches!(
                            c.status,
                            CheckStatus::Passed | CheckStatus::Failed | CheckStatus::TimedOut
                        )
                })
            })
        };
        let Ok(index) = index else {
            return BTreeSet::new();
        };
        index
            .recent_reports(KEEP_RUNS)
            .unwrap_or_default()
            .iter()
            .find(|r| {
                r.config_hash == self.config_hash
                    && r.clean == self.opts.at.is_some()
                    && r.changed_during_run.head.is_none()
                    && ran_all(r)
            })
            .map(|r| r.changed_during_run.of_commit().cloned().collect())
            .unwrap_or_default()
    }

    /// Run a prepared check once more by itself, in `at`. `def` is its own or one for fewer tests.
    async fn run_once(
        &self,
        name: &str,
        p: &Prepared,
        def: &CheckDef,
        at: &Path,
        run_dir: PathBuf,
        timeout: Option<Duration>,
    ) -> (CheckExecution, Option<Read>) {
        let reader = Reader::new(p, self.known_tool(name), None);
        let readers = HashMap::from([(name.to_string(), reader)]);
        let repo = match at == self.repo.root {
            true => self.repo.clone(),
            false => self.repo.linked_worktree(at.to_path_buf()),
        };
        let tries = Tries::new(repo, &self.repo.root, &run_dir, readers);
        let options = tries.followed(self.run_options());
        let exec = run_single(name, def, at, run_dir, timeout, &options).await;
        tries.ended(&exec);
        let read = tries.of(&exec);
        (exec, read)
    }

    /// `main@a1b9c8d`, as the digest header shows it.
    fn base_display(&self) -> Option<String> {
        let sha = self.label_base.as_deref()?;
        let short = &sha[..sha.len().min(7)];
        let branch = crate::main_branch::known(self.repo).ok()?.branch?;
        Some(format!("{branch}@{short}"))
    }

    /// Whether the base has none of the files that `failures` are in: then they are new, and no run
    /// of the base is needed to say so. Only for files that git tracks here: build output is in no
    /// commit, however old the test in it is.
    fn not_on_base(&self, base: &str, failures: &[&Failure]) -> bool {
        let mut files: Vec<&str> = Vec::new();
        for f in failures {
            match f.file.as_deref() {
                Some(file) if !files.contains(&file) => files.push(file),
                Some(_) => {}
                None => return false,
            }
        }
        !files.is_empty()
            && files.iter().all(|file| {
                self.repo.root.join(file).is_file()
                    && crate::probe::is_tracked(self.repo, file)
                    && matches!(crate::probe::has_file(self.repo, base, file), Ok(false))
            })
    }

    /// `def` limited to the tests in `failures` when the tool allows it. The flag says whether it
    /// was; if not, the whole check will run and that is reported once.
    fn narrowed(
        &self,
        name: &str,
        def: &CheckDef,
        failures: &[Failure],
        tests: &RanTests,
        cwd: &Path,
    ) -> (CheckDef, bool) {
        let dir = CheckDir::new(&self.repo.root, def.cwd.as_deref().map(Path::new));
        let mut failures = failures.to_vec();
        for f in &mut failures {
            // The test's own file. A failure can be in another one.
            let own = f.test_id.as_deref().and_then(|id| tests.file_of(id));
            f.file = own.or(f.file.as_deref()).map(|file| dir.for_tool(file));
        }
        // With `shell: true` a shell reads the parts of `run` as one text.
        let selected = match def.shell {
            true => None,
            false => crate::select::select_tests(&def.run, &failures, cwd),
        };
        match selected {
            Some(argv) => {
                let mut d = def.clone();
                d.run = argv;
                (d, true)
            }
            None => {
                if let Ok(mut set) = self.whole_reruns.lock() {
                    set.insert(name.to_string());
                }
                (def.clone(), false)
            }
        }
    }

    /// Run a failed check again, up to `attempts` times, and record which failures went away.
    /// Returns what changed in the working tree meanwhile; an attempt during which the code
    /// changed proves nothing and is ignored.
    ///
    /// A failure has passed only when that run names its test as one that passed. A run that failed in
    /// another way, or stopped before the test, says nothing about it.
    ///
    /// Once every failure has passed on a retry, a run of the whole check decides. The failed tests
    /// passing by themselves is not enough: the first run may have stopped before the other tests
    /// (`pytest -x`, `jest --bail`), or failed for another reason too, such as a coverage limit.
    async fn rerun(
        &self,
        entry: &mut Ran,
        p: &Prepared,
        attempts: u32,
        evidence: &Evidence<'_>,
    ) -> InputChanges {
        let mut changes = InputChanges::default();
        let root = self.repo.root.as_path();
        let cwd = prep::cwd_of(root, &p.def);
        let mut remaining: HashSet<String> = entry
            .failures
            .iter()
            .map(|f| f.fingerprint.clone())
            .collect();
        // What the history has as failed in this run. "Failed three times" counts runs, not
        // tries, so no fingerprint goes in twice.
        let recorded = remaining.clone();
        let mut whole = None;
        let mut pick = true;
        let mut left = attempts;
        // A selection that missed a test is followed by the whole check, and doesn't count.
        for attempt in 1.. {
            if left == 0 {
                break;
            }
            let dir = self.run_dir.join(format!("rerun-{attempt}"));
            let failing: Vec<Failure> = entry
                .failures
                .iter()
                .filter(|f| remaining.contains(&f.fingerprint))
                .cloned()
                .collect();
            let (def, narrowed) = if pick {
                self.narrowed(&entry.name, &p.def, &failing, &entry.tests, &cwd)
            } else {
                (p.def.clone(), false)
            };
            let (exec, read) = self.run_once(&entry.name, p, &def, root, dir, None).await;
            let Some(read) = read.filter(|_| !exec.unfinished()) else {
                // The failure from before stands.
                return changes;
            };
            let parsed = &read.output;
            let Ok(now) = Snapshot::take(self.repo) else {
                break;
            };
            changes.merge(evidence.before.changes_to(&now));
            changes.settle(evidence.known_writes);
            if changes.invalidates() {
                break;
            }
            let found = Retry::of(&failing, &entry.tests, parsed);
            if narrowed && !found.ran_all {
                pick = false;
                continue;
            }
            if parsed.stale.is_some() {
                // Nor does a try whose report was not read.
                break;
            }
            left -= 1;
            if let Some(h) = evidence.history {
                for fp in &found.passed {
                    let _ = h.record(fp, evidence.hash, evidence.commit, true);
                }
            }
            remaining.retain(|fp| !found.passed.contains(fp));
            entry.passed_again.extend(found.passed);
            // The check's own command has passed, whether or not it says which tests ran.
            let done = !narrowed && exec.status == CheckStatus::Passed;
            if remaining.is_empty() || done {
                remaining.clear();
                if !narrowed {
                    whole = Some((exec, read));
                }
                break;
            }
        }
        if !remaining.is_empty() {
            return changes;
        }
        if whole.is_none() {
            let dir = self.run_dir.join("rerun-whole");
            let (exec, read) = self.run_once(&entry.name, p, &p.def, root, dir, None).await;
            let Some(read) = read.filter(|_| !exec.unfinished()) else {
                return changes;
            };
            let Ok(now) = Snapshot::take(self.repo) else {
                return changes;
            };
            changes.merge(evidence.before.changes_to(&now));
            changes.settle(evidence.known_writes);
            if changes.invalidates() {
                return changes;
            }
            if read.output.stale.is_some() {
                return changes;
            }
            if let Some(h) = evidence.history {
                for fp in distinct(&read.output.failures) {
                    if !recorded.contains(fp) {
                        let _ = h.record(fp, evidence.hash, evidence.commit, false);
                    }
                }
            }
            whole = Some((exec, read));
        }
        if let Some((exec, read)) = whole {
            entry.take_whole_rerun(exec, read);
        }
        changes
    }

    /// Re-run checks with unexplained failures at the base commit, in a temporary worktree, and
    /// record how each fingerprint fared there. Returns the number of tests of each check that ran
    /// there as a whole.
    async fn probe_base(
        &self,
        ran: &mut [Ran],
        prepared: &HashMap<String, Prepared>,
        history: &History,
        base: &str,
        notes: &mut Vec<String>,
    ) -> HashMap<String, u32> {
        let known_as = self.in_history(base);
        // Failures that the base has never been asked about.
        let mut candidates: Vec<(String, String)> = Vec::new(); // (check, fingerprint)
        for r in ran.iter() {
            let kind = self.selected[&r.name].kind;
            // A build host's checks have nothing prepared here.
            if kind != CheckKind::Test
                || !prepared.contains_key(&r.name)
                || !names_its_tests(r.structured, kind, &r.failures)
            {
                continue;
            }
            for f in &r.failures {
                if f.novelty == Novelty::Unknown
                    && !history
                        .has_result_at(&f.fingerprint, &known_as)
                        .unwrap_or(true)
                {
                    candidates.push((r.name.clone(), f.fingerprint.clone()));
                }
            }
        }
        if candidates.is_empty() || candidates.len() > PROBE_MAX_FAILURES || self.time_is_over() {
            return HashMap::new();
        }

        let all_new = ran.iter().all(|r| {
            let of = candidates.iter().filter(|(name, _)| *name == r.name);
            let of: HashSet<&str> = of.map(|(_, fp)| fp.as_str()).collect();
            let open = r
                .failures
                .iter()
                .filter(|f| of.contains(f.fingerprint.as_str()));
            let open: Vec<&Failure> = open.collect();
            open.is_empty() || self.not_on_base(base, &open)
        });
        if all_new {
            let found: HashSet<&str> = candidates.iter().map(|(_, fp)| fp.as_str()).collect();
            for f in ran.iter_mut().flat_map(|r| &mut r.failures) {
                if found.contains(f.fingerprint.as_str()) {
                    f.novelty = Novelty::New;
                }
            }
            return HashMap::new();
        }

        let base_files = crate::verify::worktree::folder_of(self.repo).and_then(|home| {
            crate::probe::sweep_stale(self.repo, &home, Duration::from_secs(60 * 60));
            BaseWorktree::create(self.repo, &home, &format!("base-{}", self.id), base)
        });
        let worktree = match base_files {
            Ok(w) => w,
            Err(e) => {
                notes.push(format!("base probe skipped: {e:#}"));
                return HashMap::new();
            }
        };
        let deadline = Instant::now() + PROBE_BUDGET;
        let mut on_base: HashMap<String, Retry> = HashMap::new();
        let mut counts: HashMap<String, u32> = HashMap::new();
        let names: Vec<String> = {
            let mut seen = HashSet::new();
            candidates
                .iter()
                .filter(|(n, _)| seen.insert(n.clone()))
                .map(|(n, _)| n.clone())
                .collect()
        };
        let probe_root = worktree.root();
        for name in &names {
            let p = &prepared[name];
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let cwd = prep::cwd_of(probe_root, &p.def);
            let wanted: Vec<Failure> = ran
                .iter()
                .filter(|r| &r.name == name)
                .flat_map(|r| r.failures.iter())
                .filter(|f| {
                    candidates
                        .iter()
                        .any(|(c, fp)| c == name && *fp == f.fingerprint)
                })
                .cloned()
                .collect();
            let tests = ran.iter().find(|r| &r.name == name).map(|r| &r.tests);
            let Some(tests) = tests else { continue };
            let (mut def, mut narrowed) = self.narrowed(name, &p.def, &wanted, tests, &cwd);
            let safe = preci_runner::safe_name(name);
            let mut dir = self.run_dir.join("base").join(&safe);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let limit = p.def.timeout.map_or(remaining, |t| t.min(remaining));
                let (exec, read) = self
                    .run_once(name, p, &def, probe_root, dir.clone(), Some(limit))
                    .await;
                let Some(parsed) = read.map(|read| read.output) else {
                    break;
                };
                let found = Retry::of(&wanted, tests, &parsed);
                if narrowed && !found.ran_all {
                    // The selection missed a test, so the whole check has to say it.
                    (def, narrowed) = (p.def.clone(), false);
                    dir = self.run_dir.join("base-whole").join(&safe);
                    continue;
                }
                // A base that cannot even run the check tells us nothing.
                let ended = !exec.unfinished() && exec.status == CheckStatus::Passed
                    || (exec.status == CheckStatus::Failed
                        && names_its_tests(parsed.structured, p.def.kind, &parsed.failures)
                        && !parsed.failures.is_empty());
                if ended && !narrowed {
                    // Only a whole-check run counts the base's tests.
                    counts.extend(parsed.tests_run.map(|n| (name.clone(), n)));
                }
                on_base.insert(name.clone(), found);
                break;
            }
        }
        drop(worktree);

        for (check, fp) in &candidates {
            // A test that didn't run there, or failed in another way, gets no label.
            let passed = match on_base.get(check) {
                Some(found) if found.failed.contains(fp) => false,
                Some(found) if found.passed.contains(fp) => true,
                _ => continue,
            };
            let _ = history.record(fp, &format!("base:{known_as}"), &known_as, passed);
            for r in ran.iter_mut().filter(|r| &r.name == check) {
                for f in r.failures.iter_mut().filter(|f| &f.fingerprint == fp) {
                    f.novelty = if passed {
                        Novelty::New
                    } else {
                        Novelty::BaseFailing
                    };
                }
            }
        }

        counts
    }
}

/// Whether this very code has failed in the same way often enough that one more try says nothing:
/// two runs, and the second try of one of them. A pass in between shows up as one of the outcomes.
fn known_to_fail(entry: &Ran, history: Option<&History>, hash: &str) -> bool {
    const ENOUGH: u32 = 3;
    let Some(h) = history else {
        return false;
    };
    entry.failures.iter().all(|f| {
        h.at_input(&f.fingerprint, hash)
            .is_ok_and(|s| s.passes == 0 && s.failures >= ENOUGH)
    })
}

/// Write the run down. The verdict is known by now and must reach the caller whatever happens
/// here, so a file that cannot be written only becomes a note.
pub(crate) fn save_report(
    repo: &Repo,
    run_dir: &Path,
    agent: bool,
    report: &RunReport,
    index: Result<Index>,
    input_hash: Option<&str>,
    notes: &mut Vec<String>,
) {
    let exit_code = report.exit_code();
    if let Err(e) = serde_json::to_vec_pretty(report)
        .map_err(anyhow::Error::from)
        .and_then(|json| write_file(&run_dir.join("report.json"), &json))
    {
        notes.push(not_saved(&e));
    }
    let meta = serde_json::json!({
        "mode": report.mode,
        "guard": report.guard_mode,
        "exit_code": exit_code,
        "input_hash": input_hash,
        "notes": notes,
        "agent": agent,
    });
    if let Err(e) = write_file(&run_dir.join("meta.json"), format!("{meta:#}").as_bytes()) {
        notes.push(not_saved(&e));
    }
    crate::cmd::stats::record_run(run_dir, report);
    if let Err(e) = index.and_then(|ix| {
        ix.ingest(report, false)?;
        ix.prune_except(KEEP_RUNS, KEEP_BYTES, |runs, kept| {
            runs_with_the_tests_of_a_base(runs, kept, |commit| repo.tree_of(commit).ok()?)
        })
    }) {
        notes.push(format!(
            "could not update the log index ({e:#}); run `preci doctor`"
        ));
    }
    // Last, so a waiting `preci wait` only wakes up once everything above is on disk.
    if let Err(e) = write_done(run_dir, exit_code) {
        notes.push(not_saved(&e));
    }
}

/// `git@github-work:acme/web` says nothing about where the repo is. The policy that applies is the
/// one for github.com then, see `resolve::without_alias`.
pub(crate) fn alias_note(repo: &Repo) -> Option<String> {
    let branch = repo.default_branch().ok().flatten()?;
    let (remote, _) = branch.split_once('/')?;
    let name = RepoName::of_remote(repo, remote)?;
    (!name.host().contains('.')).then(|| {
        format!(
            "the remote `{remote}` uses the SSH alias `{}`, which preci takes for github.com, so the org policy for {} applies. If the repo is on another forge, change it with `git remote set-url {remote} <address>`",
            name.host(),
            name.slug()
        )
    })
}

/// The guard's own protected files and the ones that the org or the shared checks add.
pub(crate) fn guard_config(approved: Option<&Effective>) -> preci_guard::GuardConfig {
    let mut config = preci_guard::GuardConfig::default();
    for glob in approved.into_iter().flat_map(|a| &a.protected) {
        if !config.protected.contains(glob) {
            config.protected.push(glob.clone());
        }
    }
    config
}

/// Label failures that the org knows to be flaky, and pass on what failed here. A label never
/// turns a failing check into a passing one. Results are sent only for a commit as it is.
fn share_fingerprints(org: &OrgContext, head: &str, exact: bool, ran: &mut [Ran]) {
    use preci_client::fingerprints::{Seen, known_flaky, queue};
    let failures = || ran.iter().flat_map(|r| &r.failures);
    let all: Vec<String> = failures().map(|f| f.fingerprint.clone()).collect();
    if all.is_empty() {
        return;
    }
    if exact {
        let seen = |r: &Ran, passed: bool| -> Vec<Seen> {
            r.failures
                .iter()
                // An excused failure never passed. It would make the test look flaky.
                .filter(|f| {
                    let excused = |t| r.quarantined.contains_key(t);
                    !passed
                        || (r.passed_again.contains(&f.fingerprint)
                            && !f.test_id.as_ref().is_some_and(excused))
                })
                .map(|f| Seen {
                    fingerprint: f.fingerprint.clone(),
                    commit: head.to_string(),
                    passed,
                })
                .collect()
        };
        // In a check that passed on a retry, a test that has passed by name both failed and passed
        // at this commit.
        let seen: Vec<Seen> = ran
            .iter()
            .flat_map(|r| {
                let mut all = seen(r, false);
                if r.status == CheckStatus::Passed {
                    all.extend(seen(r, true));
                }
                all
            })
            .collect();
        queue(&org.server, &org.repo, &seen);
    }
    // After `queue`, so that this call also sends what this run saw.
    let flaky = known_flaky(&org.server, &org.repo, &all);
    for f in ran.iter_mut().flat_map(|r| &mut r.failures) {
        // A failure this computer has explained keeps its own label.
        if f.novelty == Novelty::Unknown && flaky.contains(&f.fingerprint) {
            f.novelty = Novelty::Flaky;
        }
    }
}

/// Before a try of a check: make the folders that reports go to, inside the repo and outside git's.
/// A report that preci named is removed. One that a config names is only looked at, and what is
/// there comes back. A working folder that does not exist is left missing: the check then cannot
/// start, which is how a wrong `cwd` gets reported.
fn make_room(
    repo: &Repo,
    def: &CheckDef,
    report: Option<&ReportSpec>,
    named: bool,
) -> Option<prep::Before> {
    let base = def.cwd.as_deref();
    let there = prep::cwd_of(&repo.root, def).is_dir();
    let make = |dir: &Path| {
        if there && let Ok(dir) = inside::readable(repo, base, dir) {
            let _ = std::fs::create_dir_all(dir);
        }
    };
    // Only for a command that says it writes there: nothing else is put into the repo.
    let writes_there = |arg: &String| arg.replace('\\', "/").contains(".preci/out");
    if def.run.iter().any(writes_there) {
        make(Path::new(".preci/out"));
    }
    let spec = report?;
    if !named {
        if there {
            prep::clear_report(repo, def, spec);
        }
        return None;
    }
    // preci reads go's report from the output, and has nothing to do at its path.
    if prep::writes_stdout_json(spec) {
        return Some(prep::Before::Nothing);
    }
    if let Some(parent) = spec.path.parent() {
        make(parent);
    }
    Some(prep::look(repo, def, spec))
}

/// Run one check on its own, with its dependencies ignored.
async fn run_single(
    name: &str,
    def: &CheckDef,
    root: &Path,
    run_dir: PathBuf,
    timeout: Option<Duration>,
    opts: &RunOptions,
) -> CheckExecution {
    let mut def = def.clone();
    def.depends_on.clear();
    if let Some(t) = timeout {
        def.timeout = Some(t);
    }
    let plan = ExecPlan {
        checks: IndexMap::from([(name.to_string(), def)]),
        repo_root: root.to_path_buf(),
        run_dir,
        skip: HashMap::new(),
    };
    let mut done = execute(&plan, opts, |_| {}).await;
    done.remove(0)
}

/// Two checks that write one report. Nobody can tell whose findings are in it.
struct SharedReport {
    checks: [String; 2],
}

impl SharedReport {
    fn why(&self) -> String {
        let [one, other] = &self.checks;
        format!("`{one}` and `{other}` write the same report")
    }

    fn note(&self) -> String {
        format!(
            "{} at the same time, so preci reads their logs instead. Give each a `report.path` of its own in .preci.yml",
            self.why()
        )
    }
}

#[derive(Clone)]
struct CheckOutput {
    /// A line about a report that could not be read.
    unread: Option<String>,
    /// Why a report that a config names was not read.
    stale: Option<String>,
    /// See [`Ran::unwritten`].
    unwritten: Option<String>,
    failures: Vec<Failure>,
    tests_run: Option<u32>,
    structured: bool,
    /// The tests that the run names, of a run that passed too.
    tests: RanTests,
}

/// What another run says about failures: which of them happened there too, and which of their tests
/// passed. By fingerprint.
struct Retry {
    failed: BTreeSet<String>,
    passed: BTreeSet<String>,
    /// Every test ran, and nothing else failed.
    ran_all: bool,
}

impl Retry {
    /// `first` are the tests of the run that `failures` are from.
    fn of(failures: &[Failure], first: &RanTests, now: &CheckOutput) -> Retry {
        let still = distinct(&now.failures);
        let ids: HashSet<Option<&str>> = failures.iter().map(|f| f.test_id.as_deref()).collect();
        let known = |f: &Failure| f.test_id.is_some() && ids.contains(&f.test_id.as_deref());
        let mut found = Retry {
            failed: BTreeSet::new(),
            passed: BTreeSet::new(),
            ran_all: now.failures.iter().all(known),
        };
        for f in failures {
            let file = f.file.as_deref();
            let seen = f
                .test_id
                .as_deref()
                .map(|id| now.tests.seen(id, file, first));
            if still.contains(f.fingerprint.as_str()) {
                found.failed.insert(f.fingerprint.clone());
            } else if seen == Some(Seen::Passed) {
                found.passed.insert(f.fingerprint.clone());
            } else if seen != Some(Seen::Failed) {
                found.ran_all = false;
            }
        }
        found
    }
}

/// The fingerprints of `failures`. The same failure of three values of one test is one of them.
fn distinct(failures: &[Failure]) -> BTreeSet<&str> {
    failures.iter().map(|f| f.fingerprint.as_str()).collect()
}

/// Whether each failure is a test by name, so that the same one can be found in another run. From a
/// report, or from the text of a tool that names its tests.
fn names_its_tests(structured: bool, kind: CheckKind, failures: &[Failure]) -> bool {
    structured
        || (kind == CheckKind::Test
            && !failures.is_empty()
            && failures.iter().all(|f| f.test_id.is_some()))
}

/// Step 7: structured report first, then the text parser, then the fallback. Fingerprints are
/// filled in here; novelty is decided later. `home` is the checkout that `root` was made from.
fn read_check(
    repo: &Repo,
    home: &Path,
    name: &str,
    def: &CheckDef,
    report: Option<&ReportSpec>,
    before: Option<&prep::Before>,
    exec: &CheckExecution,
) -> CheckOutput {
    let root = repo.root.as_path();
    let cwd = prep::cwd_of(root, def);
    let (mut unread, mut stale, mut unwritten) = (None, None, None);
    // Asked again after the check ran: it can have made a link on the way there.
    let body = report.and_then(|spec| {
        let go = prep::writes_stdout_json(spec);
        match before {
            Some(before) if !go => {
                let named = prep::named_in(name, &spec.path);
                let file = prep::written_by_check(repo, def, spec, before).and_then(|file| {
                    file.map(std::fs::read)
                        .transpose()
                        .map_err(|_| "can't be read")
                });
                match file {
                    Ok(Some(body)) => return Some(body),
                    Ok(None) => {
                        stale = Some(format!(
                            "{named} was not written by the check, so it wasn't read"
                        ));
                        let from = def.cwd.as_deref().map(Path::new);
                        let path = from.map_or_else(|| spec.path.clone(), |c| c.join(&spec.path));
                        unwritten = Some(path.to_string_lossy().replace('\\', "/"));
                    }
                    Err(why) => {
                        let line =
                            format!("{named} {why}, so preci didn't read it and used the output");
                        stale = Some(line.clone());
                        unread = Some(line);
                    }
                }
                None
            }
            _ => {
                // preci's own file. It writes go's from the output, or reads that as it is.
                let own = before.is_none();
                let file = own.then(|| prep::report_file(repo, def, spec)).flatten();
                if let Some(file) = &file
                    && go
                    && cwd.is_dir()
                {
                    let _ = prep::save_stdout_json(&exec.log_path, file);
                }
                match file {
                    Some(file) => std::fs::read(file).ok(),
                    None => go.then_some(()).and_then(|()| {
                        let mut json = Vec::new();
                        prep::stdout_json(&exec.log_path, &mut json).ok()?;
                        Some(json)
                    }),
                }
            }
        }
    });
    let input = ParseInput {
        check: name,
        kind: def.kind,
        report: report
            .zip(body.as_deref())
            .map(|(spec, bytes)| (&spec.format, bytes)),
        parser: def.parser.as_ref(),
        log: &exec.log_path,
    };
    let mut parsed = parse_in(&input, Some(&cwd));
    let failed = matches!(exec.status, CheckStatus::Failed | CheckStatus::TimedOut);
    if !failed {
        // A passing check has no failures to show, whatever its report says.
        parsed.failures.clear();
    } else if parsed.failures.is_empty() {
        parsed.failures = fallback_failures(name, def.kind, &exec.log_path);
        parsed.structured = false;
    }
    let dir = CheckDir::new(root, def.cwd.as_deref().map(Path::new));
    for f in &mut parsed.failures {
        let found = f.file.take().map(|file| dir.locate(&file, home));
        f.file = found.as_ref().map(|l| l.stable.clone());
        f.fingerprint = fingerprint(f);
        f.file = found.map(|l| l.shown);
    }
    // As those of the failures, and the same in every checkout.
    parsed.tests.name_files(|file| dir.locate(file, home).shown);
    CheckOutput {
        unread,
        stale,
        unwritten,
        failures: parsed.failures,
        tests_run: parsed.tests_run,
        structured: parsed.structured,
        tests: parsed.tests,
    }
}

/// Whether `r` says something about tests: it ran now, or it is a pass from before for the same files.
fn is_result_of_tests(r: &Ran, selected: &IndexMap<String, CheckDef>) -> bool {
    selected[&r.name].kind == CheckKind::Test
        && matches!(
            r.status,
            CheckStatus::Passed | CheckStatus::Cached | CheckStatus::Failed
        )
}

/// Names of the test checks whose tests are counted. One that nobody can count takes nothing away
/// from the others. When the base had a count for it, [`uncounted_tests`] says so.
fn counted_checks<'a>(ran: &'a [Ran], selected: &IndexMap<String, CheckDef>) -> Vec<&'a str> {
    ran.iter()
        .filter(|r| is_result_of_tests(r, selected) && r.tests_run.is_some())
        .map(|r| r.name.as_str())
        .collect()
}

/// What a saved run of a commit had of its files when it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Files {
    /// Those of the commit, though a sparse checkout or a missing submodule can leave some out.
    Committed,
    /// Others as well. They can add tests, and also take some away.
    More,
    /// An older preci didn't say whether a file was edited or only new. Its count is better than none.
    Unsure,
    Edited,
}

impl Files {
    /// `tree`: that of the commit.
    fn of(run: &RunReport, tree: Option<&str>) -> Files {
        match run.open_changes {
            Some(open) if open.edited => Files::Edited,
            Some(open) if open.added => Files::More,
            Some(_) => Files::Committed,
            None if tree.is_some() && run.tree.as_deref() == tree => Files::Committed,
            None => Files::Unsure,
        }
    }
}

/// The number of tests of one check in one run of the base.
#[derive(Debug)]
struct Count {
    tests: u32,
    run: String,
    /// Two runs with the same one had the same commands.
    config: String,
    files: Files,
    passed: bool,
    /// A later run had fewer.
    later_fewer: bool,
    /// There was a run without new files, too, and it failed.
    failed_without: bool,
}

impl Count {
    /// Whose number is taken first. `passed`: a run of just the committed files passed. When all of
    /// them failed, each may have stopped before its last test, so they are no reason to leave out a
    /// run with more files.
    fn trust(&self, passed: bool) -> u8 {
        match self.files {
            Files::Committed if passed => 2,
            Files::Committed | Files::More => 1,
            Files::Unsure | Files::Edited => 0,
        }
    }

    /// The one of `counts`, newest first, that speaks for the commit: the highest of those that can be
    /// trusted most. A run can leave tests out for a reason that no report has. Too many tests mostly
    /// come with a new file.
    fn best(mut counts: Vec<Count>) -> Option<Count> {
        let committed = counts.iter().find(|c| c.files == Files::Committed);
        let config = committed.or(counts.first())?.config.clone();
        counts.retain(|c| c.config == config);
        let committed = || counts.iter().filter(|c| c.files == Files::Committed);
        let passed = committed().any(|c| c.passed);
        let failed_without = !passed && committed().next().is_some();
        // The first of equal ones is the newest.
        let mut best: Option<usize> = None;
        for (at, count) in counts.iter().enumerate() {
            let rank = |c: &Count| (c.trust(passed), c.tests);
            if best.is_none_or(|b| rank(count) > rank(&counts[b])) {
                best = Some(at);
            }
        }
        let best = best?;
        let later_fewer = counts[..best].iter().any(|c| c.tests < counts[best].tests);
        let mut best = counts.swap_remove(best);
        best.later_fewer = later_fewer;
        best.failed_without = failed_without;
        Some(best)
    }
}

/// The runs that pruning leaves, besides the newest ones: of each commit that one of the `kept` first
/// of `runs` was compared with, or was a run of without a base, those that [`BaseCounts`] goes by.
/// `tree_of`: the tree of a commit. It is asked only about one with a report that doesn't say what was
/// edited.
fn runs_with_the_tests_of_a_base(
    runs: &[RunReport],
    kept: usize,
    tree_of: impl Fn(&str) -> Option<String>,
) -> HashSet<String> {
    let kept = &runs[..kept.min(runs.len())];
    let is_base = |commit: &str| {
        kept.iter().any(|run| match &run.base {
            // As `Ctx::base_display` writes it.
            Some(base) => {
                let short = base.rsplit_once('@').map(|(_, short)| short);
                short.is_some_and(|short| !short.is_empty() && commit.starts_with(short))
            }
            None => run.commit == commit,
        })
    };
    let mut of: HashMap<(&str, bool), BaseCounts> = HashMap::new();
    // Nothing is compared with a hosted run.
    let own = runs.iter().filter(|run| !run.id.0.starts_with("gh_"));
    let mut trees: HashMap<&str, Option<String>> = HashMap::new();
    for run in own.filter(|run| is_base(&run.commit)) {
        let tree = match run.open_changes {
            Some(_) => None,
            None => {
                let tree = trees.entry(&run.commit);
                tree.or_insert_with(|| tree_of(&run.commit)).as_deref()
            }
        };
        let counts = of.entry((&run.commit, run.clean)).or_default();
        counts.take(run, tree, |_| true);
    }
    of.into_values()
        .flat_map(|mut counts| {
            counts.settle();
            counts.tests.into_values().map(|count| count.run)
        })
        .collect()
}

/// What the saved runs of the base commit say about the tests of the checks. See [`Ctx::base_counts`].
#[derive(Debug, Default)]
struct BaseCounts {
    /// All that was said, newest first, until [`BaseCounts::settle`].
    heard: HashMap<String, Vec<Count>>,
    /// See [`Count::best`].
    tests: HashMap<String, Count>,
    /// The checks that ran there, and nobody could count their tests.
    without: HashSet<String>,
    /// There is a run that counts.
    seen: bool,
    /// There is one that doesn't, because a file of the commit was edited.
    only_edited: bool,
}

impl BaseCounts {
    /// Take what `run` says about the `wanted` checks. The newest run first. `tree`: that of its commit.
    fn take(&mut self, run: &RunReport, tree: Option<&str>, wanted: impl Fn(&str) -> bool) {
        if run.changed_during_run.invalidates() {
            return;
        }
        let files = Files::of(run, tree);
        if files == Files::Edited {
            self.only_edited = true;
            return;
        }
        self.seen = true;
        for check in run.checks.iter().filter(|c| wanted(&c.name)) {
            match check.tests_run {
                Some(tests) => {
                    let count = Count {
                        tests,
                        run: run.id.0.clone(),
                        config: run.config_hash.clone(),
                        files,
                        passed: matches!(check.status, CheckStatus::Passed | CheckStatus::Cached),
                        later_fewer: false,
                        failed_without: false,
                    };
                    let heard = self.heard.entry(check.name.clone()).or_default();
                    heard.push(count);
                }
                None if matches!(
                    check.status,
                    CheckStatus::Passed | CheckStatus::Cached | CheckStatus::Failed
                ) =>
                {
                    self.without.insert(check.name.clone());
                }
                None => {}
            }
        }
    }

    fn settle(&mut self) {
        let heard = std::mem::take(&mut self.heard).into_iter();
        self.tests = heard
            .filter_map(|(name, counts)| Some((name, Count::best(counts)?)))
            .collect();
    }
}

/// The highest number of the saved runs is better than that of the one probe, which may have failed
/// early. But the probe had the files of the commit, and nobody knows that of an [`Files::Unsure`] run.
fn count_of_the_base(saved: Option<&Count>, probed: Option<&u32>) -> Option<u32> {
    let unsure = saved.is_some_and(|count| count.files == Files::Unsure);
    match probed {
        Some(tests) if unsure || saved.is_none() => Some(*tests),
        _ => saved.map(|count| count.tests),
    }
}

/// The checks whose tests are counted here and on the base.
#[derive(Debug, Default)]
struct Compared<'a> {
    /// The tests now and there, and whether the pass of now is one from before.
    tests: std::collections::BTreeMap<&'a str, (u32, u32, bool)>,
}

impl<'a> Compared<'a> {
    fn of(
        ran: &'a [Ran],
        selected: &IndexMap<String, CheckDef>,
        saved: &BaseCounts,
        probed: &HashMap<String, u32>,
    ) -> Self {
        let tests = ran.iter().filter(|r| is_result_of_tests(r, selected));
        let tests = tests.filter_map(|r| {
            let base = count_of_the_base(saved.tests.get(&r.name), probed.get(&r.name))?;
            let cached = r.status == CheckStatus::Cached;
            Some((r.name.as_str(), (r.tests_run?, base, cached)))
        });
        Compared {
            tests: tests.collect(),
        }
    }

    fn now(&self) -> Option<u32> {
        self.tests.values().map(|t| t.0).reduce(|a, b| a + b)
    }

    fn base(&self) -> Option<u32> {
        self.tests.values().map(|t| t.1).reduce(|a, b| a + b)
    }

    /// Which run of the base had more tests, and what to do when nobody took any out: only what helps
    /// in this case. Starts with a `. ` if there is something.
    fn hints(&self, saved: &BaseCounts, clean: bool) -> String {
        let fewer = || self.tests.iter().filter(|(_, (now, base, _))| now < base);
        let again = preci_digest::command::again(clean);
        let mut hints = String::new();
        let cached: Vec<String> = fewer()
            .filter(|(_, (.., cached))| *cached)
            .map(|(name, _)| format!("`{name}`"))
            .collect();
        if !cached.is_empty() {
            hints.push_str(&format!(
                ". {} did not run again: `{again} --fresh` counts the tests anew",
                cached.join(", ")
            ));
        }
        let (mut without, mut anew, mut other_way) = (false, false, false);
        let told = fewer().filter_map(|(name, (_, base, _))| {
            // Another number is that of a probe.
            let count = saved.tests.get(*name).filter(|c| c.tests == *base)?;
            Some((name, count))
        });
        for (name, count) in told {
            let (run, tests) = (&count.run, count.tests);
            hints.push_str(&format!(
                ". The run {run} of the base had {tests} in `{name}`"
            ));
            hints.push_str(match count.files {
                Files::Committed if count.later_fewer => ", a later one fewer",
                Files::Committed => "",
                Files::More => ", with files that are not committed",
                Files::Unsure | Files::Edited => {
                    ", and preci can't tell whether files were edited there"
                }
            });
            match count.files {
                Files::More if !count.failed_without => without = true,
                Files::Unsure | Files::Edited => anew = true,
                _ => other_way = true,
            }
        }
        if anew {
            hints.push_str(&format!(". `{again}` there counts them anew"));
        }
        if without {
            hints.push_str(&format!(
                ". If those files added tests, run `{again}` there without them"
            ));
        }
        if other_way {
            hints.push_str(&format!(
                ". If no test is lost, a person can approve it until the next change. For good: a new commit on the base branch, `{again}` there, then merge it"
            ));
        }
        hints
    }
}

/// The test checks that passed without a count, though the base branch had one for them: each with
/// the report that it did not write, and what to say.
fn uncounted_tests<'a>(
    ran: &'a [Ran],
    selected: &IndexMap<String, CheckDef>,
    base: &BaseCounts,
    clean: bool,
) -> Vec<(&'a str, Option<&'a str>, String)> {
    ran.iter()
        .filter(|r| {
            is_result_of_tests(r, selected)
                && r.status != CheckStatus::Failed
                && r.tests_run.is_none()
        })
        .filter_map(|r| {
            let before = base.tests.get(&r.name)?.tests;
            let why = r.uncounted.as_deref();
            let why = why.unwrap_or("no test count was found in its report or output");
            let said = format!(
                "the tests of `{}` weren't counted, and the base had {before}: {why}{}",
                r.name,
                match r.status {
                    CheckStatus::Cached => format!(
                        ". It did not run again: `{} --fresh` does that",
                        preci_digest::command::again(clean)
                    ),
                    _ => String::new(),
                }
            );
            (before > 0).then_some((r.name.as_str(), r.unwritten.as_deref(), said))
        })
        .collect()
}

pub(crate) fn current_os() -> Os {
    if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::Macos
    } else {
        Os::Linux
    }
}

/// `r_` and 8 lowercase hex digits, from the clock, the process id and a counter.
pub fn new_run_id() -> String {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seed = format!(
        "{nanos}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let digest = Sha256::digest(seed.as_bytes());
    format!("r_{}", &hex::encode(digest)[..8])
}

pub(crate) fn now_rfc3339() -> String {
    use time::format_description::well_known::Rfc3339;
    let now = time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    now.format(&Rfc3339).unwrap_or_default()
}

/// Keep `.preci/` (reports we ask tools to write) out of `git status`, and so out of input
/// hashes and the guard, without touching any tracked file: use the repo's local exclude file.
pub(crate) fn exclude_scratch_dir(repo: &Repo) {
    let file = repo.common_dir.join("info").join("exclude");
    // In bytes, because git takes any. The lines there are the user's, so preci only adds its own.
    let current = match std::fs::read(&file) {
        Ok(current) => current,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return,
    };
    let mut lines = current.split(|b| *b == b'\n');
    if lines.any(|l| l.trim_ascii() == b".preci/") {
        return;
    }
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let line: &[u8] = match current.last() {
        None | Some(b'\n') => b".preci/\n",
        Some(_) => b"\n.preci/\n",
    };
    let file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(file);
    let _ = file.and_then(|mut f| f.write_all(line));
}

/// Create the folder of a run, and mark the run as started.
pub(crate) fn start_run(run_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(run_dir).map_err(hinted(
        format!("could not create {}", run_dir.display()),
        WRITABLE,
    ))?;
    let _ = std::fs::write(run_dir.join("started"), "");
    crate::alive::hold(run_dir);
    Ok(())
}

/// The run is over. Nobody has to know from now on whether this process lives.
fn write_done(run_dir: &Path, code: i32) -> Result<()> {
    write_file(&run_dir.join("done"), code.to_string().as_bytes())?;
    crate::alive::release(run_dir);
    Ok(())
}

fn write_file(dest: &Path, bytes: &[u8]) -> Result<()> {
    preci_core::atomic::write(dest, bytes)
        .map_err(|e| anyhow::anyhow!("could not write {}: {e}", dest.display()))
}

fn not_saved(e: &anyhow::Error) -> String {
    format!(
        "{e:#}. The result of this run stands, but it may be missing from later commands; run `preci doctor`"
    )
}

/// Record that a run died, so `preci wait` stops waiting and says why.
pub fn mark_failed(run_dir: &Path, message: &str) {
    let _ = std::fs::create_dir_all(run_dir);
    let _ = std::fs::write(run_dir.join("error.txt"), message);
    let _ = write_done(run_dir, 1);
}

/// [`mark_failed`] for commands that wait for a person: `preci wait` then exits 2.
pub fn mark_blocked(run_dir: &Path, message: &str) {
    let _ = std::fs::create_dir_all(run_dir);
    let _ = std::fs::write(run_dir.join("error.txt"), message);
    // `preci wait` prints this one as it is. It ends with the command that helps.
    let _ = std::fs::write(run_dir.join("message.txt"), format!("preci: {message}"));
    let _ = write_done(run_dir, 2);
}

/// Record that a run ended with something to tell the user but no failure (no checks, no
/// commits), so `preci wait` prints it and exits 0 like a foreground run.
pub fn mark_info(run_dir: &Path, message: &str) {
    let _ = std::fs::create_dir_all(run_dir);
    let _ = std::fs::write(run_dir.join("message.txt"), message);
    let _ = write_done(run_dir, 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_core::report::Compliance;

    fn check(name: &str, tests: u32) -> CheckResult {
        CheckResult {
            name: name.into(),
            status: CheckStatus::Passed,
            duration_ms: 1,
            exit_code: Some(0),
            log_path: "x.log".into(),
            failures: vec![],
            tests_run: Some(tests),
            not_started: None,
            eval: None,
            quarantined: vec![],
            on_base: None,
            central: false,
            quarantine_ends: Default::default(),
            ran_on: None,
            fixable: false,
            resources: None,
        }
    }

    fn report(checks: Vec<CheckResult>) -> RunReport {
        RunReport {
            id: RunId("r_00000001".into()),
            commit: "c".into(),
            base: None,
            started_at: "2026-01-01T00:00:00Z".into(),
            duration_ms: 1,
            checks,
            guard: vec![],
            compliance: Compliance::Compliant,
            approved: vec![],
            changed_during_run: InputChanges::default(),
            guard_mode: GuardMode::Block,
            mode: None,
            config_hash: String::new(),
            on_no_resources: Default::default(),
            off: vec![],
            shared_missing: None,
            checks_change: None,
            partial: false,
            checks_notes: Vec::new(),
            checks_chosen: Default::default(),
            worktree: None,
            tree: None,
            open_changes: None,
            tree_after: None,
            clean: false,
            own_notes: Vec::new(),
            tests_not_compared: None,
            base_pushed: false,
            hosted: Vec::new(),
        }
    }

    /// A flaky failure has passed on its own, and then the whole check runs once more and ends
    /// with this `shortage`.
    fn after_the_last_run(shortage: Option<preci_core::report::Shortage>) -> Ran {
        let exec = |resources| CheckExecution {
            name: "unit".into(),
            status: CheckStatus::Failed,
            exit_code: Some(1),
            duration_ms: 1,
            log_path: "no-such.log".into(),
            not_started: None,
            resources,
            alone_for: None,
        };
        let flaky = Failure {
            check: "unit".into(),
            kind: preci_core::config::CheckKind::Test,
            test_id: Some("t".into()),
            file: Some("t.py".into()),
            line: None,
            message: "assert 1 == 2".into(),
            detail: None,
            log_lines: None,
            novelty: Novelty::Flaky,
            fingerprint: "f".into(),
        };
        let mut ran = Ran::new(exec(None));
        ran.failures.push(flaky);
        let nothing = CheckOutput {
            unread: None,
            stale: None,
            unwritten: None,
            failures: vec![],
            tests_run: None,
            structured: false,
            tests: RanTests::default(),
        };
        let used = ResourceUse {
            shortage,
            ..Default::default()
        };
        let read = Read {
            output: nothing,
            found: None,
        };
        ran.take_whole_rerun(exec(Some(Box::new(used))), read);
        ran
    }

    #[test]
    fn a_last_run_without_memory_leaves_no_result() {
        let short = preci_core::report::Shortage {
            of: preci_core::report::Resource::Memory,
            proven: true,
            computer: true,
            why: "x".into(),
            running: vec![],
        };
        let ran = after_the_last_run(Some(short));
        let result = CheckResult {
            status: ran.status,
            failures: ran.failures,
            resources: ran.resources,
            ..check("unit", 1)
        };
        assert!(result.not_checked().is_some(), "{result:?}");
    }

    #[test]
    fn a_last_run_that_fails_keeps_what_failed_before() {
        let ran = after_the_last_run(None);
        assert_eq!((ran.status, ran.failures.len()), (CheckStatus::Failed, 1));
    }

    #[test]
    fn each_check_is_counted_in_a_run_that_has_it() {
        let mut found = BaseCounts::default();
        let uncounted = CheckResult {
            tests_run: None,
            ..check("e2e", 0)
        };
        for run in [
            report(vec![check("unit", 100), uncounted]),
            report(vec![
                check("unit", 90),
                check("integration", 112),
                check("lint", 1),
            ]),
        ] {
            found.take(&run, None, |name| name != "lint");
        }
        found.settle();
        let mut tests: Vec<(&str, u32)> =
            found.tests.iter().map(|(n, c)| (&**n, c.tests)).collect();
        tests.sort_unstable();
        assert_eq!(tests, [("integration", 112), ("unit", 100)]);
        assert!(found.without.contains("e2e"));
    }

    #[test]
    fn a_run_with_other_commands_says_nothing_about_the_number_of_tests() {
        let run = |id: &str, config: &str, tests, open| RunReport {
            id: RunId(id.into()),
            config_hash: config.into(),
            open_changes: Some(open),
            ..report(vec![check("unit", tests)])
        };
        let same = OpenChanges::default();
        let more = OpenChanges {
            added: true,
            ..same
        };
        // The newest one can have a `.preci.yml` that nobody committed.
        let runs = [
            run("r_4", "new file", 10, more),
            run("r_3", "now", 80, same),
            run("r_2", "now", 90, same),
            run("r_1", "before", 100, same),
        ];
        let mut found = BaseCounts::default();
        for run in &runs {
            found.take(run, None, |_| true);
        }
        found.settle();
        let count = &found.tests["unit"];
        assert_eq!((count.tests, &*count.run), (90, "r_2"));
        assert!(count.later_fewer);
        assert_eq!(
            runs_with_the_tests_of_a_base(&runs, 1, |_| panic!("they all say it")),
            HashSet::from(["r_2".to_string()])
        );
    }

    #[test]
    fn a_probe_speaks_before_a_run_that_nobody_knows_the_files_of() {
        let count = |files| Count {
            tests: 3,
            run: "r_1".into(),
            config: String::new(),
            files,
            passed: true,
            later_fewer: false,
            failed_without: false,
        };
        let (unsure, more) = (count(Files::Unsure), count(Files::More));
        assert_eq!(count_of_the_base(Some(&unsure), Some(&5)), Some(5));
        assert_eq!(count_of_the_base(Some(&unsure), None), Some(3));
        assert_eq!(count_of_the_base(Some(&more), Some(&5)), Some(3));
        assert_eq!(count_of_the_base(None, Some(&5)), Some(5));
    }

    #[test]
    fn pruning_and_comparing_take_the_same_run_of_an_older_preci() {
        let run = |id: &str, tests, tree: &str| RunReport {
            id: RunId(id.into()),
            tree: Some(tree.into()),
            ..report(vec![check("unit", tests)])
        };
        // Nobody knows what was edited in the later one.
        let runs = [run("r_2", 9, "other"), run("r_1", 5, "of c")];
        let mut found = BaseCounts::default();
        for run in &runs {
            found.take(run, Some("of c"), |_| true);
        }
        found.settle();
        assert_eq!(found.tests["unit"].run, "r_1");
        let spared = runs_with_the_tests_of_a_base(&runs, 1, |commit| Some(format!("of {commit}")));
        assert_eq!(spared, HashSet::from(["r_1".to_string()]));
    }
}
