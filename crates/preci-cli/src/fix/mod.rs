//! `preci fix`: run the command that repairs what a check found, show what it changed, and run the
//! check again. Only a person or an agent who asks for it starts one; no hook and no push does.
//!
//! The state of the work is saved first ([`state`]), and `preci fix --undo` puts it back.

mod look;
pub(crate) mod state;
pub(crate) mod tools;

use std::collections::{BTreeSet, HashMap};

use anyhow::Result;

use indexmap::IndexMap;
use preci_core::config::{CheckDef, Config, GuardMode};
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::report::{CheckResult, CheckStatus, RunReport, name_some};
use preci_index::Index;
use preci_runner::{ExecPlan, RunOptions, execute};

use crate::pipeline::{
    EventSink, PipelineError, PipelineOpts, RunOutcome, current_os, exclude_scratch_dir,
    guard_config, run_pipeline_full,
};
use crate::resolve::resolve;
use crate::trust::{Admission, Waiting};
use state::{Phase, Refused, Store};

/// What a fix did, and what the check said afterwards.
pub(crate) struct Fixed {
    pub said: Said,
    pub outcome: RunOutcome,
    pub exit_code: i32,
}

/// What to show above the result of the check.
#[derive(Default)]
pub(crate) struct Said {
    /// What the fix did, in short.
    head: Vec<String>,
    /// The tests and protected files that it changed.
    flags: Vec<String>,
    files: Vec<String>,
    /// What went wrong, and what to do next.
    notes: Vec<String>,
}

/// Characters of a fix command that a message repeats.
const COMMAND_SHOWN: usize = 100;

/// Files listed before "and N more".
const FILES_SHOWN: usize = 12;

impl Said {
    /// In at most about `room` characters, with the flags before the files.
    pub fn text(&self, room: Option<usize>) -> String {
        let line = |text: &String| match room {
            Some(_) if text.chars().count() > 300 => {
                format!("preci: {}…\n", text.chars().take(300).collect::<String>())
            }
            _ => format!("preci: {text}.\n"),
        };
        let head: Vec<String> = self.head.iter().map(line).collect();
        let notes: Vec<String> = self.notes.iter().map(line).collect();
        let flags: Vec<String> = self.flags.iter().map(line).collect();
        let files: Vec<String> = self.files.iter().map(|f| format!("  {f}\n")).collect();
        let size = |lines: &[String]| lines.iter().map(|l| l.chars().count()).sum::<usize>();

        let mut left = room.unwrap_or(usize::MAX).saturating_sub(size(&head));
        let notes = some_of(&notes, notes.len(), left / 3 * 2, "messages");
        left = left.saturating_sub(size(&notes));
        let flags = some_of(&flags, flags.len(), left, "tests or protected files");
        left = left.saturating_sub(size(&flags));
        let files = some_of(&files, FILES_SHOWN, left, "`git status` lists the files");
        [head, flags, files, notes].concat().concat()
    }
}

/// The first of `lines` that fit, then how many there are more.
fn some_of(lines: &[String], most: usize, room: usize, what: &str) -> Vec<String> {
    let more = |n: usize| format!("  and {n} more ({what})\n");
    let len = |line: &String| line.chars().count();
    if lines.len() <= most && lines.iter().map(len).sum::<usize>() <= room {
        return lines.to_vec();
    }
    let mut used = len(&more(lines.len()));
    let mut shown = Vec::new();
    for line in lines.iter().take(most) {
        used += len(line);
        if used > room {
            break;
        }
        shown.push(line.clone());
    }
    shown.push(more(lines.len() - shown.len()));
    shown
}

/// There was nothing to repair, which is no failure.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct NothingFailed(String);

/// Whether `preci fix` has a command for this check.
pub(crate) fn fixable(root: &std::path::Path, def: &CheckDef) -> bool {
    tools::fix_of(root, def).is_some()
}

/// Whether the check failed for something in the code. One that couldn't start, or that ran out of
/// memory or disk space, has no result, and so nothing to repair.
pub(crate) fn has_findings(c: &CheckResult) -> bool {
    c.status == CheckStatus::Failed && !c.could_not_start() && c.not_checked().is_none()
}

