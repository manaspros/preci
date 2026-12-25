//! Two runs of the same commit with the same checks at the same time: one runs, the other takes
//! its result.
//!
//! Only for a working copy that is exactly the commit. The first run holds a lock on
//! `<state>/inflight/<key>.lock` until its report is saved. The system frees the lock when the
//! process ends, so a run that was killed is not waited for.

use std::fs::{OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

use preci_core::git::Repo;
use preci_core::lock::LockFile;
use preci_core::paths::PreciPaths;
use preci_core::report::{RunId, RunReport};
use preci_index::Index;
use preci_runner::RunEvent;
use preci_runner::cache::Snapshot;
use sha2::{Digest, Sha256};

use super::{PipelineOpts, RunOutcome, new_run_id, save_report, start_run};
use crate::resolve::Resolved;

const LOOK_AGAIN: Duration = Duration::from_millis(200);

/// The right to be the run that others wait for.
pub(super) struct Lead {
    note: PathBuf,
    _lock: LockFile,
}

impl Lead {
    /// Say which run it is, so that the others know where its report will be.
    fn announce(&self, id: &str) {
        let _ = std::fs::write(&self.note, id);
    }
}

/// What another run of the same commit found before this one had to stop waiting for it.
#[derive(Debug, Clone)]
pub struct FailedThere {
    pub run_dir: PathBuf,
    pub failed: Vec<String>,
}

pub(super) enum Shared {
    /// Run the checks. Keep this until the report is saved.
    Run(Option<Lead>),
    Took(Box<RunOutcome>),
}

/// Join a run of the same commit and checks, or become the one that others join. Any problem here
/// only means that the checks run.
pub(super) async fn join(repo: &Repo, resolved: &Resolved, opts: &mut PipelineOpts) -> Shared {
    // Another run may have taken a saved pass.
    if opts.at.is_some() || opts.fresh || crate::machine::inside_a_check() {
        return Shared::Run(None);
    }
    let Some(key) = key_of(repo, resolved, opts) else {
        return Shared::Run(None);
    };
    let paths = PreciPaths::for_repo(repo);
    let dir = paths.state.join("inflight");
    if std::fs::create_dir_all(&dir).is_err() {
        return Shared::Run(None);
    }
    sweep(&dir);
    let note = dir.join(format!("{key}.run"));
    let mut told = false;
    let mut waited = false;
    let mut says_so = None;
    loop {
        let open = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{key}.lock")));
        let Ok(lock) = open.map(LockFile::new) else {
            return Shared::Run(None);
        };
        match lock.try_lock() {
            Ok(()) => {
                // The one we waited for is done, or gone.
                if waited
                    && let Ok(id) = std::fs::read_to_string(&note)
                    && let Some(outcome) = take_over(repo, resolved, opts, &key, &id)
                {
                    return Shared::Took(Box::new(outcome));
                }
                let lead = Lead { note, _lock: lock };
                let id = opts.run_id.get_or_insert_with(new_run_id);
                lead.announce(id);
                return Shared::Run(Some(lead));
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(_)) => return Shared::Run(None),
        }
        if opts.deadline.is_some_and(|d| d.is_over()) {
            // What it knows already counts here too.
            let id = std::fs::read_to_string(&note).unwrap_or_default();
            if is_id(&id) {
                let run_dir = paths.runs.join(id);
                if let Ok(done) = super::progress::finished(&run_dir) {
                    let failed = done.failed;
                    opts.failed_there = Some(FailedThere { run_dir, failed });
                }
            }
            return Shared::Run(None);
        }
        waited = true;
        if says_so.is_none()
            && let Some(mine) = &opts.run_id
            && let Ok(other) = std::fs::read_to_string(&note)
        {
            let run_dir = paths.runs.join(mine);
            says_so = Some(super::progress::WaitsFor::run(run_dir, &other));
        }
        if !told
            && let Some(tell) = &opts.on_event
            && let Ok(id) = std::fs::read_to_string(&note)
        {
            tell(RunEvent::Waiting(
                "all checks".into(),
                format!("run {id} is checking the same commit now, so this run takes its result"),
            ));
            told = true;
        }
        tokio::time::sleep(LOOK_AGAIN).await;
    }
}

/// How long the result of a run in the background is good for the next push.
const FOR_THE_NEXT_PUSH: Duration = Duration::from_secs(60 * 60);

/// What a push would check now. `refs`: what git says about the push.
pub(crate) fn key_of_push(repo: &Repo, refs: &str) -> Option<String> {
    let resolved = crate::resolve::resolve_for_push(repo).ok()?;
    // The key is about the set that runs, which is the earlier one while newer checks wait.
    let resolved = match crate::trust::admission(repo, &resolved).ok()? {
        crate::trust::Admission::Earlier(earlier) => *earlier,
        _ => resolved,
    };
    let opts = PipelineOpts {
        trigger: Some(preci_core::config::Trigger::Push),
        approved: true,
        ..PipelineOpts::default()
    };
    let files = Snapshot::take(repo).ok()?;
    let mut hash = hash_of(repo, &resolved, &opts, &files)?;
    hash.update(refs.as_bytes());
    Some(hex::encode(&hash.finalize()[..16]))
}

fn note_of_push(repo: &Repo, key: &str) -> PathBuf {
    let inflight = PreciPaths::for_repo(repo).state.join("inflight");
    inflight.join(format!("{key}.push"))
}

/// A push was held, and run `id` goes on without it. The next push of the same takes the result.
pub(crate) fn leave_for_the_next_push(repo: &Repo, key: &str, id: &str) {
    let note = note_of_push(repo, key);
    if let Some(dir) = note.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(note, id);
}

/// The run that an earlier push of the same left, if its result is not too old.
pub(crate) fn left_by_the_last_push(repo: &Repo, key: &str) -> Option<String> {
    let id = std::fs::read_to_string(note_of_push(repo, key)).ok()?;
    if !is_id(&id) {
        return None;
    }
    let done = PreciPaths::for_repo(repo).runs.join(&id).join("done");
    let old = std::fs::metadata(done)
        .and_then(|m| m.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > FOR_THE_NEXT_PUSH));
    (!old).then_some(id)
}

