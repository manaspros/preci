//! Verified runs: the checks on a clean copy of one commit, signed for the org server.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use indexmap::IndexMap;
use preci_attest::dsse::Envelope;
use preci_attest::statement::{
    CONFIG_FORMAT, CheckOutcome, Outcome, Platform, RunPredicate, RunResult,
};
use preci_client::Client;
use preci_core::config::{CheckDef, CheckKind, Where};
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::policy::Stage;
use preci_core::repo_name::RepoName;
use preci_core::report::{
    CheckResult, CheckStatus, Compliance, Failure, GuardFlag, GuardRule, InputChanges, Novelty,
    RunId, RunReport, SkipReason, name_some,
};
use preci_index::Index;
use preci_runner::{CheckExecution, ExecPlan, RunOptions, execute};
use time::OffsetDateTime;

use crate::pipeline::{
    self, PipelineError, PipelineOpts, RunOutcome, VerifiedAt, current_os, new_run_id,
};
use crate::resolve::{Resolved, ask_for_tip, head_of, org_of, resolve, resolve_approved};

pub(crate) mod fork;
pub(crate) mod outbox;
mod platform;
pub(crate) mod worktree;

pub use platform::detect_toolchain;
use worktree::Worktree;

pub struct VerifiedRun {
    pub outcome: RunOutcome,
    pub envelope: Option<Envelope>,
    /// Why there is no envelope.
    pub why_not: Option<String>,
    /// Checks that were left out, see [`provable`]. With any of them the result is no pass.
    pub not_run: Vec<String>,
    /// The server takes nothing for this commit, also not from hosted CI, before the branch is
    /// updated.
    pub outdated: bool,
}

/// What `preci verify` can change about a verified run.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct How {
    /// Run the approved checks, whatever the working copy's `.preci.yml` says.
    pub approved: bool,
    /// Start over with a new worktree.
    pub fresh: bool,
    /// Don't ask the server for anything, and sign nothing.
    pub unsigned: bool,
}

/// Run the checks on a clean checkout of `commit`, which must be `HEAD`, and sign the result.
///
/// Only the choice of checks comes from the working copy: an edited `.preci.yml` runs, labelled
/// `modified`. All checks run: `only` and `trigger` in `opts` are not used.
///
/// # Errors
/// Like [`pipeline::run_pipeline_full`]. A server that can't be reached is no error: see `why_not`.
pub async fn run_verified(repo: &Repo, commit: &str, opts: PipelineOpts) -> Result<VerifiedRun> {
    run_verified_as(repo, commit, opts, How::default()).await
}

pub(crate) async fn run_verified_as(
    repo: &Repo,
    commit: &str,
    mut opts: PipelineOpts,
    how: How,
) -> Result<VerifiedRun> {
    head_is(repo, commit)?;
    opts.approved |= how.approved;
    // A failure isn't the end of the run: the local copy of the default branch is used then.
    let asked = match org_of(repo)? {
        Some(_) if !how.unsigned => Some(ask_for_tip(repo)),
        _ => None,
    };
    let resolved = if how.approved {
        resolve_approved(repo)?
    } else {
        resolve(repo)?
    };
    if let Some(waiting) = crate::trust::gate(repo, &resolved)? {
        return Err(PipelineError::NotApproved(waiting.message()).into());
    }
    if resolved.config.checks.is_empty() {
        if let Some(missing) = resolved.no_policy {
            return Err(missing.into());
        }
        let off = resolved.off_checks();
        if let Some(why) = resolved.shared_missing {
            bail!("{why}. This repo has no checks of its own");
        }
        if off.is_empty() {
            return Err(PipelineError::NoChecks.into());
        }
        let off: Vec<String> = off
            .iter()
            .map(|off| format!("{} ({}: {})", off.name, off.by, off.reason))
            .collect();
        return Err(PipelineError::AllOff(off.join("; ")).into());
    }
    let (can, not_run): (Vec<_>, Vec<_>) = resolved
        .config
        .checks
        .iter()
        .partition(|(_, def)| provable(def));
    let not_run: Vec<String> = not_run.into_iter().map(|(name, _)| name.clone()).collect();
    if can.is_empty() {
        bail!("{}. Run `preci run`", unproven(&not_run));
    }
    opts.only.clear();
    if !not_run.is_empty() {
        opts.only = can.into_iter().map(|(name, _)| name.clone()).collect();
    }
    let run = CleanRun {
        checks: resolved.config.checks.clone(),
        toolchain: detect_toolchain(&repo.root)?,
        fresh: how.fresh,
        signed: !how.unsigned,
        env: None,
        agent: agent(),
        not_run,
    };
    let ask = |resolved: &Resolved| match how.unsigned {
        true => Err("`--no-submit` was given.".to_string()),
        false => ticket(repo, resolved, commit, asked),
    };
    run_on_copy(repo, commit, resolved, opts, run, ask).await
}

