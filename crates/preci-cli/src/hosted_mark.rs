//! Before a push: tell GitHub which hosted jobs already passed here, so that it skips exactly
//! those.
//!
//! The mark is a repo variable for the commit, and `preci hosted` put a condition that looks it up
//! into the workflow file. The commit isn't changed. Whatever goes wrong here, the push goes ahead
//! and GitHub runs everything: a job is only ever skipped for a check that passed on exactly the
//! files that are pushed.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use preci_agents::signoff::{is_pushed, other_files};
use preci_core::config::{Config, Os, PullRequests};
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::proc::command;
use preci_core::repo_name::RepoName;
use preci_core::report::{CheckResult, CheckStatus, RunReport, SkipReason, name_some};
use preci_discover::skip::{self, Event, Now, VARIABLE, Verdict};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::cmd::ci::gh::{Gh, GhError};

/// A push doesn't wait longer, for GitHub and for git together.
const LIMIT: Duration = Duration::from_secs(5);
/// A mark that is older has done its work: the run of its push started long ago.
const KEEP: time::Duration = time::Duration::days(3);
/// GitHub allows 500 variables for a repo, and the repo needs some of its own.
const MOST: usize = 300;

/// The last mark that this clone set.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Mark {
    pub commit: String,
    pub branch: String,
    /// The local run that it stands for.
    pub run: String,
    /// The jobs that GitHub skips, such as `ci.yml/test`.
    pub skipped: Vec<String>,
    /// GitHub skips them for a pull request, too.
    #[serde(default)]
    pub pulls: bool,
}

impl Mark {
    fn file(repo: &Repo) -> PathBuf {
        PreciPaths::for_repo(repo).state.join("hosted-mark.json")
    }

    pub fn last(repo: &Repo) -> Option<Mark> {
        serde_json::from_slice(&std::fs::read(Mark::file(repo)).ok()?).ok()
    }
}

/// The system this computer has.
pub(crate) fn here() -> Os {
    if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::Macos
    } else {
        Os::Linux
    }
}

/// The default branch: how git finds it here, and its name on GitHub.
pub(crate) fn default_branch(repo: &Repo) -> Option<(String, String)> {
    let rev = repo.default_branch().ok()??;
    let name = rev.strip_prefix("origin/").unwrap_or(&rev).to_string();
    Some((rev, name))
}

/// The workflow files of `rev`, by name.
pub(crate) fn workflow_files(repo: &Repo, rev: &str) -> Vec<(String, String)> {
    const FOLDER: &str = ".github/workflows/";
    let out = repo
        .command()
        .args(["ls-tree", "--name-only", "-z", rev, "--", FOLDER])
        .output();
    let Ok(out) = out else { return vec![] };
    let listed = String::from_utf8_lossy(&out.stdout).into_owned();
    listed
        .split('\0')
        .filter(|path| path.ends_with(".yml") || path.ends_with(".yaml"))
        .filter_map(|path| {
            let text = repo.show(rev, path).ok()??;
            Some((path.strip_prefix(FOLDER)?.to_string(), text))
        })
        .collect()
}

/// Whether some workflow of `HEAD` asks for a mark. Without one there is nothing to do or to say.
pub(crate) fn wanted(repo: &Repo) -> bool {
    asks(repo, "HEAD")
}

/// Whether some workflow of commit `rev` asks for a mark.
pub(crate) fn asks(repo: &Repo, rev: &str) -> bool {
    let has = |(_, text): &(String, String)| text.contains(VARIABLE);
    workflow_files(repo, rev).iter().any(has)
}

/// For a person: how far the skipping is set up. `None` when no workflow of `HEAD` asks for it.
pub(crate) struct State {
    /// Not yet on the default branch, so GitHub skips nothing.
    pub waits_for: Option<String>,
    pub last: Option<Mark>,
}

impl State {
    pub fn of(repo: &Repo) -> Option<State> {
        if !wanted(repo) {
            return None;
        }
        let there = default_branch(repo).filter(|(rev, _)| {
            let mut files = workflow_files(repo, rev).into_iter();
            !files.any(|(_, text)| text.contains(VARIABLE))
        });
        Some(State {
            waits_for: there.map(|(_, name)| name),
            last: Mark::last(repo),
        })
    }

