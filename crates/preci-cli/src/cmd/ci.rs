//! `preci ci`: a failed hosted GitHub Actions run as the same digest a local run gives.
//!
//! Everything comes through the user's own `gh`. Job logs can come from a stranger's pull
//! request, so they are cleaned (`hosted_log`), marked as data, and nothing in them is ever run
//! or suggested as a command: the command shown is one of this repo's own checks.

pub(crate) mod gh;
mod hosted_log;
mod report;

use preci_core::proc::{Held, Input};
use std::cell::Cell;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use clap::Args;
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::repo_name::RepoName;
use preci_core::report::RunReport;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use self::gh::{Gh, GhError};
pub(crate) use self::hosted_log::clean_name;
use super::store::{fail, print_json};
use crate::hosted_mark::{self, Mark};

#[derive(Args, Debug)]
pub struct CiArgs {
    /// A run id, a pull request number, or a URL of either. Nothing: the current branch.
    pub target: Option<String>,
    /// Wait until the runs have finished and print one line.
    #[arg(long)]
    pub wait: bool,
    /// How long `--wait` waits, such as `10m` (default 30m).
    #[arg(long, value_name = "TIME", requires = "wait")]
    pub timeout: Option<String>,
    /// Print the result as JSON.
    #[arg(long, conflicts_with = "wait")]
    pub json: bool,
}

/// What the command line or an agent asked about.
enum Target {
    Run(u64),
    Pr(u64),
    /// The branch that is checked out, and its commit.
    Branch {
        name: String,
        head: String,
    },
}

/// Numbers from here on are run ids. GitHub's run ids have ten digits and more; no repo has a
/// hundred million pull requests.
const FIRST_RUN_ID: u64 = 100_000_000;

fn parse_target(text: Option<&str>, repo: &Repo) -> Result<Target, String> {
    let Some(text) = text else {
        let Some(name) = repo.current_branch().ok().flatten() else {
            return Err("you are not on a branch. Run `preci ci <pull request number>`.".into());
        };
        let head = repo
            .head()
            .map_err(|_| "this branch has no commit yet. Run `git commit`.")?;
        return Ok(Target::Branch { name, head });
    };
    let wrong = || {
        format!(
            "`{text}` is not a run id, a pull request number or a URL of one. Run `preci ci` for this branch."
        )
    };
    let number = |t: &str| t.split(['/', '?', '#']).next().and_then(|n| n.parse().ok());
    if let Some((_, rest)) = text.split_once("/actions/runs/") {
        return number(rest).map(Target::Run).ok_or_else(wrong);
    }
    if let Some((_, rest)) = text.split_once("/pull/") {
        return number(rest).map(Target::Pr).ok_or_else(wrong);
    }
    match text.trim_start_matches('#').parse::<u64>() {
        Ok(n) if n >= FIRST_RUN_ID => Ok(Target::Run(n)),
        Ok(n) if n > 0 => Ok(Target::Pr(n)),
        _ => Err(wrong()),
    }
}

/// One workflow run, as much as is used of it.
#[derive(Debug, Clone)]
struct Run {
    id: u64,
    attempt: u64,
    workflow: String,
    workflow_id: u64,
    sha: String,
    branch: String,
    status: String,
    conclusion: String,
    /// The check suite that GitHub made for it.
    suite: Option<u64>,
    created: Option<OffsetDateTime>,
}

impl Run {
    fn of(v: &Value) -> Option<Run> {
        let text = |key: &str| hosted_log::clean_name(v[key].as_str().unwrap_or_default());
        Some(Run {
            id: v["id"].as_u64()?,
            attempt: v["run_attempt"].as_u64().unwrap_or(1),
            workflow: text("name"),
            workflow_id: v["workflow_id"].as_u64().unwrap_or(0),
            sha: text("head_sha"),
            branch: text("head_branch"),
            status: text("status"),
            conclusion: text("conclusion"),
            suite: v["check_suite_id"].as_u64(),
            created: OffsetDateTime::parse(v["created_at"].as_str().unwrap_or_default(), &Rfc3339)
                .ok(),
        })
    }