fn head_is(repo: &Repo, commit: &str) -> Result<()> {
    let head = head_of(repo)?;
    if head != commit {
        bail!(
            "HEAD moved from {} to {} before the checks started. Run `preci verify` again",
            short(commit),
            short(&head)
        );
    }
    Ok(())
}

/// A job of a build host. [`crate::host`] has checked that this host may do it.
pub(crate) struct ForHost {
    pub client: Arc<Client>,
    pub resolved: Resolved,
    pub repo: RepoName,
    /// Of the job. A host asks for none itself.
    pub nonce: String,
    /// Names of checks in `resolved`. The result is about these and no others.
    pub checks: Vec<String>,
    /// The whole environment of the checks.
    pub env: BTreeMap<OsString, OsString>,
}

/// Run checks of `commit` for someone else, and sign the result as this host.
///
/// `HEAD` of `repo` must be `commit`, and `repo` must have no files checked out: tools are asked
/// for their versions there, and files of the commit could make them run something. Nobody is asked
/// to approve the commands: trust in the host stands for that, see [`crate::host::trust`].
pub(crate) async fn run_for_host(repo: &Repo, commit: &str, job: ForHost) -> Result<VerifiedRun> {
    head_is(repo, commit)?;
    let mut checks = job.resolved.config.checks.clone();
    checks.retain(|name, _| job.checks.contains(name));
    let Some(org) = &job.resolved.org else {
        bail!("a build host runs only checks of an org");
    };
    if let Some(why) = &org.outdated {
        bail!("{why}");
    }
    let ticket = Ticket {
        client: job.client,
        server: org.server.clone(),
        repo: job.repo,
        nonce: job.nonce,
        // The mirror has just fetched the default branch.
        base: match &job.resolved.base {
            Some(base) => base.clone(),
            None => bail!(
                "nothing says where {} left the default branch",
                short(commit)
            ),
        },
    };
    let run = CleanRun {
        checks,
        toolchain: detect_toolchain(&repo.root)?,
        // Another job's commit, perhaps of another person, must leave nothing here.
        fresh: true,
        signed: true,
        env: Some(job.env),
        agent: None,
        not_run: Vec::new(),
    };
    let opts = PipelineOpts {
        only: job.checks,
        agent: true,
        ..PipelineOpts::default()
    };
    run_on_copy(repo, commit, job.resolved, opts, run, |_| Ok(ticket)).await
}

/// How a run on a clean copy differs between a laptop and a build host.
struct CleanRun {
    /// What the result is about.
    checks: IndexMap<String, CheckDef>,
    toolchain: BTreeMap<String, String>,
    fresh: bool,
    /// Whether the result may be signed.
    signed: bool,
    /// `None`: that of this process.
    env: Option<BTreeMap<OsString, OsString>>,
    agent: Option<String>,
    not_run: Vec<String>,
}