    pub fn text(&self) -> String {
        match (&self.waits_for, &self.last) {
            (Some(branch), _) => format!(
                "GitHub skips nothing yet, because the change of the workflows is not on `{branch}`. To open a pull request with it, run `preci propose`"
            ),
            (None, None) => {
                "GitHub skips jobs that passed here. No push from here was marked so far".into()
            }
            (None, Some(mark)) => format!(
                "GitHub skips jobs that passed here. The last push: {} of `{}`, {}",
                preci_agents::signoff::short_sha(&mark.commit),
                mark.branch,
                name_some(&mark.skipped)
            ),
        }
    }
}

/// Whether the `gh` login may set a mark. `Err`: why not, with the next command.
pub(crate) fn may_mark(repo: &Repo) -> Result<(), String> {
    let name = RepoName::of_remote(repo, "origin")
        .filter(|n| n.host() == "github.com")
        .ok_or("`origin` is not a repo on github.com. Run `git remote -v`.")?;
    let gh = Gh::new(repo, &name, "preci doctor").with_limit(LIMIT);
    let about = gh.json("").map_err(|e| gh.explain(&e))?;
    match about["permissions"]["push"] == true {
        true => Ok(()),
        false => Err(format!(
            "your `gh` login may not write to {}. Ask for write access, or run `gh auth status`.",
            name.slug()
        )),
    }
}

/// What a push waits for, at most.
#[derive(Clone)]
struct Time {
    until: Instant,
    /// Some workflow asks for a mark, so there is something to say.
    wanted: Arc<AtomicBool>,
    /// Nobody waits any more, so nothing may be set.
    over: Arc<AtomicBool>,
}

impl Time {
    fn new() -> Time {
        Time {
            until: Instant::now() + limit(),
            wanted: Arc::default(),
            over: Arc::default(),
        }
    }

    fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }

    /// Run `work` for as long as there is time. `None`: it took too long.
    fn limit<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Time) -> T + Send + 'static,
    ) -> Option<T> {
        let (send, answer) = mpsc::channel();
        let time = self.clone();
        std::thread::spawn(move || {
            let _ = send.send(work(&time));
        });
        // `gh` ends itself when the time is up, and that says more.
        let answer = answer.recv_timeout(self.left() + Duration::from_millis(500));
        self.over.store(true, Ordering::SeqCst);
        answer.ok()
    }

    fn is_over(&self) -> bool {
        self.over.load(Ordering::SeqCst) || self.left().is_zero()
    }
}

/// Test hook (debug builds only, R7): `PRECI_TEST_MARK_MS` is another limit, for tests that are about
/// something else and run on a busy computer.
fn limit() -> Duration {
    let ms = cfg!(debug_assertions)
        .then(|| std::env::var("PRECI_TEST_MARK_MS").ok()?.parse().ok())
        .flatten();
    ms.map_or(LIMIT, Duration::from_millis)
}

const TOO_LONG: &str = "it took more than 5 seconds to tell GitHub what passed here.";

/// Set the mark for `HEAD`, which is about to be pushed to `branches` of `remote` and whose checks
/// just passed. Returns what to say about it: which jobs GitHub skips, or why it runs them all.
pub(crate) fn before_push(
    repo: &Repo,
    branches: &[String],
    remote: Option<&str>,
) -> Option<String> {
    let time = Time::new();
    let (repo, branches) = (repo.clone(), branches.to_vec());
    let remote = remote.unwrap_or("origin").to_string();
    let said = time.limit(move |time| set_mark(&repo, &branches, &remote, time));
    said.unwrap_or_else(|| {
        let wanted = time.wanted.load(Ordering::SeqCst);
        wanted.then(|| runs_all(TOO_LONG))
    })
}

fn runs_all(why: &str) -> String {
    format!("preci: GitHub runs all jobs of this push: {why}")
}