    fn pending(&self) -> bool {
        self.status != "completed"
    }

    fn failed(&self) -> bool {
        !self.pending() && !matches!(self.conclusion.as_str(), "success" | "neutral" | "skipped")
    }
}

/// The runs asked about.
#[derive(Default)]
struct Runs {
    all: Vec<Run>,
    /// Set when there are more than were read. It ends with the command that lists them.
    unread: Option<String>,
    /// The commit is not on GitHub, so no run will ever come. It ends with the next command.
    not_pushed: Option<String>,
    /// The listed runs are done and none failed, but this is still missing.
    missing: Option<String>,
    /// GitHub did not say whether runs are missing.
    unsure: bool,
    /// The answer when runs that GitHub doesn't list are over and none of them passed.
    ended: Option<Answer>,
    /// Jobs were skipped because a mark says that preci checked the commit.
    claim: Option<Claim>,
    /// The commit whose runs these are, if a commit was asked about.
    sha: String,
}

/// The workflow runs that GitHub has a check suite for, but doesn't list.
#[derive(Default)]
struct Unlisted {
    going: usize,
    failed: usize,
    /// Over without a result, such as cancelled or given up by GitHub.
    ended: usize,
}

/// What the mark of a commit says about a run of preci, when hosted jobs were skipped for it.
struct Claim {
    /// Empty when the mark names no run.
    id: String,
    /// The run is here, and it is a reason to mark the commit.
    vouched: bool,
}

/// GitHub makes the runs of one push one after the other, within seconds. A run younger than this
/// may not be the only one.
const SETTLED: Duration = Duration::from_secs(30);

/// Said with a pass when [`Runs::unsure`].
const UNSURE: &str = "; preci could not see whether GitHub has more runs, because your `gh` login may not read checks";

/// What the runs of a target say, before any log is read.
enum State {
    NoRuns,
    /// Some are not finished and none has failed yet.
    Pending(usize),
    Passed,
    /// Every run was skipped: nothing was checked.
    NothingRan,
    Failed,
}

fn state(runs: &[Run]) -> State {
    let pending = runs.iter().filter(|r| r.pending()).count();
    if runs.is_empty() {
        State::NoRuns
    } else if runs.iter().any(Run::failed) {
        State::Failed
    } else if pending > 0 {
        State::Pending(pending)
    } else if runs.iter().all(|r| r.conclusion == "skipped") {
        State::NothingRan
    } else {
        State::Passed
    }
}

/// The repo on GitHub, the `gh` to ask about it, and what was asked.
struct Ci<'a> {
    repo: &'a Repo,
    gh: Gh,
    target: Target,
    /// The command that asks the same again, for messages.
    again: String,
    /// GitHub has the commit of the branch.
    pushed: Cell<bool>,
}