async fn run_on_copy(
    repo: &Repo,
    commit: &str,
    mut resolved: Resolved,
    mut opts: PipelineOpts,
    run: CleanRun,
    ask: impl FnOnce(&Resolved) -> Result<Ticket, String>,
) -> Result<VerifiedRun> {
    let checks = run.checks;
    let outdated = resolved
        .org
        .as_ref()
        .is_some_and(|org| org.outdated.is_some());
    opts.trigger = None;
    let run_id = opts.run_id.get_or_insert_with(new_run_id).clone();

    let setup = resolved.config.setup.clone();
    // A `when` of the approved config can excuse a required check. One that was edited in can't.
    let may_skip: BTreeSet<String> = checks
        .iter()
        .filter(|(name, def)| {
            let approved = resolved.approved().map(|a| &a.config.checks);
            approved
                .and_then(|checks| checks.get(*name))
                .is_some_and(|a| a.when == def.when)
        })
        .map(|(name, _)| name.clone())
        .collect();
    let key = worktree::key(repo, commit, &run.toolchain, &setup)?;
    // The policy names the files that the approved commands read, not those of an edited `setup`.
    let approved = resolved.org.as_ref().map(|o| &o.approved.config);
    let named = approved.filter(|a| a.setup == setup);
    let named = named.map_or(&[][..], |a| &a.setup_inputs);
    let inputs = worktree::setup_inputs(repo, commit, &setup, named)?;
    let files = worktree::tree_of(repo.command(), commit)?;
    let mut tree = Worktree::open(repo, commit, key, run.fresh).await?;
    if run.signed {
        tree.only_from_setup(&setup, &files)?;
    }

    // Before the run: the server knows that the run is newer than the nonce.
    let ticket = ask(&resolved);
    if let Ok(ticket) = &ticket {
        // The refs here may be old or moved, and the guard only looks at what comes after the base.
        resolved.base = Some(ticket.base.clone());
    }
    let mut predicate = RunPredicate {
        nonce: String::new(),
        device_id: String::new(),
        base_commit: resolved.base.clone().unwrap_or_default(),
        tree: String::new(),
        config_hash: resolved.hash.clone(),
        config_format: CONFIG_FORMAT,
        bundle_version: resolved.org.as_ref().map_or(0, |o| o.bundle_version),
        compliance: resolved.compliance,
        result: RunResult::Failed,
        checks: Vec::new(),
        guard: Vec::new(),
        platform: Platform {
            os: current_os(),
            arch: std::env::consts::ARCH.to_string(),
            // On a host not in the commit's files, which could make a version manager run something.
            toolchain: match run.env {
                None => detect_toolchain(&tree.dir)?,
                Some(_) => run.toolchain,
            },
        },
        agent: run.agent,
        preci_version: env!("CARGO_PKG_VERSION").to_string(),
        started_at: OffsetDateTime::now_utc().unix_timestamp(),
        finished_at: 0,
        host_runs: Vec::new(),
    };

    let mut failed_setup = None;
    if !setup.is_empty() && tree.needs_setup(&inputs) {
        tree.setup_starts();
        failed_setup = set_up(repo, &tree.dir, &setup, &run_id, run.env.as_ref()).await?;
        if failed_setup.is_some() && !tree.is_new {
            // Perhaps because of the packages that were there already.
            tree.start_over()?;
            failed_setup = set_up(repo, &tree.dir, &setup, &run_id, run.env.as_ref()).await?;
        }
        if failed_setup.is_none() {
            tree.setup_done(inputs, &files)?;
        }
    }
    // `setup` can install tools, so this comes after it.
    let toolchains = match (&failed_setup, &ticket) {
        (None, Ok(_)) => platform::toolchains(&tree.dir, &checks, run.env.as_ref())?,
        _ => Default::default(),
    };
    let (outcome, result) = if let Some(failed) = failed_setup {
        let mut outcome = setup_failed(repo, commit, &resolved, &opts, &run_id, failed);
        if let Err(e) = tree.discard() {
            outcome.notes.push(format!("{e:#}"));
        }
        predicate.tree = worktree::tree_of(repo.command(), commit)?;
        (outcome, Some(RunResult::Failed))
    } else {
        tree.keep();
        opts.at = Some(VerifiedAt {
            root: tree.dir.clone(),
            commit: commit.to_string(),
            odd: tree.odd.clone(),
            env: run.env,
        });
        let outcome = pipeline::run_resolved(repo, resolved, opts).await?;
        predicate.tree = worktree::tree_of(worktree::git(&tree.dir), commit)?;
        let result = result_of(&outcome.report, &checks, &may_skip);
        (outcome, result)
    };
    // Nothing is said about a commit that this computer could not check. Hosted CI does that.
    let short = outcome.report.only_short();
    let unfinished = outcome.report.only_unfinished();

    let signed = match (ticket, result) {
        (Err(why), _) => Err(why),
        (Ok(_), Some(_)) if short && unfinished => {
            Err("the checks were not finished when the push stopped waiting.".to_string())
        }
        (Ok(_), Some(_)) if short => {
            Err("this computer lacked the memory or disk space for it.".to_string())
        }
        (Ok(_), None) => Err("none of the checks can run on this computer.".to_string()),
        (Ok(_), _) if outcome.report.guard.iter().any(could_not_look) => Err(
            "the test guard could not look at the change. Run `preci verify` again.".to_string(),
        ),
        (Ok(ticket), Some(result)) => {
            predicate.nonce = ticket.nonce;
            predicate.result = result;
            predicate.checks = check_outcomes(&outcome.report, &checks);
            // This computer's versions say nothing about a check that ran on a build host.
            let ran_here = |name: &str| {
                let mut found = outcome.report.checks.iter().filter(|c| c.name == name);
                found.all(|c| c.ran_on.is_none())
            };
            for check in &mut predicate.checks {
                let versions = toolchains.get(check.name.as_str());
                check.toolchain = versions.filter(|_| ran_here(&check.name)).cloned();
            }
            predicate.guard = outcome.report.guard.clone();
            predicate.host_runs = outcome.host_runs.clone();
            predicate.finished_at = OffsetDateTime::now_utc().unix_timestamp();
            ticket
                .client
                .sign_run(&ticket.server, &ticket.repo, commit, &predicate)
                .map_err(|e| e.to_string())
        }
    };
    let (envelope, why_not) = match signed {
        Ok(envelope) => (Some(envelope), None),
        Err(why) => (None, Some(why)),
    };
    Ok(VerifiedRun {
        outcome,
        envelope,
        why_not,
        not_run: run.not_run,
        outdated,
    })
}