fn set_mark(repo: &Repo, branches: &[String], remote: &str, time: &Time) -> Option<String> {
    let files = workflow_files(repo, "HEAD");
    if !files.iter().any(|(_, text)| text.contains(VARIABLE)) {
        return None;
    }
    let (rev, default) = default_branch(repo)?;
    // The default branch always runs in full.
    let branches: Vec<&String> = branches.iter().filter(|b| **b != default).collect();
    if branches.is_empty() {
        return None;
    }
    let name = RepoName::of_remote(repo, remote).filter(|n| n.host() == "github.com")?;
    time.wanted.store(true, Ordering::SeqCst);
    let all = |why: String| Some(runs_all(&why));
    let (run, config) = match passing_run(repo, &rev, &default) {
        Ok(found) => found,
        Err(why) => return all(why),
    };
    let changed = match changed_files(repo, &rev) {
        Ok(changed) => changed,
        Err(why) => return all(why),
    };
    let verdicts = skip::judge(
        &repo.root,
        &files,
        &Now {
            config: &config,
            here: here(),
            default: &default,
            fails: &|check| fails(&run, &config, check),
            changed: &changed,
        },
    );
    let verdicts: Vec<Verdict> = verdicts
        .into_iter()
        .filter(|v| v.push || v.pull_request)
        .collect();
    let why = verdicts.iter().find_map(|v| {
        let why = v.runs.as_ref().filter(|_| v.prepared)?;
        Some(format!(
            "`{}/{}` runs, because {why}. To see the plan, run `preci hosted`.",
            v.file, v.job
        ))
    });
    let (skipped, running): (Vec<&Verdict>, Vec<&Verdict>) =
        verdicts.iter().partition(|v| v.runs.is_none());
    if skipped.is_empty() {
        return why.map(|why| format!("preci: GitHub runs all jobs of this push. {why}"));
    }
    let head = repo.head().ok()?;
    if time.is_over() {
        return all(TOO_LONG.into());
    }
    let gh = Gh::new(repo, &name, "git push").with_limit(time.left());
    // GitHub runs a pull request on a merge with the default branch, and when that moves before the
    // pull request is opened, nobody has checked that merge. So that needs a yes of its own.
    let any_pull = skipped.iter().any(|v| v.pull_request);
    let said_so = config.hosted_pull_requests == PullRequests::Skip;
    let (main, pulls) = std::thread::scope(|scope| {
        let strict = (any_pull && !said_so).then(|| scope.spawn(|| wants_newest(&gh, &default)));
        let main = has_main(repo, &gh, &default, &head);
        let strict = strict.is_some_and(|s| s.join().unwrap_or(false));
        (main, any_pull && (said_so || strict))
    });
    if let Err(why) = main {
        return all(match time.is_over() {
            true => TOO_LONG.into(),
            false => why,
        });
    }
    let marked: Vec<&Verdict> = skipped
        .iter()
        .copied()
        .filter(|v| v.push || pulls)
        .collect();
    if marked.is_empty() {
        return Some(format!("preci: {PULLS_RUN}"));
    }
    let mut value = String::new();
    for branch in &branches {
        for v in &marked {
            if v.push {
                value.push_str(&skip::entry(Event::Push, branch, &v.file, &v.job));
            }
            if v.pull_request && pulls {
                value.push_str(&skip::entry(Event::PullRequest, branch, &v.file, &v.job));
            }
        }
    }
    if time.is_over() {
        return all(TOO_LONG.into());
    }
    // All questions share the time that a push waits.
    let gh = gh.with_limit(time.left());
    if let Err(e) = gh.set_variable(&skip::variable(&head), &format!("{value} {}", run.id.0)) {
        return all(match e {
            GhError::NoRight | GhError::NotFound => format!(
                "your `gh` login may not write to {}, so preci can't tell it what passed here. Ask for write access, or run `gh auth status`.",
                name.slug()
            ),
            _ if time.is_over() => TOO_LONG.into(),
            e => gh.explain(&e),
        });
    }
    let names = |list: &[&Verdict]| -> Vec<String> {
        list.iter()
            .map(|v| format!("{}/{}", v.file, v.job))
            .collect()
    };
    let mark = Mark {
        commit: head,
        branch: branches[0].clone(),
        run: run.id.0.clone(),
        skipped: names(&marked),
        pulls,
    };
    if let Ok(text) = serde_json::to_vec(&mark) {
        let _ = preci_core::atomic::write(&Mark::file(repo), text);
    }
    clean_later(repo, remote);
    let mut said = format!(
        "preci: {} of {} jobs skipped on GitHub, checked here.",
        marked.len(),
        verdicts.len()
    );
    if !running.is_empty() {
        said.push_str(&format!(
            " Still running there: {}.",
            name_some(&names(&running))
        ));
    }
    if let Some(why) = why {
        said.push_str(&format!(" {why}"));
    }
    if any_pull && !pulls {
        said.push_str(&format!(" {PULLS_RUN}"));
    }
    Some(said)
}