impl<'a> Ci<'a> {
    fn open(repo: &'a Repo, target: Option<&str>) -> Result<Ci<'a>, String> {
        let name = RepoName::of_remote(repo, "origin").ok_or(
            "the remote `origin` is not a repo on GitHub, so there is no hosted run to read. Run `git remote -v` to check it.",
        )?;
        let parsed = parse_target(target, repo)?;
        let again = match target {
            Some(_) => match &parsed {
                Target::Run(n) | Target::Pr(n) => format!("preci ci {n}"),
                Target::Branch { .. } => "preci ci".into(),
            },
            None => "preci ci".into(),
        };
        Ok(Ci {
            repo,
            gh: Gh::new(repo, &name, &again),
            target: parsed,
            again,
            pushed: Cell::new(false),
        })
    }

    fn what(&self) -> String {
        match &self.target {
            Target::Run(id) => format!("run {id}"),
            Target::Pr(n) => format!("pull request {n}"),
            Target::Branch { name, head } => {
                let name = hosted_log::clean_name(name);
                format!("branch {name} (commit {})", short(head))
            }
        }
    }

    /// The runs asked about. For a pull request all those of its newest commit, and for a branch
    /// those of the commit that is checked out: right after a push GitHub still lists only the
    /// runs of the one before.
    fn runs(&self) -> Result<Runs, GhError> {
        let mut runs = self.listed()?;
        // Otherwise the answer is no pass anyway.
        if matches!(state(&runs.all), State::Passed | State::NothingRan)
            && runs.unread.is_none()
            && runs.missing.is_none()
            && runs.ended.is_none()
        {
            runs.claim = self.claim(&runs.all)?;
        }
        Ok(runs)
    }

    /// Set when the commit of `runs` has a mark and jobs were skipped.
    fn claim(&self, runs: &[Run]) -> Result<Option<Claim>, GhError> {
        let sha = match &self.target {
            Target::Branch { head, .. } => head,
            _ => runs.first().map_or("", |run| run.sha.as_str()),
        };
        if !is_sha(sha) {
            return Ok(None);
        }
        // This clone doesn't have every commit, such as those of someone else's pull request.
        let here = self.repo.commit_of(sha).is_ok_and(|c| c.is_some());
        // In doubt the jobs are looked at.
        if !hosted_mark::asks(self.repo, if here { sha } else { "HEAD" }).unwrap_or(true)
            || !self.skipped_jobs(runs)?
        {
            return Ok(None);
        }
        if let Some(mark) = Mark::last(self.repo).filter(|mark| mark.commit == sha) {
            return Ok(Some(Claim {
                id: mark.run,
                vouched: true,
            }));
        }
        let mark = preci_discover::skip::variable(sha);
        let id = match self.gh.json(&format!("actions/variables/{mark}")) {
            Ok(mark) => {
                let value = hosted_log::clean_name(mark["value"].as_str().unwrap_or_default());
                let id = value.split_whitespace().find(|word| {
                    // It names a folder below, and anyone may have written it.
                    let hex = word.strip_prefix("r_").unwrap_or_default();
                    !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
                });
                id.filter(|id| id.len() <= 40)
                    .unwrap_or_default()
                    .to_string()
            }
            Err(GhError::NotFound) => return Ok(None),
            Err(GhError::NoRight) => String::new(),
            Err(e) => return Err(e),
        };
        let vouched = self.vouches(&id, sha);
        Ok(Some(Claim { id, vouched }))
    }

    /// Whether a job was skipped that no other run of the same workflow ran. Signoff skips jobs, and
    /// a run with a skipped job and a passed one is a success. True when GitHub doesn't tell.
    fn skipped_jobs(&self, runs: &[Run]) -> Result<bool, GhError> {
        let mut ran = HashSet::new();
        let mut skipped = Vec::new();
        for run in runs {
            let path = format!("actions/runs/{}/jobs?filter=latest", run.id);
            let jobs = match self.gh.list(&path, "jobs") {
                Ok(jobs) if jobs.unread_of.is_none() && !jobs.items.is_empty() => jobs.items,
                Ok(_) | Err(GhError::NotFound | GhError::NoRight | GhError::Gone) => {
                    return Ok(true);
                }
                Err(e) => return Err(e),
            };
            for job in &jobs {
                let name = job["name"].as_str().unwrap_or_default().to_string();
                match job["conclusion"].as_str() {
                    Some("success") => {
                        ran.insert((run.workflow_id, name));
                    }
                    Some("skipped") | None => skipped.push((run.workflow_id, name)),
                    Some(_) => {}
                }
            }
        }
        Ok(skipped.iter().any(|job| !ran.contains(job)))
    }

    fn listed(&self) -> Result<Runs, GhError> {
        match &self.target {
            Target::Run(id) => {
                let v = self.gh.json(&format!("actions/runs/{id}"))?;
                Ok(Runs {
                    all: Run::of(&v).into_iter().collect(),
                    ..Runs::default()
                })
            }
            Target::Pr(n) => {
                let pr = self.gh.json(&format!("pulls/{n}"))?;
                let sha = pr["head"]["sha"].as_str().unwrap_or_default();
                if !is_sha(sha) {
                    return Err(GhError::Other(format!(
                        "pull request {n} has no head commit"
                    )));
                }
                self.runs_of_commit(sha)
            }
            Target::Branch { name, head } => {
                if self.is_pushed(head)? {
                    return self.runs_of_commit(head);
                }
                Ok(Runs {
                    not_pushed: Some(self.not_pushed(name, head)),
                    ..Runs::default()
                })
            }
        }
    }

    fn is_pushed(&self, head: &str) -> Result<bool, GhError> {
        if !self.pushed.get() {
            self.pushed
                .set(self.is_on_remote(head) || self.is_known(head)?);
        }
        Ok(self.pushed.get())
    }

    /// Whether a branch of `origin` had the commit when git last talked to it.
    fn is_on_remote(&self, head: &str) -> bool {
        let mut git = self.repo.command();
        git.args(["for-each-ref", "--count=1", "--contains", head])
            .arg("refs/remotes/origin");
        git.held_output(Input::Nothing)
            .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
    }

    /// Whether GitHub has the commit. Not every clone keeps a note of what it pushed.
    fn is_known(&self, head: &str) -> Result<bool, GhError> {
        match self.gh.json(&format!("commits/{head}")) {
            Ok(_) => Ok(true),
            Err(GhError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn not_pushed(&self, branch: &str, head: &str) -> String {
        // Newest first. Only a hint, so it does not matter when GitHub gives no answer.
        let newest = self
            .gh
            .json(&format!(
                "actions/runs?branch={}&per_page=1",
                encode(branch)
            ))
            .ok()
            .and_then(|v| Run::of(v["workflow_runs"].get(0)?))
            .filter(|run| is_sha(&run.sha))
            .map(|run| {
                format!(
                    " The newest run of the branch is of commit {}, not your HEAD: `preci ci {}` shows it.",
                    short(&run.sha),
                    run.id
                )
            })
            .unwrap_or_default();
        format!(
            "commit {} is not on GitHub, so there is no hosted result for it.{newest} Run `git push`, then `preci ci --wait`.",
            short(head)
        )
    }

    fn runs_of_commit(&self, sha: &str) -> Result<Runs, GhError> {
        let listed = self
            .gh
            .list(&format!("actions/runs?head_sha={sha}"), "workflow_runs")?;
        let all: Vec<Run> = listed.items.iter().filter_map(Run::of).collect();
        let unread = listed.unread_of.map(|total| {
            format!(
                "only {} of {total} runs of commit {} were read, so this is not a pass. See them all with `gh run list --commit {sha} --limit {total}`.",
                all.len(),
                short(sha)
            )
        });
        let mut runs = Runs {
            all,
            unread,
            sha: sha.to_string(),
            ..Runs::default()
        };
        // Otherwise the answer is no pass anyway.
        if matches!(state(&runs.all), State::Passed | State::NothingRan) {
            match self.unlisted(sha, &runs.all) {
                Ok(Unlisted { failed: n, .. }) if n > 0 => {
                    let text = format!(
                        "preci ✗ hosted CI failed for {}: {} failed that GitHub doesn't list. Run `{}`.",
                        self.what(),
                        preci_core::report::count_of(n, "workflow run"),
                        self.gh.command(&format!("commits/{sha}/check-suites"))
                    );
                    runs.ended = Some(Answer::say("failed", 1, text));
                }
                Ok(Unlisted {
                    going: 0, ended: n, ..
                }) if n > 0 => {
                    let text = format!(
                        "preci: no result for {}: {} ended without one, such as cancelled, and GitHub doesn't list it as a run. Look at `conclusion` in the answer of `{}`.",
                        self.what(),
                        preci_core::report::count_of(n, "workflow run"),
                        self.gh.command(&format!("commits/{sha}/check-suites"))
                    );
                    runs.ended = Some(Answer::say("no_result", 3, text));
                }
                Ok(Unlisted { going: 0, .. }) => runs.missing = young(&runs.all),
                Ok(Unlisted { going: n, .. }) => {
                    runs.missing = Some(format!(
                        "GitHub has {} of this commit without a result yet",
                        preci_core::report::count_of(n, "more workflow run")
                    ));
                }
                Err(GhError::NotFound | GhError::NoRight) => {
                    runs.missing = young(&runs.all);
                    runs.unsure = true;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(runs)
    }

    /// GitHub has begun a run for `sha`, of which it lists none yet.
    fn run_is_coming(&self, sha: &str) -> bool {
        self.unlisted(sha, &[])
            .is_ok_and(|n| n.going + n.failed > 0)
    }

    /// The workflow runs that GitHub has begun for `sha` and that are not in `runs`. It makes a
    /// check suite for each, and the list of runs can lag behind.
    fn unlisted(&self, sha: &str, runs: &[Run]) -> Result<Unlisted, GhError> {
        let listed: HashSet<u64> = runs.iter().filter_map(|r| r.suite).collect();
        let suites = self
            .gh
            .list(&format!("commits/{sha}/check-suites"), "check_suites")?;
        let mut unlisted = Unlisted::default();
        for suite in &suites.items {
            // Other apps get a suite for every commit, also when they never report.
            if suite["app"]["slug"] != "github-actions"
                || suite["id"].as_u64().is_some_and(|id| listed.contains(&id))
            {
                continue;
            }
            match (suite["status"].as_str(), suite["conclusion"].as_str()) {
                (_, Some("success" | "neutral" | "skipped")) => {}
                (_, Some("failure" | "timed_out" | "startup_failure")) => unlisted.failed += 1,
                (Some("completed"), _) => unlisted.ended += 1,
                _ => unlisted.going += 1,
            }
        }
        Ok(unlisted)
    }

    /// The answer when hosted CI skipped every run, and the commit has no mark.
    fn nothing_ran(&self) -> Answer {
        let text = format!(
            "preci - every hosted run for {} was skipped, so nothing was checked. Run `preci run` to check here.",
            self.what()
        );
        Answer::say("nothing_ran", 1, text)
    }

    /// The answer when hosted jobs were skipped for the mark of the commit. The other jobs of
    /// `runs` passed.
    fn claimed(&self, claim: &Claim, runs: &[Run], unsure: bool) -> Answer {
        let (what, id) = (self.what(), &claim.id);
        let all = matches!(state(runs), State::NothingRan);
        if claim.vouched {
            let unsure = if unsure { UNSURE } else { "" };
            let skipped = match all {
                true => format!("hosted CI skipped {what}"),
                false => format!(
                    "hosted CI passed: {} for {what}. It skipped jobs",
                    preci_core::report::count_of(runs.len(), "run")
                ),
            };
            let text = format!(
                "preci ✓ {skipped}, because preci checked this commit here (run {id}){unsure}. To see that run: `preci digest {id}`."
            );
            return Answer::say("checked_here", 0, text);
        }
        let of = if all { "" } else { "jobs of " };
        let (run, which) = match id.is_empty() {
            true => (String::new(), ""),
            false => (format!(" (run {id})"), " with that id"),
        };
        let text = format!(
            "preci: hosted CI skipped {of}{what}, because a mark on GitHub says that preci checked it{run}. This computer has no green run{which} for these files, so it can't confirm that. To check here, run `preci run`."
        );
        Answer::say("unconfirmed", 3, text)
    }

    /// Whether run `id` was made on this computer, was green, and is about exactly the files of
    /// commit `sha`.
    fn vouches(&self, id: &str, sha: &str) -> bool {
        let report = PreciPaths::for_repo(self.repo)
            .runs
            .join(id)
            .join("report.json");
        let report = std::fs::read(report)
            .ok()
            .and_then(|text| serde_json::from_slice::<RunReport>(&text).ok());
        let Some(report) = report.filter(preci_agents::signoff::is_green) else {
            return false;
        };
        let other = preci_agents::signoff::other_files(self.repo, &report, sha);
        matches!(other, Ok(None))
    }

    /// The message when GitHub gave no answer. Exit code 1 also means that hosted CI failed, so the
    /// text says that this is something else.
    fn unknown(&self, error: &GhError) -> String {
        format!(
            "this says nothing about hosted CI, only that preci could not read it: {}",
            self.gh.explain(error)
        )
    }
}

fn young(runs: &[Run]) -> Option<String> {
    let now = OffsetDateTime::now_utc();
    // The clock here can be a little behind GitHub's.
    let young = |at: OffsetDateTime| (now - at).unsigned_abs() < SETTLED;
    runs.iter().filter_map(|r| r.created).any(young).then(|| {
        format!(
            "the newest run began less than {} seconds ago, and GitHub may still add others",
            SETTLED.as_secs()
        )
    })
}

fn is_sha(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_hexdigit())
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// A branch name inside a query string.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'/' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The answer to one question about hosted runs.
pub(crate) struct Answer {
    pub text: String,
    pub code: i32,
    json: Value,
}

impl Answer {
    fn say(state: &str, code: i32, text: String) -> Answer {
        Answer {
            json: json!({"state": state, "message": text}),
            text,
            code,
        }
    }
}

/// Look once. `Err` is a message that ends with the next command.
pub(crate) fn look(repo: &Repo, target: Option<&str>) -> Result<Answer, String> {
    let ci = Ci::open(repo, target)?;
    let Runs {
        all: runs,
        unread,
        not_pushed,
        missing,
        unsure,
        ended,
        claim,
        ..
    } = ci.runs().map_err(|e| ci.unknown(&e))?;
    if let Some(why) = not_pushed {
        return Ok(Answer::say("not_pushed", 3, format!("preci: {why}")));
    }
    let what = ci.what();
    if let Some(answer) = ended {
        return Ok(answer);
    }
    if let Some(claim) = claim {
        return Ok(ci.claimed(&claim, &runs, unsure));
    }
    let count = |n: usize| preci_core::report::count_of(n, "run");
    let state = state(&runs);
    if let Some(note) = &unread
        && !matches!(state, State::Failed)
    {
        return Ok(Answer::say(
            "incomplete",
            3,
            format!("preci: {what}: {note}"),
        ));
    }
    if let Some(missing) = missing {
        return Ok(Answer::say(
            "running",
            3,
            format!(
                "preci: still going: {} for {what} finished, but {missing}. Run `{} --wait`.",
                count(runs.len()),
                ci.again
            ),
        ));
    }
    Ok(match state {
        State::NoRuns => Answer::say(
            "no_runs",
            1,
            format!(
                "preci - no hosted runs for {what}, so nothing was checked there. If you just pushed, run `preci ci --wait`."
            ),
        ),
        State::Pending(n) => Answer::say(
            "running",
            3,
            format!(
                "preci: still going: {n} of {} for {what} not finished, none failed yet. Run `{} --wait`.",
                count(runs.len()),
                ci.again
            ),
        ),
        State::NothingRan => ci.nothing_ran(),
        State::Passed => {
            let mut text = format!("preci ✓ hosted CI passed: {} for {what}", count(runs.len()));
            if unsure {
                text.push_str(UNSURE);
            }
            Answer::say("passed", 0, text)
        }
        State::Failed => report::digest(&ci, &runs, unread)?,
    })
}

/// GitHub makes the runs of a push within seconds. After this long without any, a wait ends:
/// perhaps no workflow runs for the commit, because of a `paths` filter or `[skip ci]`. Long enough
/// for a slow moment of GitHub, and short beside the 30 minutes that an agent would lose.
const NO_RUN_COMES: Duration = Duration::from_secs(120);

fn no_run_comes() -> Duration {
    test_millis("PRECI_TEST_CI_NO_RUN_MS").unwrap_or(NO_RUN_COMES)
}

fn test_millis(name: &str) -> Option<Duration> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let ms = std::env::var(name).ok()?.parse().ok()?;
    Some(Duration::from_millis(ms))
}

/// How long `--wait` waits without `--timeout`.
const DEFAULT_WAIT: Duration = Duration::from_secs(30 * 60);
/// Between two questions: this at first, half as much again each time, never more than the cap.
const FIRST_PAUSE: Duration = Duration::from_secs(10);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

fn first_pause() -> Duration {
    test_millis("PRECI_TEST_CI_POLL_MS").unwrap_or(FIRST_PAUSE)
}

/// Wait for the runs to finish. The answer is one line.
fn wait(repo: &Repo, target: Option<&str>, limit: Duration) -> Result<Answer, String> {
    let ci = Ci::open(repo, target)?;
    let started = Instant::now();
    let mut pause = first_pause();
    let mut none_since: Option<Instant> = None;
    loop {
        let found = match ci.runs() {
            Ok(found) => found,
            // Such as a lost connection: nothing that waiting can't mend.
            Err(e @ (GhError::Other(_) | GhError::RateLimited)) => {
                let limited = matches!(e, GhError::RateLimited);
                let nap = if limited { ci.gh.refused_for() } else { pause };
                let left = limit.saturating_sub(started.elapsed());
                if left.is_zero() || limited && nap > left {
                    let secs = started.elapsed().as_secs();
                    return Ok(no_answer(&ci, &e, secs, limited.then_some(nap)));
                }
                std::thread::sleep(nap.min(left));
                pause = (pause * 3 / 2).min(LONGEST_PAUSE);
                continue;
            }
            Err(e) => return Err(ci.unknown(&e)),
        };
        let Runs {
            all: runs,
            unread,
            not_pushed,
            missing,
            unsure,
            ended,
            claim,
            sha,
        } = found;
        if let Some(why) = not_pushed {
            return Ok(Answer::say("not_pushed", 3, format!("preci: {why}")));
        }
        if let Some(answer) = ended {
            return Ok(answer);
        }
        if let Some(claim) = claim {
            return Ok(ci.claimed(&claim, &runs, unsure));
        }
        let none = runs.is_empty() && unread.is_none();
        let pending = runs.iter().any(Run::pending);
        let given_up = none
            && none_since.get_or_insert_with(Instant::now).elapsed() >= no_run_comes()
            && !ci.run_is_coming(&sha);
        if !given_up && (none || pending || missing.is_some()) {
            let left = limit.saturating_sub(started.elapsed());
            if !left.is_zero() {
                std::thread::sleep(pause.min(left));
                pause = (pause * 3 / 2).min(LONGEST_PAUSE);
                continue;
            }
        }
        let secs = started.elapsed().as_secs();
        let what = ci.what();
        return Ok(if let Some(bad) = runs.iter().find(|r| r.failed()) {
            let text = format!(
                "preci ✗ hosted CI failed for {what}: {} ({}). See why with `preci ci {}`.",
                bad.workflow, bad.conclusion, bad.id
            );
            Answer::say("failed", 1, text)
        } else if none {
            let hope = match given_up {
                true => String::new(),
                false => format!("wait longer with `{} --wait`, or ", ci.again),
            };
            let text = format!(
                "preci: GitHub has no run for {what} after {secs}s, so there is no result. Perhaps no workflow runs for this commit (a `paths` filter, `[skip ci]`): {hope}check it here with `preci run`."
            );
            Answer::say("no_runs", 3, text)
        } else if let Some(missing) = missing {
            let text = format!(
                "preci: still going after {secs}s for {what}, so there is no result: {missing}. Run `{} --wait`.",
                ci.again
            );
            Answer::say("running", 3, text)
        } else if pending {
            let text = format!(
                "preci: still going after {secs}s for {what}, so there is no result. Run `{} --wait`.",
                ci.again
            );
            Answer::say("running", 3, text)
        } else if let Some(note) = unread {
            Answer::say("incomplete", 3, format!("preci: {what}: {note}"))
        } else if matches!(state(&runs), State::NothingRan) {
            ci.nothing_ran()
        } else {
            let text = format!(
                "preci ✓ hosted CI passed: {} for {what} ({secs}s){}",
                preci_core::report::count_of(runs.len(), "run"),
                if unsure { UNSURE } else { "" }
            );
            Answer::say("passed", 0, text)
        });
    }
}

/// The end of a wait in which GitHub's last answer was an error. `refused`: how long it refuses to
/// answer.
fn no_answer(ci: &Ci<'_>, error: &GhError, secs: u64, refused: Option<Duration>) -> Answer {
    let what = ci.what();
    let text = match (refused, error) {
        (Some(refused), _) => {
            let until = OffsetDateTime::now_utc() + refused;
            format!(
                "preci: no result for {what}: GitHub answers no more questions of your login until {:02}:{:02} UTC, in {} minutes. Then run `{} --wait`.",
                until.hour(),
                until.minute(),
                refused.as_secs().div_ceil(60),
                ci.again
            )
        }
        (None, GhError::Other(why)) => format!(
            "preci: no result for {what} after {secs}s, because GitHub gave no answer: {}. Run `{} --wait`.",
            why.trim_end_matches('.'),
            ci.again
        ),
        (None, _) => format!("preci: no result for {what}. Run `{} --wait`.", ci.again),
    };
    Answer::say("no_answer", 3, text)
}

const OFF: &str = "the part `ci` is off, so preci does not read hosted runs. Run `preci add ci`.";

pub(crate) fn is_on() -> bool {
    preci_agents::settings::load_default().ci
}

/// The digest for an agent (MCP).
pub(crate) fn for_agent(repo: &Repo, target: Option<&str>) -> Result<String, String> {
    look(repo, target)
        .map(|a| a.text)
        .map_err(|e| format!("preci: {e}"))
}

pub fn ci(args: CiArgs) -> i32 {
    if !is_on() {
        return fail(OFF);
    }
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => return fail(super::NOT_A_REPO.trim_start_matches("preci: ")),
        Err(e) => return fail(super::with_doctor(&e)),
    };
    let limit = match args.timeout.as_deref().map(humantime::parse_duration) {
        None => DEFAULT_WAIT,
        Some(Ok(d)) => d,
        Some(Err(_)) => {
            return fail("--timeout wants a time such as 90s or 10m. Run `preci ci --wait`.");
        }
    };
    let target = args.target.as_deref();
    let answer = if args.wait {
        wait(&repo, target, limit)
    } else {
        look(&repo, target)
    };
    match answer {
        Ok(a) if args.json => {
            print_json(&a.json);
            a.code
        }
        Ok(a) => {
            println!("{}", a.text);
            a.code
        }
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(status: &str, conclusion: &str) -> Run {
        Run::of(&json!({"id": 1, "status": status, "conclusion": conclusion})).unwrap()
    }

    #[test]
    fn nothing_unfinished_or_skipped_is_a_pass() {
        assert!(matches!(state(&[]), State::NoRuns));
        assert!(matches!(state(&[run("queued", "")]), State::Pending(1)));
        assert!(matches!(
            state(&[run("completed", "skipped")]),
            State::NothingRan
        ));
        for bad in [
            "failure",
            "cancelled",
            "timed_out",
            "startup_failure",
            "action_required",
        ] {
            assert!(
                matches!(state(&[run("completed", bad)]), State::Failed),
                "{bad}"
            );
        }
        let both = [run("completed", "success"), run("completed", "skipped")];
        assert!(matches!(state(&both), State::Passed));
    }
}