fn could_not_look(flag: &GuardFlag) -> bool {
    flag.rule == GuardRule::CouldNotLook
}

/// Whether a verified run can prove this check. One that asks for a build host without
/// `where: host`, or has an `eval:` block without `kind: eval`, contradicts itself. It is not
/// started, so it can't pass for something it did not do.
fn provable(def: &CheckDef) -> bool {
    (def.kind == CheckKind::Eval) == def.eval.is_some()
        && (def.host.is_none() || def.r#where == Where::Host)
}

fn unproven(names: &[String]) -> String {
    format!(
        "not run, because preci can't verify a check with `host:` but no `where: host`, or with `eval:` but no `kind: eval`: {}",
        name_some(names)
    )
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(7)]
}

/// What signing needs, from before the run.
struct Ticket {
    client: Arc<Client>,
    server: String,
    repo: RepoName,
    nonce: String,
    /// Where the commit left the default branch of the remote.
    base: String,
}

/// Ask the server for a nonce, or say why this run can't count. The reason ends in a command
/// where one helps.
fn ticket(
    repo: &Repo,
    resolved: &Resolved,
    commit: &str,
    tip: Option<Result<String, String>>,
) -> Result<Ticket, String> {
    let Some(org) = &resolved.org else {
        return Err(match &resolved.no_policy {
            Some(_) => resolved.notes.first().cloned().unwrap_or_default(),
            None => "this repo belongs to no org server.".to_string(),
        });
    };
    if org.stage == Stage::Draft {
        return Err("the org policy is still a draft.".to_string());
    }
    if let Some(why) = &org.outdated {
        return Err(why.clone());
    }
    if resolved.compliance == Compliance::Stale {
        return Err(
            "the org policy on this computer is out of date. Run `preci doctor`.".to_string(),
        );
    }
    let client = Client::for_server(&org.server).map_err(|e| e.to_string())?;
    let tip = tip.unwrap_or_else(|| ask_for_tip(repo))?;
    let base = fork::point(repo, &tip)?;
    let nonce = client.nonce(&org.repo, commit).map_err(|e| e.to_string())?;
    Ok(Ticket {
        client: Arc::new(client),
        server: org.server.clone(),
        repo: org.repo.clone(),
        nonce: nonce.nonce,
        base,
    })
}

