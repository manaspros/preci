//! Hosted runs that the server starts, and what became of them.
//!
//! The row in `hosted_runs` is written before the forge is asked, so a leg is started once per commit
//! even when two evaluations run at the same time. A run counts only if it has such a row and ran
//! at exactly this commit.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use axum::Router;
use preci_core::config::HostedJob;
use serde_json::{Value, json};

use crate::app::App;
use crate::decide::{HostedRun, same_leg, workflow_of};
use crate::forge::{Forge, ForgeError, Kind};
use crate::github::WorkflowJob;
use crate::jobs::{Job, RetryAt};
use crate::savings::RanWhy;
use crate::store::Store;
use crate::vals;

/// After this long without a run id, the start is taken for lost and tried again.
const LOST_SECONDS: i64 = 600;
/// How often a running pipeline of GitLab is looked at.
const WATCH_SECONDS: i64 = 60;
/// Starts of one workflow for one commit that may stay without a run id. Each costs CI minutes.
pub(crate) const MAX_UNRECOGNISED: usize = 3;

pub fn routes() -> Router<App> {
    Router::new()
}

/// A run the server started, with its row.
pub(crate) struct Started {
    pub row: i64,
    /// Its result was already compared with the submissions.
    pub settled: bool,
    pub run: HostedRun,
}

/// A workflow that isn't running, and won't be for this commit.
pub(crate) enum NotStarted {
    /// The forge won't start it.
    Refused { workflow: String, why: String },
    /// It was started [`MAX_UNRECOGNISED`] times, and none of the runs was surely ours.
    GaveUp {
        workflow: String,
        /// Who started the runs that fit in everything else.
        actors: Vec<String>,
        /// The login that was expected, if the forge tells who started a run.
        bot: Option<String>,
    },
}

/// What came of asking for legs.
enum Claim {
    /// All of them have a run already.
    Taken,
    GaveUp,
    /// `row` is in `hosted_runs`, `start` in `hosted_starts`.
    New {
        row: i64,
        start: i64,
        legs: Vec<HostedJob>,
    },
}

