//! Hosted minutes saved, counted so that they can only be too low.
//!
//! One row per hosted job leg and commit. A leg is `saved` when a verified run covered it and it
//! didn't run, `shadow` when stage `report` ran it anyway, and `ran` otherwise. A leg that ran is
//! never `saved` again. A saved leg is worth the median of that job's last 20 successful hosted runs,
//! rounded up to a whole minute, or nothing while there is no such run.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use axum::Router;
use preci_core::config::HostedJob;
use preci_core::policy::{PolicySet, Stage};
use preci_core::repo_name::RepoName;

use crate::app::App;
use crate::bundles;
use crate::vals;

/// Which hosted jobs a commit needed, and which ran.
#[derive(Debug, Clone, PartialEq)]
pub struct HeadOutcome {
    pub stage: Stage,
    pub covered: Vec<HostedJob>,
    pub ran: Vec<RanJob>,
    pub hosted: Vec<HostedJob>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RanJob {
    pub job: HostedJob,
    pub passed: bool,
    pub seconds: u32,
    pub why: RanWhy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RanWhy {
    SpotCheck,
    Fallback,
    Uncovered,
    Shadow,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Savings {
    pub minutes: u64,
    pub micro_usd: u64,
    pub shadow_minutes: u64,
    pub agreed: u32,
    pub compared: u32,
}

/// What a job leg is stored as: its id, and the matrix value as JSON or empty. The `job` and `leg`
/// columns of `hosted_jobs` use the same two texts.
type Leg = (String, String);

fn key(job: &HostedJob) -> Result<Leg> {
    let leg = match &job.leg {
        Some(value) => serde_json::to_string(value)?,
        None => String::new(),
    };
    Ok((job.id.clone(), leg))
}

struct Ran {
    passed: bool,
    shadow: bool,
}

/// Records what one commit ran and skipped. Calling it again for the same commit replaces what
/// wasn't run yet and never counts a leg twice.
///
/// Call it only for a commit whose covered jobs won't be run: a run that is still to be dispatched
/// isn't known here.
pub fn record(app: &App, repo: &str, sha: &str, outcome: &HeadOutcome) -> Result<()> {
    if outcome.stage == Stage::Draft {
        return Ok(());
    }
    let repo = full_name(repo)?;
    let report = outcome.stage == Stage::Report;

    let mut ran: BTreeMap<Leg, Ran> = BTreeMap::new();
    for job in &outcome.ran {
        let entry = ran.entry(key(&job.job)?).or_insert(Ran {
            passed: true,
            shadow: false,
        });
        entry.passed &= job.passed;
        entry.shadow |= report && job.why == RanWhy::Shadow;
    }

    let rates = rates(app)?;
    // The minutes and price of each covered leg that is saved, or would have been.
    let mut saved: BTreeMap<Leg, (i64, i64)> = BTreeMap::new();
    let mut shadow: BTreeMap<Leg, (i64, i64, bool)> = BTreeMap::new();
    for job in &outcome.covered {
        let leg = key(job)?;
        let run = ran.get(&leg);
        let counted = match run {
            Some(run) => run.shadow,
            // In stage `report` the hosted run is still to come.
            None => !report,
        };
        if !counted {
            continue;
        }
        let minutes = typical_minutes(app, &repo, &leg)?;
        let rate = rates.get(&job.runner).copied().unwrap_or(0);
        let price = minutes.saturating_mul(i64::from(rate));
        match run {
            Some(run) => shadow.insert(leg, (minutes, price, run.passed)).map(drop),
            None => saved.insert(leg, (minutes, price)).map(drop),
        };
    }

    let now = app.clock.now();
    app.store.tx(&mut |tx| {
        // A leg that an earlier outcome saved and this one doesn't is no longer saved.
        let earlier = tx.query(
            "SELECT job, leg FROM savings WHERE repo = $1 AND sha = $2 AND kind = 'saved'",
            &vals![&repo, sha],
        )?;
        let keep: BTreeSet<&Leg> = saved.keys().collect();
        for row in &earlier {
            let leg = (row.text("job")?.to_string(), row.text("leg")?.to_string());
            if !keep.contains(&leg) {
                tx.exec(
                    "DELETE FROM savings WHERE repo = $1 AND sha = $2 AND job = $3 AND leg = $4 \
                     AND kind = 'saved'",
                    &vals![&repo, sha, &leg.0, &leg.1],
                )?;
            }
        }
        for ((job, leg), (minutes, price)) in &saved {
            tx.exec(
                "INSERT INTO savings (repo, sha, job, leg, kind, minutes, micro_usd, recorded_at) \
                 VALUES ($1, $2, $3, $4, 'saved', $5, $6, $7) ON CONFLICT DO NOTHING",
                &vals![&repo, sha, job, leg, *minutes, *price, now],
            )?;
        }
        for ((job, leg), (minutes, price, passed)) in &shadow {
            // A disagreement stays one, even when a second hosted run passes.
            tx.exec(
                "INSERT INTO savings \
                 (repo, sha, job, leg, kind, minutes, micro_usd, agreed, recorded_at) \
                 VALUES ($1, $2, $3, $4, 'shadow', $5, $6, $7, $8) \
                 ON CONFLICT (repo, sha, job, leg) DO UPDATE SET kind = 'shadow', \
                 minutes = excluded.minutes, micro_usd = excluded.micro_usd, \
                 agreed = CASE WHEN savings.agreed = 0 THEN 0 ELSE excluded.agreed END",
                &vals![&repo, sha, job, leg, *minutes, *price, *passed, now],
            )?;
        }
        for leg in ran.keys().filter(|leg| !shadow.contains_key(*leg)) {
            tx.exec(
                "INSERT INTO savings (repo, sha, job, leg, kind, minutes, micro_usd, recorded_at) \
                 VALUES ($1, $2, $3, $4, 'ran', 0, 0, $5) \
                 ON CONFLICT (repo, sha, job, leg) DO UPDATE SET kind = 'ran', minutes = 0, \
                 micro_usd = 0 WHERE savings.kind = 'saved'",
                &vals![&repo, sha, &leg.0, &leg.1, now],
            )?;
        }
        Ok(())
    })
}

/// The totals since `since` (Unix seconds), for one repo or all of them.
pub fn summary(app: &App, repo: Option<&str>, since: i64) -> Result<Savings> {
    let repo = repo.map(full_name).transpose()?.unwrap_or_default();
    // A saved leg for which a hosted job turned up after all doesn't count.
    let rows = app.store.query(
        "SELECT \
         CAST(SUM(CASE WHEN kind = 'saved' THEN minutes ELSE 0 END) AS BIGINT) AS minutes, \
         CAST(SUM(CASE WHEN kind = 'saved' THEN micro_usd ELSE 0 END) AS BIGINT) AS micro_usd, \
         CAST(SUM(CASE WHEN kind = 'shadow' THEN minutes ELSE 0 END) AS BIGINT) AS shadow_minutes, \
         CAST(SUM(CASE WHEN kind = 'shadow' THEN agreed ELSE 0 END) AS BIGINT) AS agreed, \
         CAST(SUM(CASE WHEN kind = 'shadow' THEN 1 ELSE 0 END) AS BIGINT) AS compared \
         FROM savings WHERE recorded_at >= $1 AND ($2 = '' OR repo = $2) \
         AND (kind <> 'saved' OR NOT EXISTS (SELECT 1 FROM hosted_jobs AS h \
         WHERE h.repo = savings.repo AND h.sha = savings.sha AND h.job = savings.job \
         AND h.leg = savings.leg AND h.conclusion <> 'skipped'))",
        &vals![since, repo],
    )?;
    let row = rows.first().context("a sum has one row")?;
    let number = |column: &str| -> Result<u64> {
        Ok(u64::try_from(row.opt_int(column)?.unwrap_or(0)).unwrap_or(0))
    };
    Ok(Savings {
        minutes: number("minutes")?,
        micro_usd: number("micro_usd")?,
        shadow_minutes: number("shadow_minutes")?,
        agreed: u32::try_from(number("agreed")?).unwrap_or(u32::MAX),
        compared: u32::try_from(number("compared")?).unwrap_or(u32::MAX),
    })
}

fn full_name(repo: &str) -> Result<String> {
    Ok(RepoName::parse(repo)
        .with_context(|| format!("`{repo}` isn't a repo name"))?
        .to_string())
}

/// The org's price per minute by runner, in micro-USD. Empty without a readable policy, so that
/// nothing gets a price.
fn rates(app: &App) -> Result<BTreeMap<String, u32>> {
    Ok(bundles::latest(app)?
        .and_then(|bundle| PolicySet::from_files(&bundle.payload.files).ok())
        .map(|policy| policy.org.runner_rates)
        .unwrap_or_default())
}

/// How long a run of this leg usually takes, in billed minutes: the lower median of its last 20
/// successful runs. Failed and cancelled runs stop early or run into a time limit.
fn typical_minutes(app: &App, repo: &str, (job, leg): &Leg) -> Result<i64> {
    let rows = app.store.query(
        "SELECT seconds FROM hosted_jobs WHERE repo = $1 AND job = $2 AND leg = $3 \
         AND conclusion = 'success' ORDER BY finished_at DESC, id DESC LIMIT 20",
        &vals![repo, job, leg],
    )?;
    let mut seconds = rows
        .iter()
        .map(|row| row.int("seconds"))
        .collect::<Result<Vec<_>>>()?;
    seconds.sort_unstable();
    let Some(median) = seconds.get(seconds.len().saturating_sub(1) / 2) else {
        return Ok(0);
    };
    Ok(u64::try_from(*median).map_or(0, |seconds| seconds.div_ceil(60) as i64))
}

pub fn routes() -> Router<App> {
    Router::new()
}