/// The coding agent that started this run.
fn agent() -> Option<String> {
    agent_in(&|name| std::env::var(name).ok())
}

/// The name goes into a signed result, so a build server with a variable `AGENT` is not one.
fn agent_in(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let agent = preci_core::agent::detect(env).filter(|_| preci_core::agent::reads_output(env));
    agent.map(|agent| agent.name.to_string())
}

// --- the result ----------------------------------------------------------------------------------

/// Whether a check was left out because it can't run on this computer. Hosted CI proves it then.
fn runs_elsewhere(status: CheckStatus) -> bool {
    matches!(
        status,
        CheckStatus::Skipped(SkipReason::RemoteOnly | SkipReason::OsMismatch)
    )
}

/// What to sign. `None` when no check ran: there is nothing to say then.
///
/// `PASSED` means that nothing failed, timed out or could not start, that the files are still
/// those of the commit, and that every required check either passed or can't run on this computer.
/// A false condition is as good: the server asks it again. `may_skip` has the checks whose `when` is
/// the approved one.
fn result_of(
    report: &RunReport,
    checks: &IndexMap<String, CheckDef>,
    may_skip: &BTreeSet<String>,
) -> Option<RunResult> {
    let ran = |s: CheckStatus| {
        matches!(
            s,
            CheckStatus::Passed
                | CheckStatus::Failed
                | CheckStatus::TimedOut
                | CheckStatus::Skipped(SkipReason::Condition)
        )
    };
    if !report.checks.iter().any(|c| ran(c.status)) {
        return None;
    }
    let status = |name: &str| {
        let found = report.checks.iter().find(|c| c.name == name)?;
        Some(found.status)
    };
    let proven = checks.iter().all(|(name, def)| match status(name) {
        Some(CheckStatus::Passed) => true,
        Some(CheckStatus::Failed | CheckStatus::TimedOut) | None => false,
        Some(CheckStatus::Skipped(SkipReason::Condition)) => {
            !def.required || may_skip.contains(name)
        }
        Some(other) => !def.required || runs_elsewhere(other),
    });
    let good = proven && !report.changed_during_run.invalidates();
    Some(if good {
        RunResult::Passed
    } else {
        RunResult::Failed
    })
}

/// The approved or edited checks, and nothing else, in their own order.
fn check_outcomes(report: &RunReport, checks: &IndexMap<String, CheckDef>) -> Vec<CheckOutcome> {
    let of = |name: &String, def: &CheckDef| {
        let found = report.checks.iter().find(|c| c.name == *name);
        CheckOutcome {
            name: name.clone(),
            status: match found.map(|c| c.status) {
                Some(CheckStatus::Passed) => Outcome::Passed,
                Some(CheckStatus::Failed) => Outcome::Failed,
                Some(CheckStatus::TimedOut) => Outcome::TimedOut,
                Some(CheckStatus::Cached | CheckStatus::Skipped(_)) | None => Outcome::Skipped,
            },
            required: def.required,
            duration_ms: found.map_or(0, |c| c.duration_ms),
            eval: found.and_then(|c| c.eval.clone()),
            quarantined: found.map(|c| c.quarantined.clone()).unwrap_or_default(),
            toolchain: None,
        }
    };
    checks.iter().map(|(name, def)| of(name, def)).collect()
}

// --- setup ---------------------------------------------------------------------------------------

/// A check that only runs `run`, with every default.
fn plain_command(run: Vec<String>) -> CheckDef {
    CheckDef {
        run,
        shell: false,
        cwd: None,
        env: Default::default(),
        timeout: None,
        depends_on: Vec::new(),
        paths: Vec::new(),
        report: None,
        parser: None,
        rerun_failed: 0,
        required: true,
        r#where: Where::Local,
        os: Vec::new(),
        kind: CheckKind::Other,
        replaces: Vec::new(),
        eval: None,
        host: None,
        when: None,
        fix: None,
        memory: None,
    }
}

/// The `setup` command that did not work.
struct FailedSetup {
    command: String,
    exec: CheckExecution,
}