/// What the server started for this commit, as the forge sees it now.
///
/// A row is dropped, so that its legs are started again, if its run is gone from the forge, ran at
/// another commit (the branch moved before it began), or was never confirmed. One that failed is
/// kept as it was, also when it is gone.
pub(crate) fn started(app: &App, forge: &dyn Forge, repo: &str, sha: &str) -> Result<Vec<Started>> {
    let mut found = Vec::new();
    for row in app.store.query(
        "SELECT id, workflow, legs, why, run_id, created_at, finished_at FROM hosted_runs \
         WHERE repo = $1 AND sha = $2 ORDER BY id",
        &vals![repo, sha],
    )? {
        let id = row.int("id")?;
        let mut run = HostedRun {
            run_id: None,
            workflow: row.text("workflow")?.to_string(),
            legs: serde_json::from_str(row.text("legs")?)?,
            why: why_from(row.text("why")?)?,
            finished: false,
            jobs: Vec::new(),
        };
        if let Some(run_id) = row.opt_int("run_id")? {
            let run_id = u64::try_from(run_id)?;
            let seen = match forge.run(run_id) {
                Ok(seen) if seen.head_sha == sha => seen,
                Ok(_) | Err(ForgeError::NotFound) => {
                    // Whoever can delete a run must not be able to delete that it failed.
                    let Some(jobs) = failed_before(app, repo, &run.legs, run_id)? else {
                        forget(app, id)?;
                        continue;
                    };
                    found.push(Started {
                        row: id,
                        settled: row.opt_int("finished_at")?.is_some(),
                        run: HostedRun {
                            run_id: Some(run_id),
                            finished: true,
                            jobs,
                            ..run
                        },
                    });
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            run.run_id = Some(run_id);
            if seen.status == "completed" {
                run.finished = true;
                run.jobs = forge.run_jobs(run_id)?;
                record_jobs(app, repo, sha, &run)?;
            } else {
                watch(app, forge, repo, sha)?;
            }
        } else {
            let lost_at = row.int("created_at")? + LOST_SECONDS;
            if lost_at <= app.clock.now() {
                // Only if the id didn't arrive in the meantime.
                app.store.exec(
                    "DELETE FROM hosted_runs WHERE id = $1 AND run_id IS NULL",
                    &vals![id],
                )?;
                continue;
            }
            look_again(app, repo, sha, lost_at)?;
        }
        found.push(Started {
            row: id,
            settled: row.opt_int("finished_at")?.is_some(),
            run,
        });
    }
    Ok(found)
}

/// The newest run of each listed workflow at this commit, whoever started it. Only for stage
/// `report`, where the workflows still run on their own.
pub(crate) fn shadows(
    app: &App,
    forge: &dyn Forge,
    repo: &str,
    sha: &str,
    hosted: &[HostedJob],
) -> Result<Vec<HostedRun>> {
    let mut by_workflow: BTreeMap<&str, Vec<HostedJob>> = BTreeMap::new();
    for leg in hosted {
        by_workflow
            .entry(workflow_of(leg))
            .or_default()
            .push(leg.clone());
    }
    if by_workflow.is_empty() {
        return Ok(Vec::new());
    }
    let all = forge.runs_at(sha)?;
    let mut found = Vec::new();
    for (workflow, legs) in by_workflow {
        let path = crate::decide::workflow_path(forge.kind(), workflow);
        let newest = all
            .iter()
            .filter(|run| run.path == path && run.head_sha == sha)
            .max_by_key(|run| run.id);
        let Some(newest) = newest else { continue };
        let finished = newest.status == "completed";
        let run = HostedRun {
            run_id: Some(newest.id),
            workflow: workflow.to_string(),
            legs,
            why: RanWhy::Shadow,
            finished,
            jobs: if finished {
                forge.run_jobs(newest.id)?
            } else {
                Vec::new()
            },
        };
        if finished {
            record_jobs(app, repo, sha, &run)?;
        } else {
            watch(app, forge, repo, sha)?;
        }
        found.push(run);
    }
    Ok(found)
}

/// Starts `legs` on `branch`, one run per workflow and reason. Legs that already have a run for
/// this commit are left out.
pub(crate) fn start(
    app: &App,
    forge: &dyn Forge,
    repo: &str,
    sha: &str,
    branch: &str,
    legs: &[(HostedJob, RanWhy)],
) -> Result<Vec<NotStarted>> {
    let mut groups: BTreeMap<(&str, &str), (RanWhy, Vec<HostedJob>)> = BTreeMap::new();
    for (leg, why) in legs {
        groups
            .entry((workflow_of(leg), why_text(*why)))
            .or_insert_with(|| (*why, Vec::new()))
            .1
            .push(leg.clone());
    }
    let mut refused = Vec::new();
    for ((workflow, _), (why, legs)) in groups {
        let gave_up = || -> Result<NotStarted> {
            Ok(NotStarted::GaveUp {
                workflow: workflow.into(),
                actors: actors_seen(app, repo, sha, workflow)?,
                bot: forge.bot(),
            })
        };
        let (row, start, legs) = match claim(app, repo, sha, workflow, why, legs)? {
            Claim::Taken => continue,
            Claim::GaveUp => {
                refused.push(gave_up()?);
                continue;
            }
            Claim::New { row, start, legs } => (row, start, legs),
        };
        match forge.dispatch(workflow, branch, &input(&legs)) {
            Ok(run_id) => {
                let run_id = i64::try_from(run_id)?;
                app.store.tx(&mut |tx| {
                    tx.exec(
                        "UPDATE hosted_runs SET run_id = $1 WHERE id = $2",
                        &vals![run_id, row],
                    )?;
                    tx.exec("DELETE FROM hosted_starts WHERE id = $1", &vals![start])?;
                    Ok(())
                })?;
            }
            // The forge said no, so nothing runs.
            Err(ForgeError::NotFound) => {
                unclaim(app, row, start)?;
                refused.push(NotStarted::Refused {
                    workflow: workflow.into(),
                    why: match forge.kind() {
                        Kind::Github => "the default branch has no such workflow".into(),
                        other => format!("{} finds no such repo or branch", other.name()),
                    },
                });
            }
            Err(ForgeError::Refused { message, .. }) => {
                unclaim(app, row, start)?;
                refused.push(NotStarted::Refused {
                    workflow: workflow.into(),
                    why: message,
                });
            }
            Err(error @ ForgeError::RateLimited { .. }) => {
                unclaim(app, row, start)?;
                return Err(error.into());
            }
            Err(ForgeError::NotStartedYet { until, why }) => {
                unclaim(app, row, start)?;
                return Err(RetryAt { at: until, why }.into());
            }
            // It may have started. The row stays until it counts as lost.
            Err(error) => {
                tracing::warn!(repo, sha, workflow, "a start without a run id: {error}");
                if let ForgeError::Unrecognised { actors, .. } = &error {
                    app.store.exec(
                        "UPDATE hosted_starts SET actors = $1 WHERE id = $2",
                        &vals![serde_json::to_string(actors)?, start],
                    )?;
                }
                if unrecognised(app.store.as_ref(), repo, sha, workflow)? >= MAX_UNRECOGNISED {
                    // Nothing is waited for any more.
                    forget(app, row)?;
                    refused.push(gave_up()?);
                    continue;
                }
                look_again(app, repo, sha, app.clock.now() + LOST_SECONDS)?;
                return Err(error).with_context(|| format!("starting {workflow}"));
            }
        }
    }
    Ok(refused)
}

/// How many starts have no run id, counting any that is under way.
fn unrecognised(store: &dyn Store, repo: &str, sha: &str, workflow: &str) -> Result<usize> {
    let rows = store.query(
        "SELECT id FROM hosted_starts WHERE repo = $1 AND sha = $2 AND workflow = $3",
        &vals![repo, sha, workflow],
    )?;
    Ok(rows.len())
}

fn actors_seen(app: &App, repo: &str, sha: &str, workflow: &str) -> Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    for row in app.store.query(
        "SELECT actors FROM hosted_starts WHERE repo = $1 AND sha = $2 AND workflow = $3",
        &vals![repo, sha, workflow],
    )? {
        seen.extend(serde_json::from_str::<Vec<String>>(row.text("actors")?)?);
    }
    Ok(seen.into_iter().collect())
}

/// Writes the rows for the legs that have none yet, unless the workflow was started too often.
fn claim(
    app: &App,
    repo: &str,
    sha: &str,
    workflow: &str,
    why: RanWhy,
    legs: Vec<HostedJob>,
) -> Result<Claim> {
    let mut claimed = Claim::Taken;
    app.store.tx(&mut |tx| {
        claimed = Claim::Taken;
        // Locks the commit on Postgres, so the rows read below are all there are.
        tx.exec(
            "UPDATE heads SET first_seen_at = first_seen_at WHERE repo = $1 AND sha = $2",
            &vals![repo, sha],
        )?;
        let mut taken: Vec<HostedJob> = Vec::new();
        for row in tx.query(
            "SELECT legs FROM hosted_runs WHERE repo = $1 AND sha = $2",
            &vals![repo, sha],
        )? {
            taken.extend(serde_json::from_str::<Vec<HostedJob>>(row.text("legs")?)?);
        }
        let mut free = legs.clone();
        free.retain(|leg| !taken.iter().any(|other| same_leg(other, leg)));
        if free.is_empty() {
            return Ok(());
        }
        if unrecognised(tx, repo, sha, workflow)? >= MAX_UNRECOGNISED {
            claimed = Claim::GaveUp;
            return Ok(());
        }
        let ids: Vec<Value> = free.iter().map(|leg| json!([leg.id, leg.leg])).collect();
        let rows = tx.query(
            "INSERT INTO hosted_runs (dispatch_key, repo, sha, workflow, legs, why, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING RETURNING id",
            &vals![
                format!("{repo}@{sha} {}", Value::from(ids)),
                repo,
                sha,
                workflow,
                serde_json::to_string(&free)?,
                why_text(why),
                app.clock.now()
            ],
        )?;
        if let Some(row) = rows.first() {
            // Written before the forge is asked, so that a start counts even if the server stops now.
            let starts = tx.query(
                "INSERT INTO hosted_starts (repo, sha, workflow, created_at) \
                 VALUES ($1, $2, $3, $4) RETURNING id",
                &vals![repo, sha, workflow, app.clock.now()],
            )?;
            claimed = Claim::New {
                row: row.int("id")?,
                start: starts.first().context("the start has no row")?.int("id")?,
                legs: free,
            };
        }
        Ok(())
    })?;
    Ok(claimed)
}

/// The `preci_legs` input: `{"<job>": [<leg>, …]}`. A job without a matrix has an empty list.
fn input(legs: &[HostedJob]) -> Value {
    let mut jobs = serde_json::Map::new();
    for leg in legs {
        let job = leg.id.split_once('/').map_or("", |(_, job)| job);
        let values = jobs
            .entry(job)
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut();
        if let (Some(values), Some(value)) = (values, &leg.leg) {
            values.push(value.clone());
        }
    }
    Value::Object(jobs)
}

/// Marks a run's result as compared. True for the one caller that did it first.
pub(crate) fn settle(tx: &dyn Store, row: i64, now: i64) -> Result<bool> {
    let changed = tx.exec(
        "UPDATE hosted_runs SET finished_at = $1 WHERE id = $2 AND finished_at IS NULL",
        &vals![now, row],
    )?;
    Ok(changed == 1)
}

/// The jobs of `run` that belong to one of its legs.
pub(crate) fn jobs_of(run: &HostedRun) -> impl Iterator<Item = (&HostedJob, &WorkflowJob)> {
    run.legs.iter().flat_map(|leg| {
        let jobs = run.jobs.iter().filter(move |job| job.name == leg.name);
        jobs.map(move |job| (leg, job))
    })
}

pub(crate) fn seconds(job: &WorkflowJob) -> i64 {
    match (job.started_at, job.completed_at) {
        (Some(from), Some(to)) => (to - from).max(0),
        _ => 0,
    }
}

/// Keeps how each leg ended and how long it took. A job that was run again replaces the first try.
fn record_jobs(app: &App, repo: &str, sha: &str, run: &HostedRun) -> Result<()> {
    let Some(run_id) = run.run_id else {
        return Ok(());
    };
    for (leg, job) in jobs_of(run) {
        let Some(conclusion) = &job.conclusion else {
            continue;
        };
        let value = leg_text(leg)?;
        app.store.exec(
            "INSERT INTO hosted_jobs (repo, sha, run_id, job, leg, conclusion, seconds, finished_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (repo, run_id, job, leg) DO UPDATE SET \
             conclusion = excluded.conclusion, seconds = excluded.seconds, \
             finished_at = excluded.finished_at",
            &vals![
                repo,
                sha,
                i64::try_from(run_id)?,
                &leg.id,
                value,
                conclusion,
                seconds(job),
                job.completed_at.unwrap_or_else(|| app.clock.now())
            ],
        )?;
    }
    Ok(())
}

/// The recorded jobs of a run, if one of them failed. Another repo can have a run with the same id.
fn failed_before(
    app: &App,
    repo: &str,
    legs: &[HostedJob],
    run_id: u64,
) -> Result<Option<Vec<WorkflowJob>>> {
    let mut jobs = Vec::new();
    for row in app.store.query(
        "SELECT job, leg, conclusion FROM hosted_jobs WHERE repo = $1 AND run_id = $2 ORDER BY id",
        &vals![repo, i64::try_from(run_id)?],
    )? {
        for leg in legs {
            if leg.id == row.text("job")? && leg_text(leg)? == row.text("leg")? {
                jobs.push(WorkflowJob {
                    name: leg.name.clone(),
                    conclusion: Some(row.text("conclusion")?.into()),
                    // The recorded time stays as it is.
                    started_at: None,
                    completed_at: None,
                });
            }
        }
    }
    let bad = |job: &WorkflowJob| {
        let how = job.conclusion.as_deref();
        matches!(how, Some("failure" | "timed_out"))
    };
    Ok(jobs.iter().any(bad).then_some(jobs))
}

/// How `hosted_jobs.leg` names a leg.
fn leg_text(leg: &HostedJob) -> Result<String> {
    Ok(match &leg.leg {
        Some(value) => serde_json::to_string(value)?,
        None => String::new(),
    })
}

fn forget(app: &App, row: i64) -> Result<()> {
    app.store
        .exec("DELETE FROM hosted_runs WHERE id = $1", &vals![row])?;
    Ok(())
}

/// Takes back a claim whose legs weren't started.
fn unclaim(app: &App, row: i64, start: i64) -> Result<()> {
    app.store.tx(&mut |tx| {
        tx.exec("DELETE FROM hosted_runs WHERE id = $1", &vals![row])?;
        tx.exec("DELETE FROM hosted_starts WHERE id = $1", &vals![start])?;
        Ok(())
    })
}

/// GitLab's webhook tells when a pipeline ends, and ours doesn't before we have said how its jobs
/// ended. So its jobs are looked at again and again.
fn watch(app: &App, forge: &dyn Forge, repo: &str, sha: &str) -> Result<()> {
    if forge.kind() == Kind::Gitlab {
        look_again(app, repo, sha, app.clock.now() + WATCH_SECONDS)?;
    }
    Ok(())
}

fn look_again(app: &App, repo: &str, sha: &str, at: i64) -> Result<()> {
    let job = Job::Evaluate {
        repo: repo.into(),
        sha: sha.into(),
    };
    app.jobs.push(app.store.as_ref(), job, at)
}

pub(crate) fn why_text(why: RanWhy) -> &'static str {
    match why {
        RanWhy::SpotCheck => "spot_check",
        RanWhy::Fallback => "fallback",
        RanWhy::Uncovered => "uncovered",
        RanWhy::Shadow => "shadow",
    }
}