/// A result is taken once: if the push fails for another reason, the next one checks again.
pub(crate) fn taken_by_a_push(repo: &Repo, key: &str) {
    let _ = std::fs::remove_file(note_of_push(repo, key));
}

/// How long the result of an agent's hook is good for git's own hook, which comes right after it.
const FOR_GITS_HOOK: Duration = Duration::from_secs(10 * 60);

fn note_for_git(repo: &Repo) -> PathBuf {
    let inflight = PreciPaths::for_repo(repo).state.join("inflight");
    inflight.join("for-git.push")
}

/// An agent's push goes ahead although a check failed. git's own hook is asked about the same push
/// next. A failure is never a saved pass, so without this the check would run a second time.
/// `key` is [`key_of_push`] from before the run.
pub(crate) fn leave_for_gits_hook(repo: &Repo, key: &str, id: &str) {
    let note = note_for_git(repo);
    if let Some(dir) = note.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(note, format!("{key} {id}"));
}

/// The run that the agent's hook left, if it is about exactly this. It is taken once.
pub(crate) fn left_by_the_agents_hook(repo: &Repo) -> Option<String> {
    let note = note_for_git(repo);
    let text = std::fs::read_to_string(&note).ok()?;
    let written = std::fs::metadata(&note).and_then(|m| m.modified());
    let _ = std::fs::remove_file(&note);
    let fresh = written.is_ok_and(|at| at.elapsed().is_ok_and(|age| age < FOR_GITS_HOOK));
    let (key, id) = text.split_once(' ')?;
    (fresh && is_id(id) && key_of_push(repo, "").as_deref() == Some(key)).then(|| id.to_string())
}

fn is_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
}

/// What two runs must have in common for one to take the result of the other.
fn key_of(repo: &Repo, resolved: &Resolved, opts: &PipelineOpts) -> Option<String> {
    let files = Snapshot::take(repo).ok()?;
    // These can differ between two worktrees of one commit. The changed files can't: the commit and
    // the base are the same.
    let own = |when: &String| when.contains("branch") || when.contains("repo");
    let conditions = resolved
        .config
        .checks
        .values()
        .any(|def| def.when.as_ref().is_some_and(own));
    if !files.is_clean() || conditions {
        return None;
    }
    let hash = hash_of(repo, resolved, opts, &files)?;
    Some(hex::encode(&hash.finalize()[..16]))
}

/// Everything that decides about the result, as far as it can be known before.
fn hash_of(
    repo: &Repo,
    resolved: &Resolved,
    opts: &PipelineOpts,
    files: &Snapshot,
) -> Option<Sha256> {
    let env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    let mut hash = Sha256::new();
    let mut add = |part: &str| {
        hash.update(part.as_bytes());
        hash.update([0]);
    };
    add(&repo.head().ok()?);
    add(&resolved.hash);
    add(resolved.base.as_deref().unwrap_or(""));
    add(&format!("{:?}", opts.trigger));
    // What the guard held before an approval may pass after it.
    add(&crate::approvals::state(&PreciPaths::for_repo(repo)));
    let mut only = opts.only.clone();
    only.sort();
    add(&only.join(","));
    add(if opts.all { "all" } else { "" });
    for (name, def) in &resolved.config.checks {
        add(name);
        // With the files and with what the check reads of the environment.
        add(&files.input_hash(def, &env).ok()?);
    }
    Some(hash)
}

/// The result of run `id` as that of this run. `None`: it left none that counts here.
fn take_over(
    repo: &Repo,
    resolved: &Resolved,
    opts: &mut PipelineOpts,
    key: &str,
    id: &str,
) -> Option<RunOutcome> {
    if !is_id(id) {
        return None;
    }
    let paths = PreciPaths::for_repo(repo);
    let theirs = paths.runs.join(id);
    if !theirs.join("done").is_file() || theirs.join("error.txt").exists() {
        return None;
    }
    let mut report: RunReport = read(&theirs.join("report.json"))?;
    let lacked = report.checks.iter().any(|c| c.not_checked().is_some());
    if lacked || report.changed_during_run.invalidates() {
        return None;
    }
    // The files here may have changed while we waited.
    if key_of(repo, resolved, opts).as_deref() != Some(key) {
        return None;
    }
    let meta: serde_json::Value = read(&theirs.join("meta.json"))?;
    let mut notes: Vec<String> = meta["notes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str().map(String::from))
        .collect();
    notes.push(format!(
        "run {id} checked the same commit at the same time, so this is its result"
    ));
    let own = opts.run_id.get_or_insert_with(new_run_id).clone();
    let run_dir = paths.runs.join(&own);
    start_run(&run_dir).ok()?;
    report.id = RunId(own);
    save_report(
        &run_dir,
        opts.agent,
        &report,
        Index::open(&paths.index_db),
        meta["input_hash"].as_str(),
        &mut notes,
    );
    Some(RunOutcome {
        exit_code: report.exit_code(),
        mode: resolved.config.mode,
        report,
        notes,
        host_runs: Vec::new(),
    })
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Files of runs from before today, unless someone holds them.
fn sweep(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age.as_secs() > 24 * 60 * 60));
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