/// Run the `setup` commands in order, up to the first one that fails.
async fn set_up(
    repo: &Repo,
    dir: &Path,
    commands: &[Vec<String>],
    run_id: &str,
    env: Option<&BTreeMap<OsString, OsString>>,
) -> Result<Option<FailedSetup>> {
    let run_dir = PreciPaths::for_repo(repo).runs.join(run_id);
    pipeline::start_run(&run_dir)?;
    for command in commands {
        let prepared = crate::prep::prepare(dir, &plain_command(command.clone()));
        let plan = ExecPlan {
            checks: IndexMap::from([(SETUP.to_string(), prepared.def)]),
            repo_root: dir.to_path_buf(),
            run_dir: run_dir.clone(),
            skip: Default::default(),
        };
        let opts = RunOptions {
            env: env.cloned(),
            governed: Some(crate::machine::governed(repo, run_id)),
            ..RunOptions::default()
        };
        let mut done = execute(&plan, &opts, |_| {}).await;
        let mut exec = done
            .pop()
            .ok_or_else(|| anyhow!("the setup command gave no result. Run `preci doctor`"))?;
        if exec.status != CheckStatus::Passed {
            exec.not_started = exec.not_started.or(prepared.not_started);
            return Ok(Some(FailedSetup {
                command: shown(command),
                exec,
            }));
        }
    }
    Ok(None)
}

/// `command` as people write it: without the folder that its program is in.
fn shown(command: &[String]) -> String {
    let (program, args) = command.split_first().expect("a command has a program");
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    [&[name.to_string()], args].concat().join(" ")
}

/// What the report calls the `setup` commands.
const SETUP: &str = "setup";

/// The report of a run that ended with its `setup`. The checks are listed as not run.
fn setup_failed(
    repo: &Repo,
    commit: &str,
    resolved: &Resolved,
    opts: &PipelineOpts,
    run_id: &str,
    failed: FailedSetup,
) -> RunOutcome {
    let paths = PreciPaths::for_repo(repo);
    let FailedSetup { command, exec } = failed;
    let kind = CheckKind::Other;
    let mut failures = Vec::new();
    if exec.not_started.is_none() {
        // The log says which command it is from, so that a search for it finds something.
        let log = std::fs::read(&exec.log_path).unwrap_or_default();
        let _ = std::fs::write(
            &exec.log_path,
            [format!("$ {command}\n").as_bytes(), &log].concat(),
        );
        let what = match (exec.status, exec.exit_code) {
            (CheckStatus::TimedOut, _) => "ran out of time".to_string(),
            (_, Some(code)) => format!("exited with code {code}"),
            _ => "failed".to_string(),
        };
        let found = preci_digest::fallback_failures(SETUP, kind, &exec.log_path);
        let first = found.into_iter().next();
        failures.push(Failure {
            check: SETUP.into(),
            kind,
            test_id: Some(command),
            file: None,
            line: None,
            message: format!("{what}, so no check ran"),
            detail: first.as_ref().map(|f| f.message.clone()),
            log_lines: first.and_then(|f| f.log_lines),
            novelty: Novelty::Unknown,
            fingerprint: String::new(),
        });
    }
    let mut checks = vec![CheckResult {
        name: SETUP.into(),
        status: exec.status,
        duration_ms: exec.duration_ms,
        exit_code: exec.exit_code,
        log_path: exec.log_path,
        failures,
        tests_run: None,
        not_started: exec.not_started,
        eval: None,
        quarantined: Vec::new(),
        on_base: None,
        central: false,
        quarantine_ends: Default::default(),
        ran_on: None,
        fixable: false,
        resources: exec.resources.map(|used| *used),
    }];
    let run_dir = paths.runs.join(run_id);
    let names = resolved.config.checks.keys().filter(|n| *n != SETUP);
    checks.extend(names.map(|name| CheckResult {
        name: name.clone(),
        status: CheckStatus::Skipped(SkipReason::DependencyFailed),
        duration_ms: 0,
        exit_code: None,
        log_path: run_dir.join(format!("{name}.log")),
        failures: Vec::new(),
        tests_run: None,
        not_started: None,
        eval: None,
        quarantined: Vec::new(),
        on_base: None,
        central: false,
        quarantine_ends: Default::default(),
        ran_on: None,
        fixable: false,
        resources: None,
    }));
    let report = RunReport {
        id: RunId(run_id.to_string()),
        commit: commit.to_string(),
        base: None,
        started_at: pipeline::now_rfc3339(),
        duration_ms: checks[0].duration_ms,
        checks,
        guard: Vec::new(),
        approved: Vec::new(),
        changed_during_run: InputChanges::default(),
        guard_mode: resolved.config.guard,
        mode: Some(resolved.config.mode),
        compliance: resolved.compliance,
        config_hash: resolved.hash.clone(),
        on_no_resources: resolved.config.on_no_resources,
        off: resolved.off_checks(),
        shared_missing: resolved.shared_missing.clone(),
        checks_change: pipeline::change_remark(repo, opts),
        partial: false,
        checks_chosen: preci_core::report::Chosen::All,
        // Nothing ran.
        checks_notes: resolved.remarks().lines(&[]),
        worktree: None,
        tree: None,
        tree_after: None,
        base_pushed: false,
        hosted: Vec::new(),
    };
    let exit_code = report.exit_code();
    let mut notes = resolved.notes.clone();
    pipeline::save_report(
        &run_dir,
        opts.agent,
        &report,
        Index::open(&paths.index_db),
        None,
        &mut notes,
    );
    RunOutcome {
        report,
        mode: resolved.config.mode,
        notes,
        exit_code,
        host_runs: Vec::new(),
    }
}