pub(crate) async fn run(
    repo: &Repo,
    only: Option<&str>,
    agent: bool,
    on_event: Option<EventSink>,
) -> Result<Fixed> {
    repo.head().map_err(|_| PipelineError::NoCommits)?;
    let store = Store::open(repo)?;
    if let Some(saved) = store.load()?.filter(|s| s.phase != Phase::Done) {
        return Err(Refused(format!(
            "an earlier fix of {} was cut short. To put your files back as they were before it, run `preci fix --undo`{}",
            saved.checks.join(", "),
            match saved.phase {
                Phase::Running => ". To keep them as they are, run `preci fix --keep`",
                _ => "",
            }
        ))
        .into());
    }
    if let Some(saved) = store.load()?.filter(|s| !s.taken.is_empty()) {
        return Err(Refused(format!(
            "the last undo took out work that may not be the fix's own ({}). To bring it back, run `preci fix --undo`. To give it up, run `preci fix --keep`",
            name_some(&saved.taken)
        ))
        .into());
    }
    let mut resolved = resolve(repo)?;
    let waiting = match crate::trust::admit(repo, &resolved)? {
        Admission::All => Waiting::default(),
        Admission::Without(waiting) => waiting,
        Admission::Nothing(all) => {
            return Err(PipelineError::NotApproved(all.message()).into());
        }
    };
    waiting.apply(&mut resolved);
    let fixes = choose(repo, &resolved.config, only)?;
    if let Some(name) = fixes.keys().find(|name| !waiting.allows_fix(name)) {
        let all = crate::trust::pending(repo, &resolved)?.unwrap_or_default();
        let other = fixes.keys().find(|name| waiting.allows_fix(name));
        let other = other.map_or_else(String::new, |other| {
            format!("\nTo repair only what is approved, run `preci fix {other}`.")
        });
        return Err(PipelineError::NotApproved(format!(
            "`{name}` was not repaired: {}{other}",
            all.message()
        ))
        .into());
    }
    let cfg = guard_config(resolved.approved());

    // So that preci's own scratch files are no part of the work.
    exclude_scratch_dir(repo);
    let names: Vec<String> = fixes.keys().cloned().collect();
    let saved = store.begin(names.clone(), paths_of(&fixes))?;
    let mut said = Said::default();
    let lines = &mut said.notes;
    let mut broken = false;
    for (name, def) in &fixes {
        let mut shown = def.run.join(" ");
        if shown.chars().count() > COMMAND_SHOWN {
            // What came of it is said behind the command, and has to stay in sight.
            shown = shown.chars().take(COMMAND_SHOWN).collect::<String>() + "…";
        }
        let prepared = crate::prep::prepare_plain(&repo.root, def);
        let missing = match prepared.not_started {
            Some(why) => Some(why),
            None => {
                let plan = ExecPlan {
                    checks: IndexMap::from([(name.clone(), prepared.def)]),
                    repo_root: repo.root.clone(),
                    run_dir: store.logs(),
                    skip: HashMap::new(),
                };
                let sink = on_event.clone();
                let options = RunOptions {
                    governed: Some(crate::machine::governed(repo, "fix")),
                    ..RunOptions::default()
                };
                let done = execute(&plan, &options, move |event| {
                    if let Some(sink) = &sink {
                        sink(event);
                    }
                })
                .await;
                let Some(done) = done.into_iter().next() else {
                    continue;
                };
                let lacked = done.resources.as_ref().and_then(|r| r.shortage.as_ref());
                if let Some(short) = lacked {
                    broken = true;
                    lines.push(format!(
                        "the fix of {name}, `{shown}`, was stopped: {}. What it changed until then is listed here",
                        short.why
                    ));
                } else if done.status == CheckStatus::TimedOut {
                    broken = true;
                    lines.push(format!("the fix of {name}, `{shown}`, ran out of time"));
                } else if done.not_started.is_none() && done.status != CheckStatus::Passed {
                    // Linters do that when something is left to do. The check says whether it is.
                    lines.push(format!(
                        "`{shown}` ended with exit code {}; its output is in {}",
                        done.exit_code.map_or("none".into(), |c| c.to_string()),
                        preci_core::paths::shown(&done.log_path)
                    ));
                }
                done.not_started
            }
        };
        if let Some(why) = missing {
            broken = true;
            lines.push(format!(
                "the fix of {name}, `{shown}`, could not start: {}. {}",
                why.reason, why.fix
            ));
        }
    }
    crash("fix");

    let before = saved.head.clone();
    let what = names.join(", ");
    let finished = store.finish(saved, false).map_err(|e| {
        anyhow::anyhow!(
            "the fix ran, but preci could not record what it changed: {e:#}. To put your files back, run `preci fix --undo`"
        )
    })?;
    let mut flagged = Vec::new();
    match finished {
        None if state::Head::of(repo)? != before => said.head.push(format!(
            "the fix of {what} changed no file, but it moved the branch. `git reset --soft {}` moves it back",
            before.commit
        )),
        None => said.head.push(format!("the fix of {what} changed nothing")),
        Some(saved) => {
            let look = look::look(&store, &saved, &cfg)?;
            said.head.push(format!(
                "the fix of {what}: {}. To take it back, run `preci fix --undo`",
                look.summary
            ));
            if saved.index_changed() {
                said.head.push("the fix also changed what is staged".into());
            }
            if saved.head != before {
                said.head.push(format!(
                    "the fix made a commit. `preci fix --undo` leaves it there; `git reset --soft {}` takes it out",
                    before.commit
                ));
            }
            let outside = saved.all_outside();
            if !outside.is_empty() {
                said.notes.push(format!(
                    "outside the `paths` of the check, so perhaps changed by somebody else meanwhile: {}",
                    name_some(&outside)
                ));
            }
            said.files = look.files;
            said.flags = look
                .flags
                .iter()
                .map(|flag| {
                    format!(
                        "⚠ the fix changed a test or a protected file: {}",
                        flag.message
                    )
                })
                .collect();
            flagged = look.flags;
            let left = state::not_committed(repo, false)?;
            if !left.is_empty() {
                said.notes.push(format!(
                    "not in a commit yet: {}. Before you push, run `{}`",
                    name_some(&left),
                    commit_command(&left)
                ));
            }
        }
    }
    // The run takes its own time, and an undo must not have to wait for it.
    drop(store);

    let opts = PipelineOpts {
        only: names,
        agent,
        on_event,
        ..PipelineOpts::default()
    };
    let outcome = run_pipeline_full(repo, opts).await?;
    let guard_on = preci_agents::settings::load_default().guard;
    let exit_code =
        if !flagged.is_empty() && guard_on && outcome.report.guard_mode == GuardMode::Block {
            said.notes.push(
                "look at those changes with `git diff` before you go on, or run `preci fix --undo`"
                    .into(),
            );
            2
        } else {
            outcome.exit_code.max(i32::from(broken))
        };
    Ok(Fixed {
        said,
        outcome,
        exit_code,
    })
}

