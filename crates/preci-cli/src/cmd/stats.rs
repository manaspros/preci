//! `preci stats`: what preci stopped and skipped in this repo, counted on this computer only.
//!
//! Only what preci saw happen is counted, one line per event in
//! `<config>/preci/stats/<repo>.jsonl`, apart from the saved runs, which are pruned. Hosted
//! minutes are an estimate and are shown only when the length of a job is known.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Args;
use preci_core::git::Repo;
use preci_core::repo_name::RepoName;
use preci_core::report::{CheckStatus, Novelty, RunReport, count_of};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::ci::gh::Gh;
use super::store::{fail, print_json};

#[derive(Args, Debug)]
pub struct StatsArgs {
    /// Only count the last this long, such as `30d` or `12h`.
    #[arg(long, value_name = "TIME")]
    pub since: Option<String>,
    /// Print the numbers as JSON.
    #[arg(long)]
    pub json: bool,
    /// Remember how long a hosted job usually takes, such as `test=8m` (repeatable).
    #[arg(long = "job", value_name = "NAME=TIME")]
    pub jobs: Vec<String>,
    /// Remember what your runner costs per minute, for the jobs given with `--job`, or for all.
    #[arg(long, value_name = "AMOUNT")]
    pub price: Option<f64>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Event {
    Run {
        at: u64,
        ran: usize,
        cached: usize,
        flaky: Vec<String>,
    },
    Blocked {
        at: u64,
        commit: String,
    },
}

impl Event {
    fn at(&self) -> u64 {
        match self {
            Event::Run { at, .. } | Event::Blocked { at, .. } => *at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    minutes: f64,
    #[serde(default)]
    price: Option<f64>,
}

/// What is known about the hosted side of one repo.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Hosted {
    /// Jobs the person added. They win over `from_gh`.
    added: BTreeMap<String, Job>,
    from_gh: BTreeMap<String, Job>,
    price: Option<f64>,
    public_repo: Option<bool>,
    asked_gh_at: u64,
}

/// How long the answer of `gh` about job lengths is used.
const ASK_AGAIN_AFTER: u64 = 24 * 60 * 60;

fn folder() -> Option<PathBuf> {
    Some(preci_agents::config_dir()?.join("preci").join("stats"))
}

/// The file of this repo, without its ending. `common_dir` is the repo's shared git folder.
fn file_of(common_dir: &Path) -> Option<PathBuf> {
    let real = common_dir
        .canonicalize()
        .unwrap_or_else(|_| common_dir.to_path_buf());
    let key = preci_core::hash::canonical_hash(&real.to_string_lossy());
    let key: String = key.chars().filter(char::is_ascii_alphanumeric).collect();
    Some(folder()?.join(&key[key.len().saturating_sub(16)..]))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Delete everything counted, for every repo.
pub(crate) fn forget() -> anyhow::Result<()> {
    let Some(folder) = folder() else {
        return Ok(());
    };
    match fs::remove_dir_all(folder) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Add one line. A count that cannot be written is lost, and never holds up a run.
fn record(common_dir: &Path, event: &Event) {
    if !preci_agents::settings::load_default().stats {
        return;
    }
    let Some(file) = file_of(common_dir).map(|f| f.with_extension("jsonl")) else {
        return;
    };
    let Ok(mut line) = serde_json::to_string(event) else {
        return;
    };
    line.push('\n');
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(file) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Count one finished local run. `run_dir` is `<git dir>/preci/runs/<id>`.
pub(crate) fn record_run(run_dir: &Path, report: &RunReport) {
    let Some(common_dir) = run_dir.ancestors().nth(3) else {
        return;
    };
    // A hosted run that `preci ci` saved did not run here.
    if report.id.0.starts_with("gh_") {
        return;
    }
    let ran = report
        .checks
        .iter()
        .filter(|c| {
            matches!(
                c.status,
                CheckStatus::Passed | CheckStatus::Failed | CheckStatus::TimedOut
            ) && !c.could_not_start()
                && c.not_checked().is_none()
        })
        .count();
    let cached = report
        .checks
        .iter()
        .filter(|c| c.status == CheckStatus::Cached)
        .count();
    let flaky = report
        .checks
        .iter()
        .flat_map(|c| &c.failures)
        .filter(|f| f.novelty == Novelty::Flaky)
        .map(|f| f.test_id.clone().unwrap_or_else(|| f.fingerprint.clone()))
        .collect();
    let event = Event::Run {
        at: now(),
        ran,
        cached,
        flaky,
    };
    record(common_dir, &event);
}

/// Count a push that a hook held back.
pub(crate) fn record_blocked(repo: &Repo, commit: &str) {
    let event = Event::Blocked {
        at: now(),
        commit: commit.to_string(),
    };
    record(&repo.common_dir, &event);
}

/// Ask `gh` how long the jobs of recent successful runs took, and whether the repo is public.
fn ask_gh(repo: &Repo, hosted: &mut Hosted) -> Result<(), String> {
    let name =
        RepoName::of_remote(repo, "origin").ok_or("the remote `origin` is not a repo on GitHub")?;
    let gh = Gh::new(repo, &name, "preci stats");
    let ask = |path: &str| gh.json(path).map_err(|e| gh.explain(&e));
    let about = ask("")?;
    hosted.public_repo = about["private"].as_bool().map(|private| !private);
    let runs = ask("actions/runs?status=success&per_page=10")?;
    let mut workflows = BTreeSet::new();
    let mut jobs = BTreeMap::new();
    let recent = runs["workflow_runs"].as_array().into_iter().flatten();
    for run in recent
        .filter(|r| matches!(r["event"].as_str(), Some("push" | "pull_request")))
        .filter(|r| workflows.insert(r["workflow_id"].as_u64()))
        .take(5)
    {
        let Some(id) = run["id"].as_u64() else {
            continue;
        };
        let answer = ask(&format!(
            "actions/runs/{id}/jobs?filter=latest&per_page=100"
        ))?;
        for job in answer["jobs"].as_array().into_iter().flatten() {
            let at = |key: &str| OffsetDateTime::parse(job[key].as_str()?, &Rfc3339).ok();
            let (Some("success"), Some(from), Some(to)) = (
                job["conclusion"].as_str(),
                at("started_at"),
                at("completed_at"),
            ) else {
                continue;
            };
            let minutes = (to - from).as_seconds_f64() / 60.0;
            let name = super::ci::clean_name(job["name"].as_str().unwrap_or_default());
            if minutes > 0.0 && !name.is_empty() {
                jobs.entry(name).or_insert(Job {
                    minutes,
                    price: None,
                });
            }
        }
    }
    hosted.from_gh = jobs;
    Ok(())
}

fn add_job(hosted: &mut Hosted, given: &str, price: Option<f64>) -> Result<(), String> {
    let wrong = || {
        format!(
            "--job wants NAME=TIME, such as test=8m (you gave \"{given}\"). Run `preci stats --job test=8m`."
        )
    };
    let (name, length) = given.split_once('=').ok_or_else(wrong)?;
    let length = humantime::parse_duration(length.trim()).map_err(|_| wrong())?;
    let name = name.trim();
    if name.is_empty() || length.is_zero() {
        return Err(wrong());
    }
    let job = Job {
        minutes: length.as_secs_f64() / 60.0,
        price,
    };
    hosted.added.insert(name.to_string(), job);
    Ok(())
}

fn round(value: f64, places: i32) -> f64 {
    let f = 10f64.powi(places);
    (value * f).round() / f
}

struct Numbers {
    counting_since: Option<u64>,
    blocked: usize,
    commits: usize,
    ran: usize,
    cached: usize,
    flaky: usize,
}

fn count(events: &[Event], from: u64) -> Numbers {
    let mut commits = BTreeSet::new();
    let mut flaky = BTreeSet::new();
    let mut n = Numbers {
        counting_since: events.iter().map(Event::at).min(),
        blocked: 0,
        commits: 0,
        ran: 0,
        cached: 0,
        flaky: 0,
    };
    for event in events.iter().filter(|e| e.at() >= from) {
        match event {
            Event::Run {
                ran,
                cached,
                flaky: tests,
                ..
            } => {
                n.ran += ran;
                n.cached += cached;
                flaky.extend(tests);
            }
            Event::Blocked { commit, .. } => {
                n.blocked += 1;
                commits.insert(commit);
            }
        }
    }
    n.commits = commits.len();
    n.flaky = flaky.len();
    n
}

const OFF: &str = "the part `stats` is off, so nothing was counted. Run `preci add stats`.";

pub fn stats(args: StatsArgs) -> i32 {
    let settings = preci_agents::settings::load_default();
    if !settings.stats {
        return fail(OFF);
    }
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => return fail(super::NOT_A_REPO.trim_start_matches("preci: ")),
        Err(e) => return fail(format!("{e:#}. Run `preci doctor`.")),
    };
    let from = match args.since.as_deref().map(humantime::parse_duration) {
        None => 0,
        Some(Ok(d)) => now().saturating_sub(d.as_secs()),
        Some(Err(_)) => {
            return fail("--since wants a time such as 30d or 12h. Run `preci stats --since 30d`.");
        }
    };
    let Some(file) = file_of(&repo.common_dir) else {
        return fail("preci could not find your config folder. Run `preci doctor`.");
    };
    let known = file.with_extension("json");
    let mut hosted: Hosted = fs::read(&known)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();

    if args.price.is_some_and(|p| !(p.is_finite() && p >= 0.0)) {
        return fail(
            "--price wants an amount per minute, such as 0.008. Run `preci stats --price 0.008`.",
        );
    }
    for given in &args.jobs {
        if let Err(e) = add_job(&mut hosted, given, args.price) {
            return fail(e);
        }
    }
    if args.jobs.is_empty() && args.price.is_some() {
        hosted.price = args.price;
    }
    let mut note = None;
    if settings.ci && now().saturating_sub(hosted.asked_gh_at) >= ASK_AGAIN_AFTER {
        match ask_gh(&repo, &mut hosted) {
            Ok(()) => hosted.asked_gh_at = now(),
            Err(e) => note = Some(format!("job lengths were not refreshed: {e}")),
        }
    }
    if let Some(dir) = known.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&hosted) {
        let _ = preci_core::atomic::write(&known, &bytes);
    }

    let events: Vec<Event> = fs::read_to_string(file.with_extension("jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let n = count(&events, from);

    let mut jobs = hosted.from_gh.clone();
    jobs.extend(hosted.added.clone());
    let minutes = (!jobs.is_empty())
        .then(|| n.commits as f64 * jobs.values().map(|j| j.minutes).sum::<f64>());
    // Money only when the price of every job is known, and never for a public repo.
    let money = minutes
        .filter(|_| hosted.public_repo != Some(true))
        .and_then(|_| {
            let round_cost: Option<f64> = jobs
                .values()
                .map(|j| j.price.or(hosted.price).map(|p| p * j.minutes))
                .sum();
            round_cost.map(|c| round(c * n.commits as f64, 6))
        });
    let minutes = minutes.map(|m| round(m, 1));
    let since = n
        .counting_since
        .and_then(|at| OffsetDateTime::from_unix_timestamp(i64::try_from(at).ok()?).ok())
        .map(|t| t.date().to_string());

    if args.json {
        let lengths: BTreeMap<&String, Value> = jobs
            .iter()
            .map(|(name, j)| {
                let from = if hosted.added.contains_key(name) {
                    "you"
                } else {
                    "gh"
                };
                (name, json!({"minutes": round(j.minutes, 1), "from": from}))
            })
            .collect();
        return print_json(&json!({
            "counting_since": since,
            "since": args.since,
            "pushes_blocked": n.blocked,
            "commits_blocked": n.commits,
            "checks_run": n.ran,
            "checks_cached": n.cached,
            "flaky_tests": n.flaky,
            "minutes_not_spent": minutes,
            "minutes_are": "estimated",
            "money": money,
            "public_repo": hosted.public_repo,
            "job_lengths": lengths,
            "note": note,
        }));
    }

    let window = args
        .since
        .as_deref()
        .map_or_else(String::new, |s| format!(", last {s}"));
    let started = since.map_or_else(
        || "nothing counted yet".to_string(),
        |d| format!("counting since {d}"),
    );
    println!("preci stats for this repo{window} ({started})");
    println!("Measured:");
    println!(
        "  {} blocked before CI ({})",
        count_of(n.blocked, "push attempt"),
        count_of(n.commits, "commit")
    );
    println!(
        "  {} run, {} taken from the cache",
        count_of(n.ran, "check"),
        n.cached
    );
    println!("  {} found", count_of(n.flaky, "flaky test"));
    match minutes {
        None => println!(
            "Hosted minutes not spent: not shown, preci does not know how long your CI jobs take. Run `preci stats --job \"test=8m\"`{}.",
            if settings.ci {
                ""
            } else {
                ", or `preci add ci` to read the lengths with gh"
            }
        ),
        Some(minutes) => {
            let each: Vec<String> = jobs
                .iter()
                .map(|(name, j)| format!("{name} {}m", round(j.minutes, 1)))
                .collect();
            println!("Estimate:");
            println!(
                "  {minutes} hosted minutes not spent: {} x the usual length of {}",
                count_of(n.commits, "blocked commit"),
                each.join(", ")
            );
            if hosted.public_repo == Some(true) {
                println!("  This repo is public, so hosted minutes cost nothing.");
            } else if let Some(money) = money {
                println!("  ${money:.2} at the price per minute you gave.");
            }
        }
    }
    if let Some(note) = note {
        println!("Note: {note}");
    }
    0
}