// --- after the run -------------------------------------------------------------------------------

/// Whether pushes of this repo are checked by verified runs: it belongs to an org, and the policy
/// is not a draft. Without any policy to look at, the stage is not known, and the clean run is the
/// one that tells the truth about the commit.
pub(crate) fn wanted(repo: &Repo) -> Result<bool> {
    let resolved = crate::resolve::resolve_for_push(repo)?;
    Ok(match resolved.org {
        Some(org) => org.stage != Stage::Draft,
        None => resolved.no_policy.is_some(),
    })
}

/// Save the signed result of `commit`, for [`outbox`] to send.
pub(crate) fn save_for_sending(repo: &Repo, commit: &str, run: &VerifiedRun) -> Result<bool> {
    let (Some(envelope), Some((org, _))) = (&run.envelope, org_of(repo)?) else {
        return Ok(false);
    };
    let digest = preci_digest::render_for_sending(&run.outcome.report);
    outbox::save(repo, commit, &org.server, envelope.clone(), digest)?;
    Ok(true)
}

/// What the person or agent has to know about how far this run counts.
pub(crate) fn remarks(run: &VerifiedRun) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(why) = &run.why_not {
        let then = if run.outdated {
            ""
        } else {
            ", so hosted CI will run the checks"
        };
        lines.push(format!("preci: not verified{then}: {why}"));
    }
    if !run.not_run.is_empty() {
        lines.push(format!(
            "preci: {}. So this result is no pass, and hosted CI has to run them",
            unproven(&run.not_run)
        ));
    }
    let report = &run.outcome.report;
    let elsewhere: Vec<String> = report
        .checks
        .iter()
        .filter(|c| runs_elsewhere(c.status))
        .map(|c| c.name.clone())
        .collect();
    if !elsewhere.is_empty() {
        lines.push(format!(
            "preci: not run here, so hosted CI has to prove them: {}",
            name_some(&elsewhere)
        ));
    }
    if run.envelope.is_some() && report.compliance == Compliance::Modified {
        lines.push(
            "preci: your edit of .preci.yml ran, so the pull request will not turn green. To run the approved checks, run `preci verify --approved`"
                .to_string(),
        );
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_server_is_not_named_as_an_agent() {
        let named = |pairs: &[(&str, &str)]| {
            let env = |name: &str| {
                let pair = pairs.iter().find(|(n, _)| *n == name)?;
                Some(pair.1.to_string())
            };
            agent_in(&env)
        };
        assert_eq!(named(&[("AGENT", "linux-3"), ("CI", "true")]), None);
        assert_eq!(named(&[("AGENT", "1")]).as_deref(), Some("other"));
        assert_eq!(
            named(&[("AI_AGENT", "x"), ("CI", "true")]).as_deref(),
            Some("other")
        );
        assert_eq!(named(&[]), None);
    }
}