const PULLS_RUN: &str =
    "A pull request runs them all on GitHub. To change that, run `preci hosted`.";

/// Whether GitHub merges into `branch` only what has its newest commit. Then a pull request that is
/// behind can't be merged before it gets that, and with it a new run. Only a fresh yes counts.
pub(crate) fn wants_newest(gh: &Gh, branch: &str) -> bool {
    let has_checks = |checks: &serde_json::Value| checks.as_array().is_some_and(|c| !c.is_empty());
    let rules = gh.json(&format!("rules/branches/{branch}?per_page=100"));
    let rules = rules.unwrap_or_default();
    let by_rule = rules.as_array().into_iter().flatten().any(|rule| {
        let about = &rule["parameters"];
        rule["type"] == "required_status_checks"
            && about["strict_required_status_checks_policy"] == true
            && has_checks(&about["required_status_checks"])
    });
    // The older kind of rule. Only an admin may read it.
    by_rule
        || gh
            .json(&format!(
                "branches/{branch}/protection/required_status_checks"
            ))
            .is_ok_and(|old| {
                old["strict"] == true
                    && (has_checks(&old["contexts"]) || has_checks(&old["checks"]))
            })
}

/// Before a pull request is opened for `HEAD`: when the default branch moved since the push, or
/// nobody can tell, GitHub must not skip anything for it. Returns what to say.
pub(crate) fn before_pull_request(repo: &Repo) -> Option<String> {
    let time = Time::new();
    let of = repo.clone();
    let said = time.limit(move |time| take_back(&of, time));
    said.unwrap_or_else(|| {
        // Whether there is such a mark is known only for one from here.
        let head = repo.head().ok()?;
        let mark = Mark::last(repo).filter(|m| m.commit == head && m.pulls)?;
        let name = RepoName::of_remote(repo, "origin")?;
        Some(not_taken_back(
            &mark.commit,
            name.slug(),
            "GitHub took more than 5 seconds.",
        ))
    })
}

fn not_taken_back(commit: &str, slug: &str, why: &str) -> String {
    format!(
        "preci: GitHub may skip jobs of this pull request that nobody ran with the newest commits of the default branch, and preci couldn't stop that: {why} Before you open it, run `gh variable delete {} -R {slug}`.",
        skip::variable(commit)
    )
}

fn take_back(repo: &Repo, time: &Time) -> Option<String> {
    if !wanted(repo) {
        return None;
    }
    let (_, default) = default_branch(repo)?;
    let head = repo.head().ok()?;
    let name = RepoName::of_remote(repo, "origin").filter(|n| n.host() == "github.com")?;
    let gh = Gh::new(repo, &name, "gh pr create").with_limit(time.left());
    let variable = skip::variable(&head);
    let failed = |why: &str| Some(not_taken_back(&head, name.slug(), why));
    let value = match gh.json(&format!("actions/variables/{variable}")) {
        Ok(answer) => answer["value"].as_str().unwrap_or_default().to_string(),
        Err(GhError::NotFound) => return None,
        Err(e) => {
            let mine = Mark::last(repo).filter(|m| m.commit == head && m.pulls);
            return mine.and_then(|_| failed(&gh.explain(&e)));
        }
    };
    let (entries, run) = value.split_once(' ').unwrap_or((&value, ""));
    let is_pull = |entry: &&str| entry.starts_with("pull_request:");
    if !entries.split_inclusive(';').any(|e| is_pull(&e)) {
        return None;
    }
    let why = has_main(repo, &gh.with_limit(time.left()), &default, &head).err()?;
    let kept: String = entries
        .split_inclusive(';')
        .filter(|e| !is_pull(e))
        .collect();
    let gh = Gh::new(repo, &name, "gh pr create").with_limit(time.left());
    let done = match kept.is_empty() {
        true => gh.delete_variable(&variable),
        false => gh.set_variable(&variable, &format!("{kept} {run}")),
    };
    match done {
        Ok(()) => Some(format!(
            "preci: GitHub runs all jobs of this pull request: {why}"
        )),
        Err(e) => failed(&gh.explain(&e)),
    }
}