fn why_from(text: &str) -> Result<RanWhy> {
    [
        RanWhy::SpotCheck,
        RanWhy::Fallback,
        RanWhy::Uncovered,
        RanWhy::Shadow,
    ]
    .into_iter()
    .find(|why| why_text(*why) == text)
    .with_context(|| format!("`{text}` isn't a reason for a hosted run"))
}

#[cfg(test)]
mod tests {
    use preci_core::config::Os;

    use super::*;
    use crate::testutil::test_app;

    fn leg(name: &str) -> HostedJob {
        HostedJob {
            id: "ci.yml/test".into(),
            leg: Some(name.into()),
            name: format!("test ({name})"),
            os: Os::Linux,
            toolchain: BTreeMap::new(),
            runner: String::new(),
        }
    }

    /// Two evaluations that saw different results want different legs of one workflow.
    #[test]
    fn overlapping_claims_share_no_leg() {
        let app = test_app();
        let claim = |sha: &str, legs: &[&str]| {
            let legs = legs.iter().map(|name| leg(name)).collect();
            match claim(&app, "r", sha, "ci.yml", RanWhy::Uncovered, legs).unwrap() {
                Claim::New { legs, .. } => Some(legs),
                Claim::Taken | Claim::GaveUp => None,
            }
        };
        assert_eq!(claim("a", &["one"]), Some(vec![leg("one")]));
        assert_eq!(claim("a", &["one", "two"]), Some(vec![leg("two")]));
        assert_eq!(claim("a", &["two", "one"]), None);
        assert_eq!(claim("b", &["one"]), Some(vec![leg("one")]));
    }
}