/// The `paths` of the checks. Empty when one has none, because every file is its own then.
fn paths_of(fixes: &IndexMap<String, CheckDef>) -> Vec<String> {
    match fixes.values().any(|def| def.paths.is_empty()) {
        true => Vec::new(),
        false => fixes.values().flat_map(|def| def.paths.clone()).collect(),
    }
}

/// The command that brings `files` into a commit.
pub(crate) fn commit_command(files: &[String]) -> String {
    // A longer command would push what it is about out of sight.
    const MOST: usize = 5;
    let plain = |c: char| c.is_alphanumeric() || "-_./+@".contains(c);
    let quoted = |file: &String| match file.chars().all(plain) && !file.starts_with('-') {
        true => file.clone(),
        false => format!("\"./{file}\""),
    };
    let what = match files.len() {
        // Without the files that git doesn't know, which can be anybody's. The next push names
        // the new ones that are left.
        n if n > MOST => "-u".to_string(),
        _ => files.iter().map(quoted).collect::<Vec<_>>().join(" "),
    };
    format!("git add {what} && git commit")
}

/// The checks to repair: the one asked for, or those that failed in the last run.
fn choose(repo: &Repo, config: &Config, only: Option<&str>) -> Result<IndexMap<String, CheckDef>> {
    let here = |def: &CheckDef| def.os.is_empty() || def.os.contains(&current_os());
    let mut all: IndexMap<String, CheckDef> = config
        .checks
        .iter()
        .filter(|(_, def)| here(def))
        .filter_map(|(name, def)| Some((name.clone(), tools::fix_of(&repo.root, def)?)))
        .collect();
    let names: Vec<String> = all.keys().cloned().collect();
    let have = match names.as_slice() {
        [] => "No check here has one. Name the command as `fix:` of a check in .preci.yml, then run `preci fix`".to_string(),
        [one] => format!("Run `preci fix {one}`"),
        some => format!("These have one: {}. Run `preci fix {}`", some.join(", "), some[0]),
    };
    if let Some(name) = only {
        let Some(def) = all.shift_remove(name) else {
            let what = match config.checks.contains_key(name) {
                true => format!("preci knows no fix for the check `{name}`"),
                false => format!("this repo has no check `{name}` that runs"),
            };
            return Err(Refused(format!("{what}. {have}")).into());
        };
        return Ok(IndexMap::from([(name.to_string(), def)]));
    }
    if all.is_empty() {
        return Err(Refused(format!(
            "preci knows no fix for the checks of this repo. {have}"
        ))
        .into());
    }
    let Some((failed, unknown)) = last_failed(repo) else {
        return Err(Refused(format!(
            "no check has run in this folder yet, or not since the last undo, so preci doesn't know what to repair. Run `preci run`, or name the check. {have}"
        ))
        .into());
    };
    if failed.is_empty() && !unknown.is_empty() {
        return Err(Refused(format!(
            "the last run has no result for {}, so there is nothing to repair yet. Run `preci run`",
            name_some(&unknown)
        ))
        .into());
    }
    if failed.is_empty() && !all_ran_on_these_files(repo, &names) {
        return Err(Refused(format!(
            "not every check with a fix has run in this folder on the files as they are now, so preci doesn't know what to repair. Run `preci run`, or name the check. {have}"
        ))
        .into());
    }
    if failed.is_empty() {
        return Err(NothingFailed(format!(
            "nothing failed when the checks last ran in this folder, so there is nothing to repair. {have}"
        ))
        .into());
    }
    all.retain(|name, _| failed.contains(name));
    if all.is_empty() {
        return Err(Refused(format!(
            "preci knows no fix for what failed last ({}). {have}",
            name_some(&failed)
        ))
        .into());
    }
    Ok(all)
}