/// The files in which `HEAD` differs from `rev`.
fn changed_files(repo: &Repo, rev: &str) -> Result<Vec<String>, String> {
    let out = repo
        .command()
        .args([
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            rev,
            "HEAD",
            "--",
        ])
        .output();
    match out {
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(String::from)
            .collect()),
        _ => Err(format!(
            "git can't tell what changed since `{rev}`. Run `git fetch`."
        )),
    }
}

/// Whether `commit` has everything that is on the default branch of GitHub at this moment. GitHub
/// checks a pull request together with that, so without it the run here saw other files. Anything but
/// a fresh yes is an `Err`, with what to do.
fn has_main(repo: &Repo, gh: &Gh, default: &str, commit: &str) -> Result<(), String> {
    let answer = gh.json(&format!("git/ref/heads/{default}"));
    let answer = answer.map_err(|e| match e {
        GhError::NotFound => format!(
            "GitHub has no branch `{default}` that your login can see. Run `git remote set-head origin --auto`."
        ),
        e => gh.explain(&e),
    })?;
    let tip = answer["object"]["sha"].as_str().unwrap_or_default();
    if tip.len() < 40 || !tip.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "GitHub did not say what the newest commit of `{default}` is. Run `git fetch`."
        ));
    }
    let mut ask = repo.command();
    let asked = ask
        .args(["merge-base", "--is-ancestor", tip, commit])
        .output();
    match asked.ok().and_then(|out| out.status.code()) {
        Some(0) => Ok(()),
        // 1: not in it. Else the commit isn't in this clone yet.
        _ => Err(format!(
            "`{default}` has commits that this branch doesn't have. Get them with `git pull origin {default}`."
        )),
    }
}

/// The run that vouches for `HEAD`, or why there is none.
fn passing_run(repo: &Repo, rev: &str, default: &str) -> Result<(RunReport, Config), String> {
    let git = |e: preci_core::git::GitError| format!("{e}. Run `git status`.");
    if is_pushed(repo, "HEAD").map_err(|e| e.to_string())? {
        // A run there may have failed, and a skipped job would hide that behind a success.
        return Err("this commit was on GitHub before.".into());
    }
    let left = repo.not_committed().map_err(git)?;
    if !left.is_empty() {
        return Err(format!(
            "{} not committed, but the checks saw it. Commit or remove it before the next push.",
            match left.len() {
                1 => format!("{} is", left[0]),
                _ => format!("{} are", name_some(&left)),
            }
        ));
    }
    let checks = |rev: &str| repo.show(rev, ".preci.yml").map_err(git);
    if checks(rev)? != checks("HEAD")? {
        return Err(format!(
            "`.preci.yml` differs from `{default}`, and a push can't choose its own checks."
        ));
    }
    let found = crate::cmd::hook::run_of(repo, "HEAD")?;
    let Some((run, config)) = found else {
        return Err("no run of preci is about it. Run `preci run`.".into());
    };
    if let Some(why) = other_files(repo, &run, "HEAD").map_err(|e| e.to_string())? {
        let why = why.note().unwrap_or_default();
        return Err(why.trim_start_matches("preci: not marked: ").to_string());
    }
    if !run.guard.is_empty() || run.shared_missing.is_some() || run.changed_during_run.invalidates()
    {
        return Err(format!(
            "the local run has a finding that a person should look at. Run `preci explain {}`.",
            run.id.0
        ));
    }
    Ok((run, config))
}

/// Why `check` in `run` says nothing good about the commit. `None`: it does.
fn fails(run: &RunReport, config: &Config, check: &str) -> Option<String> {
    let result = run.checks.iter().find(|c| c.name == check);
    let Some(result) = result else {
        return Some(format!("the check `{check}` did not run here"));
    };
    let retried =
        |c: &CheckResult| !c.failures.is_empty() || c.resources.as_ref().is_some_and(|r| r.retried);
    // What the change doesn't touch is as good as it is on the base, and that was checked only when
    // a remote has it.
    let untouched = match result.status {
        CheckStatus::Skipped(SkipReason::PathsUnaffected) => run.base_pushed,
        // A condition about the branch or the repo says nothing about the change.
        CheckStatus::Skipped(SkipReason::Condition) => {
            let when = config.checks.get(check).and_then(|def| def.when.as_ref());
            run.base_pushed && when.is_some_and(|when| preci_when::only_files(when))
        }
        _ => false,
    };
    match result.status {
        _ if !result.quarantined.is_empty() => Some(format!(
            "the check `{check}` passed only because failed tests of it are excused"
        )),
        CheckStatus::Passed if retried(result) => {
            Some(format!("the check `{check}` passed only on a second try"))
        }
        CheckStatus::Passed | CheckStatus::Cached => None,
        CheckStatus::Skipped(SkipReason::Condition) if run.base_pushed && !untouched => {
            Some(format!(
                "the check `{check}` was skipped by its `when`, which asks for more than the changed files"
            ))
        }
        _ if untouched => None,
        _ => Some(format!("the check `{check}` did not pass here")),
    }
}

// ---------------------------------------------------------------------------------------------
// Cleaning up

/// Start [`clean`] in the background. The push doesn't wait for it.
fn clean_later(repo: &Repo, remote: &str) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = command(exe);
    cmd.args(["hosted", "clean", remote])
        .current_dir(&repo.root);
    repo.hand_over(&mut cmd);
    let _ = preci_core::proc::spawn_detached(&mut cmd).map(drop);
}

/// Delete marks that nobody needs: old ones of any computer, earlier ones of the same branch, and
/// the oldest above [`MOST`]. Without that they would fill the space that the repo has for its own
/// variables. A mark that is gone too early only means that GitHub runs the job.
pub(crate) fn clean(repo: &Repo, remote: &str) -> Result<usize, String> {
    let name = RepoName::of_remote(repo, remote).ok_or("the remote is not a repo on GitHub")?;
    let gh = Gh::new(repo, &name, "preci hosted");
    let all = gh.variables().map_err(|e| gh.explain(&e))?;
    let last = Mark::last(repo);
    let mine = last.as_ref().map(|m| skip::variable(&m.commit));
    let of_branch = last
        .as_ref()
        .map(|m| [Event::Push, Event::PullRequest].map(|event| skip::entries_of(event, &m.branch)));
    let mut marks: Vec<(String, OffsetDateTime, bool)> = all
        .iter()
        .filter_map(|v| {
            let name = v["name"].as_str()?;
            let id = name.strip_prefix(VARIABLE)?;
            // Only what preci names so, and never the one that was just set.
            let is_commit = id.len() >= 40 && id.bytes().all(|b| b.is_ascii_hexdigit());
            let is_mine = mine
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case(name));
            if !is_commit || is_mine {
                return None;
            }
            let at = OffsetDateTime::parse(v["updated_at"].as_str()?, &Rfc3339).ok()?;
            let value = v["value"].as_str().unwrap_or_default();
            let replaced = of_branch
                .iter()
                .flatten()
                .any(|start| value.starts_with(start.as_str()));
            Some((name.to_string(), at, replaced))
        })
        .collect();
    // The newest first.
    marks.sort_by_key(|(_, at, _)| std::cmp::Reverse(*at));
    let now = OffsetDateTime::now_utc();
    let mut gone = 0;
    let mut kept = 0;
    for (name, at, replaced) in marks {
        if !replaced && now - at < KEEP && kept < MOST - 1 {
            kept += 1;
        } else if gh.delete_variable(&name).is_ok() {
            gone += 1;
        }
    }
    Ok(gone)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Also what never asks GitHub, such as a git command that hangs, ends with the push's limit.
    #[test]
    fn everything_before_a_push_shares_one_limit() {
        let started = Instant::now();
        let time = Time::new();
        let (send, late) = mpsc::channel();
        let answer = time.limit(move |time| {
            std::thread::sleep(Duration::from_secs(8));
            let _ = send.send(time.is_over());
        });
        assert!(answer.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        // And then it sets nothing any more.
        assert!(late.recv().unwrap());
    }
}