/// The runs of this worktree, newest first.
fn reports_here(repo: &Repo) -> Vec<RunReport> {
    let db = PreciPaths::for_repo(repo).index_db;
    if !db.is_file() {
        return Vec::new();
    }
    let reports = Index::open(&db).and_then(|ix| ix.recent_reports(RUNS_READ));
    let here = state::key(&repo.root);
    let mut reports = reports.unwrap_or_default();
    reports.retain(|r| r.worktree.as_ref() == Some(&here));
    reports
}

fn runs_here(repo: &Repo) -> Vec<String> {
    reports_here(repo).into_iter().map(|r| r.id.0).collect()
}

/// The checks that failed when they last ran in this worktree, and those that failed without a
/// result. `None` when none ran here on the files as they are, so runs before an undo don't count.
fn last_failed(repo: &Repo) -> Option<(Vec<String>, Vec<String>)> {
    let stale = state::stale_runs(repo);
    let mut reports = reports_here(repo);
    reports.retain(|r| !stale.contains(&r.id.0));
    if reports.is_empty() {
        return None;
    }
    // Newest first. A run of one check says nothing about the others.
    let mut seen = BTreeSet::new();
    let checks = reports.into_iter().flat_map(|r| r.checks);
    let failed = checks
        .filter(|c| seen.insert(c.name.clone()))
        .filter(|c| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut));
    let (found, unknown): (Vec<_>, Vec<_>) =
        failed.partition(|c| c.status == CheckStatus::TimedOut || has_findings(c));
    let names = |all: Vec<CheckResult>| all.into_iter().map(|c| c.name).collect();
    Some((names(found), names(unknown)))
}

/// Whether the newest run of each of `checks` was about the files as they are, or as they were
/// before the last fix. It is not after somebody's edit, and not after an undo that nothing
/// remembers because the part was removed since.
fn all_ran_on_these_files(repo: &Repo, checks: &[String]) -> bool {
    let Ok(files) = repo.files_id() else {
        return false;
    };
    let before = state::files_before_fix(repo, &files);
    let stale = state::stale_runs(repo);
    let mut reports = reports_here(repo);
    reports.retain(|r| !stale.contains(&r.id.0));
    checks.iter().all(|name| {
        reports
            .iter()
            .find(|r| r.checks.iter().any(|c| c.name == *name))
            .is_some_and(|r| r.is_about(&files) || before.as_ref().is_some_and(|b| r.is_about(b)))
    })
}

/// As many runs as preci keeps.
const RUNS_READ: usize = 50;

/// Tests stop preci here, as a power cut would.
fn crash(at: &str) {
    #[cfg(debug_assertions)]
    if std::env::var_os("PRECI_TEST_FIX_CRASH").is_some_and(|v| v == at) {
        std::process::exit(86);
    }
    #[cfg(not(debug_assertions))]
    let _ = at;
}
