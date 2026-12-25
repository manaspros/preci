//! Before a push: tell GitHub which hosted jobs already passed here, so that it skips exactly
//! those.
//!
//! The mark is a repo variable for the commit, and `preci hosted` put a condition that looks it up
//! into the workflow file. The commit isn't changed. Whatever goes wrong here, the push goes ahead
//! and GitHub runs everything: a job is only ever skipped for a check that passed on exactly the
//! files that are pushed.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use preci_agents::claude::hook::{LeftOut, Verdict as Answer};
use preci_agents::signoff::{is_pushed, other_files};
use preci_core::config::{Config, Os, PullRequests};
use preci_core::git::{self, GitError, Repo, with_next_step};
use preci_core::paths::PreciPaths;
use preci_core::proc::{Held, Input, command};
use preci_core::repo_name::RepoName;
use preci_core::report::{CheckResult, CheckStatus, RunReport, SkipReason, name_some};
use preci_core::retry::PAUSE;
use preci_discover::skip::{self, Computer, Event, Now, VARIABLE, Verdict};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::cmd::ci::gh::{Gh, GhError, size_of_variable};
use crate::cmd::hosted::in_url;

/// A push doesn't wait longer, for GitHub and for git together.
const LIMIT: Duration = Duration::from_secs(5);
/// A mark that is older has done its work: the run of its push started long ago.
const KEEP: time::Duration = time::Duration::days(3);
/// GitHub allows 500 variables for a repo, and the repo needs some of its own.
const MOST: usize = 300;
/// Of all variables together, those of the organization too, a run gets the first 256 KB in the order
/// of their names. What comes after that is missing, without a word. So the marks end long before that,
/// whatever the repo has itself. See
/// https://docs.github.com/en/actions/reference/workflows-and-actions/variables#limits-for-configuration-variables
const ALL_VARIABLES: usize = 192 * 1024;
/// All marks together.
const ALL_MARKS: usize = 64 * 1024;
/// One mark. GitHub takes 48 KB.
const ONE_MARK: usize = 16 * 1024;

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

/// The system and the processor of this computer.
pub(crate) fn here() -> Computer {
    let os = if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::Macos
    } else {
        Os::Linux
    };
    let arm = cfg!(target_arch = "aarch64");
    Computer { os, arm }
}

/// The default branch: how git finds it here, and its name on GitHub.
pub(crate) fn default_branch(repo: &Repo) -> Option<(String, String)> {
    let rev = repo.default_branch().ok()??;
    let name = rev.strip_prefix("origin/").unwrap_or(&rev).to_string();
    Some((rev, name))
}

/// The workflow files of `rev`, by name.
pub(crate) fn workflow_files(repo: &Repo, rev: &str) -> git::Result<Vec<(String, String)>> {
    const FOLDER: &str = ".github/workflows/";
    let listed = repo.git_ok(&["ls-tree", "--name-only", "-z", rev, "--", FOLDER])?;
    let mut files = Vec::new();
    for path in listed.split('\0') {
        let Some(name) = path.strip_prefix(FOLDER) else {
            continue;
        };
        if !name.ends_with(".yml") && !name.ends_with(".yaml") {
            continue;
        }
        match repo.show(rev, path) {
            Ok(Some(text)) => files.push((name.to_string(), text)),
            // preci never prepared such a file.
            Ok(None) | Err(GitError::NotUtf8 { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(files)
}

/// Whether some workflow of `HEAD` asks for a mark. Without one there is nothing to do or to say.
pub(crate) fn wanted(repo: &Repo) -> git::Result<bool> {
    match repo.head_if_any()? {
        Some(head) => asks(repo, &head),
        None => Ok(false),
    }
}

/// Whether some workflow of commit `rev` asks for a mark.
pub(crate) fn asks(repo: &Repo, rev: &str) -> git::Result<bool> {
    let has = |(_, text): &(String, String)| text.contains(VARIABLE);
    Ok(workflow_files(repo, rev)?.iter().any(has))
}

/// For a person: how far the skipping is set up. `None` when no workflow of `HEAD` asks for it.
pub(crate) struct State {
    /// Not yet on the default branch, so GitHub skips nothing.
    pub waits_for: Option<String>,
    pub last: Option<Mark>,
}

impl State {
    pub fn of(repo: &Repo) -> Option<State> {
        if !wanted(repo).unwrap_or(false) {
            return None;
        }
        let there = default_branch(repo).filter(|(rev, _)| !asks(repo, rev).unwrap_or(false));
        Some(State {
            waits_for: there.map(|(_, name)| name),
            last: Mark::last(repo),
        })
    }

    pub fn text(&self) -> String {
        match (&self.waits_for, &self.last) {
            (Some(branch), _) => format!(
                "CI runs on this laptop, and still everything again on GitHub, because the change of the workflows is not on `{branch}`. To open a pull request with it, run `preci propose`"
            ),
            (None, None) => {
                "CI runs on this laptop, and on GitHub only what didn't pass here. No push from here was marked so far".into()
            }
            (None, Some(mark)) => format!(
                "CI runs on this laptop, and on GitHub only what didn't pass here. The last push: {} of `{}`, {} skipped there",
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
    /// The marks that GitHub may have although it has to run everything.
    open: Arc<Mutex<Vec<Open>>>,
}

/// A mark that may be on GitHub.
#[derive(Clone)]
struct Open {
    commit: String,
    slug: String,
    /// It was sent just now, and no answer came. Else it is from an earlier push.
    late: bool,
}

impl Open {
    fn text(&self) -> String {
        let variable = skip::variable(&self.commit);
        let what = match self.late {
            true => {
                "What preci sent may still arrive at GitHub, which then skips the jobs that passed here. preci takes it back at the next push of this commit."
            }
            false => {
                "GitHub may still have the mark of an earlier push of this commit, and preci couldn't take it away."
            }
        };
        format!(
            "{what} To make sure that all jobs run, run `gh variable delete {variable} -R {}`.",
            self.slug
        )
    }
}

impl Time {
    fn new() -> Time {
        Time {
            until: Instant::now() + limit(),
            wanted: Arc::default(),
            over: Arc::default(),
            open: Arc::default(),
        }
    }

    /// `text` with what may still be on GitHub.
    fn and_open(&self, text: Option<String>) -> Option<String> {
        let open = self.open.lock().map(|o| o.clone()).unwrap_or_default();
        let mut all: Vec<String> = text.into_iter().collect();
        if all.is_empty() && !open.is_empty() {
            all.push("preci:".into());
        }
        all.extend(open.iter().map(Open::text));
        (!all.is_empty()).then(|| all.join(" "))
    }

    /// GitHub has no mark of `commit`, or a good one.
    fn close(&self, commit: &str) {
        if let Ok(mut open) = self.open.lock() {
            open.retain(|o| o.commit != commit);
        }
    }

    fn has_open(&self, commit: &str) -> bool {
        let open = self.open.lock();
        open.is_ok_and(|open| open.iter().any(|o| o.commit == commit))
    }

    fn may_have(&self, commit: &str, slug: &str, late: bool) {
        self.close(commit);
        if let Ok(mut open) = self.open.lock() {
            open.push(Open {
                commit: commit.into(),
                slug: slug.into(),
                late,
            });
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

/// A file for each commit whose mark this clone sent, or tried to. Also without an answer from
/// GitHub preci knows by it that there can be one.
fn sent_file(repo: &Repo, commit: &str) -> PathBuf {
    let dir = PreciPaths::for_repo(repo).state.join("hosted-sent");
    dir.join(commit)
}

/// Take the mark of `commit` away, so that GitHub runs everything for it. What isn't certain
/// afterwards is noted in `time`.
fn take_away(repo: &Repo, gh: &Gh, slug: &str, commit: &str, time: &Time) {
    time.may_have(commit, slug, false);
    let sent = sent_file(repo, commit);
    let gone = match gh.delete_variable(&skip::variable(commit)) {
        Ok(()) | Err(GhError::NotFound) => true,
        // Then this login can't have set one. Somebody else's is there only for a commit that passed.
        Err(GhError::Missing | GhError::LoggedOut | GhError::NoRight) if !sent.exists() => {
            time.close(commit);
            return;
        }
        Err(_) => false,
    };
    if gone {
        time.close(commit);
        let _ = std::fs::remove_file(sent);
        if Mark::last(repo).is_some_and(|m| m.commit == commit) {
            let _ = std::fs::remove_file(Mark::file(repo));
        }
    }
}

/// Whether this process already asked [`before_push`] about the push.
pub(crate) fn looked() -> bool {
    LOOKED.load(Ordering::SeqCst)
}

static LOOKED: AtomicBool = AtomicBool::new(false);

/// The answer to a push when GitHub may have an old mark of its commit, and nothing here says that the
/// commit passed. GitHub would skip jobs that fail, so the push is held.
pub(crate) fn not_sure(why: &str) -> Box<Answer> {
    let why = with_next_step(why, "Push again. If it happens again, run `preci doctor`.");
    let text = format!(
        "preci: this push was blocked. GitHub may skip jobs that did not pass here, because preci couldn't look for an old mark of this commit: {why}\n"
    );
    Box::new(Answer {
        stuck: true,
        ..Answer::held(text)
    })
}

/// `commits` are about to be pushed, and nothing here says that they passed. So GitHub runs all jobs,
/// also when an earlier try to push them left a mark. `Err`: that isn't certain, so the push is held.
pub(crate) fn forget(
    repo: &Repo,
    commits: &[String],
    remote: Option<&str>,
) -> Result<(), Box<Answer>> {
    let unsure = |e: GitError| not_sure(&e.in_short());
    let mut asking = Vec::new();
    for commit in commits {
        match asks(repo, commit) {
            Ok(true) => asking.push(commit.clone()),
            Ok(false) => {}
            // Nobody marked it from here, and git can't push it either.
            Err(_) if repo.surely_lacks(commit).map_err(unsure)? => {}
            Err(e) => return Err(unsure(e)),
        }
    }
    if asking.is_empty() {
        return Ok(());
    }
    let name = RepoName::read_of_remote(repo, remote.unwrap_or("origin")).map_err(unsure)?;
    let Some(name) = name.filter(|n| n.host() == "github.com") else {
        return Ok(());
    };
    // Only GitHub is asked now, and it has a limit. What it doesn't answer in time stays open.
    let time = Time::new();
    for commit in &asking {
        time.may_have(commit, name.slug(), false);
    }
    let of = repo.clone();
    time.limit(move |time| {
        for commit in &asking {
            let gh = Gh::new(&of, &name, "git push");
            take_away(&of, &gh.with_limit(time.left()), name.slug(), commit, time);
            if time.has_open(commit) && !time.is_over() {
                std::thread::sleep(PAUSE);
                let gh = Gh::new(&of, &name, "git push").with_limit(time.left());
                take_away(&of, &gh, name.slug(), commit, time);
            }
        }
    });
    let open = time.open.lock().map(|o| o.clone()).unwrap_or_default();
    match open.first() {
        None => Ok(()),
        Some(first) => Err(Box::new(Answer::held(format!(
            "preci: this push was blocked, because GitHub may skip jobs that did not pass here. {}\n",
            first.text()
        )))),
    }
}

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
    let said = match time.limit(move |time| set_mark(&repo, &branches, &remote, time)) {
        Some(Ok(said)) => said,
        // git can't tell, so [`forget`] has to look for an old mark.
        Some(Err(_)) => return None,
        None => {
            let wanted = time.wanted.load(Ordering::SeqCst);
            wanted.then(|| runs_all(TOO_LONG))
        }
    };
    LOOKED.store(true, Ordering::SeqCst);
    time.and_open(said)
}

fn runs_all(why: &str) -> String {
    format!("preci: GitHub runs all jobs of this push: {why}")
}

fn set_mark(
    repo: &Repo,
    branches: &[String],
    remote: &str,
    time: &Time,
) -> git::Result<Option<String>> {
    let files = workflow_files(repo, "HEAD")?;
    if !files.iter().any(|(_, text)| text.contains(VARIABLE)) {
        return Ok(None);
    }
    let Some(rev) = repo.default_branch()? else {
        return Ok(None);
    };
    let default = rev.strip_prefix("origin/").unwrap_or(&rev).to_string();
    // The default branch always runs in full.
    let branches: Vec<&String> = branches.iter().filter(|b| **b != default).collect();
    if branches.is_empty() {
        return Ok(None);
    }
    let name = RepoName::read_of_remote(repo, remote)?;
    let Some(name) = name.filter(|n| n.host() == "github.com") else {
        return Ok(None);
    };
    let head = repo.head()?;
    time.wanted.store(true, Ordering::SeqCst);
    let gh = Gh::new(repo, &name, "git push").with_limit(time.left());
    // A mark from before is about another look: `main` may have moved since then, or a check may fail
    // now. So it goes first, whatever comes out this time.
    let found = std::thread::scope(|scope| {
        scope.spawn(|| take_away(repo, &gh, name.slug(), &head, time));
        look(repo, &name, &files, &rev, &default, &head, &branches, time)
    });
    let ready = match found {
        Ok(ready) => ready,
        Err(said) => return Ok(said),
    };
    if time.is_over() {
        return Ok(Some(runs_all(TOO_LONG)));
    }
    // All questions share the time that a push waits.
    let gh = gh.with_limit(time.left());
    let sent = sent_file(repo, &head);
    if let Some(dir) = sent.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&sent, "");
    // Before the answer: the push may stop waiting for it.
    let old = time.has_open(&head);
    time.may_have(&head, name.slug(), true);
    if let Err(e) = gh.set_variable(&skip::variable(&head), &ready.value) {
        let refused = matches!(
            e,
            GhError::Missing
                | GhError::LoggedOut
                | GhError::NoRight
                | GhError::NoSso
                | GhError::NotFound
                | GhError::RateLimited
        );
        if refused && old {
            time.may_have(&head, name.slug(), false);
        } else if refused {
            time.close(&head);
        }
        return Ok(Some(runs_all(&match e {
            GhError::NoRight | GhError::NotFound => format!(
                "your `gh` login may not write to {}, so preci can't tell it what passed here. Ask for write access, or run `gh auth status`.",
                name.slug()
            ),
            _ if time.is_over() => TOO_LONG.into(),
            e => gh.explain(&e),
        })));
    }
    // It has the new value now, whatever became of the old one.
    time.close(&head);
    let mark = Mark {
        commit: head,
        branch: branches[0].clone(),
        run: ready.run,
        skipped: ready.skipped,
        pulls: ready.pulls,
    };
    if let Ok(text) = serde_json::to_vec(&mark) {
        let _ = preci_core::atomic::write(&Mark::file(repo), text);
    }
    clean_later(repo, remote);
    Ok(Some(ready.said))
}

/// A mark that can be set.
struct Ready {
    value: String,
    run: String,
    skipped: Vec<String>,
    pulls: bool,
    /// What to say when it is there.
    said: String,
}

/// What the mark of `head` says. `Err`: what to say when there is none.
#[allow(clippy::too_many_arguments)]
fn look(
    repo: &Repo,
    name: &RepoName,
    files: &[(String, String)],
    rev: &str,
    default: &str,
    head: &str,
    branches: &[&String],
    time: &Time,
) -> Result<Ready, Option<String>> {
    let all = |why: String| Err(Some(runs_all(&why)));
    let (run, config) = match passing_run(repo, rev, default) {
        Ok(found) => found,
        Err(why) => return all(why),
    };
    let changed = match changed_files(repo, rev) {
        Ok(changed) => changed,
        Err(why) => return all(why),
    };
    if let Some(why) = not_whole(repo, "HEAD") {
        return all(format!("{why}."));
    }
    let there = match workflow_files(repo, rev) {
        Ok(there) => there,
        Err(e) => return all(with_next_step(&e.in_short(), "Run `git status`.")),
    };
    let verdicts = skip::judge(
        &repo.root,
        files,
        &Now {
            config: &config,
            here: here(),
            default,
            fails: &|check| fails(&run, &config, check),
            changed: &changed,
            there: &there,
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
        return Err(why.map(|why| format!("preci: GitHub runs all jobs of this push. {why}")));
    }
    if time.is_over() {
        return all(TOO_LONG.into());
    }
    // With what is left now: git took some of the time.
    let gh = &Gh::new(repo, name, "git push").with_limit(time.left());
    // GitHub runs a pull request on a merge with the default branch, and when that moves before the
    // pull request is opened, nobody has checked that merge. So that needs a yes of its own.
    let any_pull = skipped.iter().any(|v| v.pull_request);
    let said_so = config.hosted_pull_requests == PullRequests::Skip;
    // A push and a pull request can start the same workflow for the same commit.
    let twice = skipped.iter().any(|v| v.push && v.pull_request);
    let (main, pulls, bases) = std::thread::scope(|scope| {
        let open: Vec<_> = branches
            .iter()
            .filter(|_| twice)
            .map(|branch| (branch, scope.spawn(move || bases(gh, name.slug(), branch))))
            .collect();
        let strict = (any_pull && !said_so).then(|| scope.spawn(|| wants_newest(gh, default)));
        let main = has_main(repo, gh, default, head);
        let strict = strict.is_some_and(|s| s.join().unwrap_or(false));
        let open: Vec<_> = open
            .into_iter()
            .map(|(branch, asked)| {
                let gave_none = |_| Err("GitHub gave no answer.".into());
                (branch, asked.join().unwrap_or_else(gave_none))
            })
            .collect();
        (main, any_pull && (said_so || strict), open)
    });
    if let Err(why) = main {
        return all(match time.is_over() {
            true => TOO_LONG.into(),
            false => why,
        });
    }
    // One to another branch than the default one runs in full, whatever was chosen.
    let open = bases.into_iter().find_map(|(branch, bases)| match bases {
        Ok(bases) => bases
            .iter()
            .find(|base| !pulls || *base != default)
            .map(|base| format!("`{branch}` has an open pull request to `{base}`.")),
        Err(why) => Some(why),
    });
    // GitHub looks at the newest run of a workflow for a commit. If that is the one of the push, with
    // its skipped jobs, it could hide that the full one of the pull request failed.
    let hides = |v: &Verdict| open.is_some() && v.pull_request;
    let marked: Vec<&Verdict> = skipped
        .iter()
        .copied()
        // Also no mark for a pull request to the default branch: skipped, it could hide the other one.
        .filter(|v| !hides(v) && (v.push || (v.pull_request && pulls)))
        .collect();
    if let (true, Some(why)) = (marked.is_empty(), &open) {
        return all(format!(
            "{why} While a pull request is open, preci lets the runs of its pushes be, because a skipped one could hide that the run of the pull request failed. To see the plan, run `preci hosted`."
        ));
    }
    if marked.is_empty() {
        return Err(Some(format!("preci: {PULLS_RUN}")));
    }
    let mut value = String::new();
    for branch in branches {
        for v in &marked {
            if v.push {
                value.push_str(&skip::entry(Event::Push, branch, &v.file, &v.job));
            }
            if v.pull_request && pulls {
                value.push_str(&skip::entry(Event::PullRequest, branch, &v.file, &v.job));
            }
        }
    }
    value.push_str(&format!(" {}", run.id.0));
    if value.len() > ONE_MARK {
        return all(format!(
            "what passed here is too much for one mark ({} jobs on {} branches). Push fewer branches at a time, such as `git push origin {}`.",
            marked.len(),
            branches.len(),
            branches[0]
        ));
    }
    let names = |list: &[&Verdict]| -> Vec<String> {
        list.iter()
            .map(|v| format!("{}/{}", v.file, v.job))
            .collect()
    };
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
    if let Some(why) = open.filter(|_| pulls) {
        said.push_str(&format!(" {why}"));
    }
    if any_pull && !pulls {
        said.push_str(&format!(" {PULLS_RUN}"));
    }
    Ok(Ready {
        value,
        run: run.id.0.clone(),
        skipped: names(&marked),
        pulls,
        said,
    })
}

/// The branches that the open pull requests of `branch` go to. `Err`: preci can't tell all of them.
fn bases(gh: &Gh, slug: &str, branch: &str) -> Result<Vec<String>, String> {
    const MOST: usize = 100;
    let owner = slug.split('/').next().unwrap_or(slug);
    let asked = gh.json(&format!(
        "pulls?state=open&head={owner}:{}&per_page={MOST}",
        in_url(branch)
    ));
    let answer = asked.map_err(|e| {
        format!(
            "preci can't tell whether `{branch}` has an open pull request: {}",
            gh.explain(&e)
        )
    })?;
    let all = answer.as_array().filter(|all| all.len() < MOST);
    let base = |pull: &serde_json::Value| Some(pull["base"]["ref"].as_str()?.to_string());
    all.and_then(|all| all.iter().map(base).collect())
        .ok_or_else(|| format!("GitHub did not say which open pull requests `{branch}` has."))
}

/// Why a plain checkout of `rev` on GitHub has other files than one here. `None`: it has the same.
pub(crate) fn not_whole(repo: &Repo, rev: &str) -> Option<String> {
    let cannot = || Some(format!("git can't list the files of `{rev}`"));
    let ask = |args: &[&str]| repo.command().args(args).held_output(Input::Nothing).ok();
    let Some(files) = ask(&["ls-tree", "-r", "-z", "--full-tree", rev]) else {
        return cannot();
    };
    if !files.status.success() {
        return cannot();
    }
    let files = String::from_utf8_lossy(&files.stdout).into_owned();
    // `160000 commit <id>\t<path>`
    let module = files.split('\0').find(|line| line.starts_with("160000 "));
    if let Some((_, path)) = module.and_then(|line| line.split_once('\t')) {
        return Some(format!(
            "the repo has the submodule `{path}`, and a plain checkout on GitHub doesn't get it"
        ));
    }
    const ATTRIBUTES: &str = ":(top,glob)**/.gitattributes";
    let Some(found) = ask(&["grep", "-l", "-e", "filter=", rev, "--", ATTRIBUTES]) else {
        return cannot();
    };
    match found.status.code() {
        // Nothing found.
        Some(1) => None,
        Some(0) => {
            let found = String::from_utf8_lossy(&found.stdout).into_owned();
            let file = found.lines().next().unwrap_or_default();
            let file = file.split_once(':').map_or(file, |(_, file)| file);
            Some(format!(
                "`{file}` sets a filter such as the one of Git LFS, and a plain checkout on GitHub doesn't get the real files"
            ))
        }
        _ => cannot(),
    }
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

/// Before a pull request is opened: when the default branch moved since the push, or nobody can tell,
/// GitHub must not skip anything for it. Returns what to say. It holds the command once when a mark
/// for the pull request stays, because GitHub starts the run as soon as the pull request is open.
pub(crate) fn before_pull_request(repo: &Repo) -> Option<LeftOut> {
    let time = Time::new();
    let of = repo.clone();
    let done = match time.limit(move |time| take_back(&of, time)) {
        Some(Err(e)) => {
            let why = with_next_step(
                &e.in_short(),
                "Run your command again. If it happens again, run `preci doctor`.",
            );
            let text = format!(
                "preci: this was blocked. GitHub may skip jobs of this pull request that nobody ran with the newest commits of the default branch, and preci couldn't look for that: {why}\n"
            );
            return Some(LeftOut { text, holds: true });
        }
        Some(Ok(done)) => Some(done),
        None => None,
    };
    let done = done.unwrap_or_else(|| {
        // Whether there is such a mark is known only for one from here.
        let last = Mark::last(repo).filter(|m| m.pulls);
        let commits = [repo.head().ok(), tracked(repo).ok().flatten()];
        let last = last.filter(|m| commits.contains(&Some(m.commit.clone())));
        let name = RepoName::of_remote(repo, "origin");
        let why = "GitHub took more than 5 seconds.".to_string();
        last.zip(name)
            .map(|(m, name)| Taken::Not(m.commit, name.slug().to_string(), why))
            .into_iter()
            .collect()
    });
    let mut said = Vec::new();
    let mut left = Vec::new();
    for one in &done {
        match one {
            Taken::Back(why) => {
                let line = format!("preci: GitHub runs all jobs of this pull request: {why}");
                if !said.contains(&line) {
                    said.push(line);
                }
            }
            Taken::Not(commit, slug, why) => {
                let command = format!("gh variable delete {} -R {slug}", skip::variable(commit));
                left.push(commit.as_str());
                said.push(format!(
                    "preci: GitHub may skip jobs of this pull request that nobody ran with the newest commits of the default branch, and preci couldn't stop that: {why} Run `{command}`, then run your command again."
                ));
            }
        }
    }
    if said.is_empty() {
        return None;
    }
    let mut holds = false;
    if !left.is_empty() {
        let file = PreciPaths::for_repo(repo).state.join("hosted-held");
        let now = left.join(" ");
        holds = std::fs::read_to_string(&file).unwrap_or_default() != now;
        if holds {
            // When preci can't remember that, it would hold the command for ever.
            holds = preci_core::atomic::write(&file, &now).is_ok();
        }
    }
    if holds {
        said.push(
            "preci held this command once for that. A second time it lets the command through."
                .into(),
        );
    }
    let text = said.join("\n") + "\n";
    Some(LeftOut { text, holds })
}

/// What became of a mark for a pull request.
enum Taken {
    /// It is gone, and why it had to go.
    Back(String),
    /// The commit, the repo, and why it is still there.
    Not(String, String, String),
}

/// The commit of the current branch that was pushed last, as far as this clone knows.
fn tracked(repo: &Repo) -> git::Result<Option<String>> {
    match repo.current_branch()? {
        Some(branch) => repo.commit_of(&format!("refs/remotes/origin/{branch}")),
        None => Ok(None),
    }
}

/// The pull request is about what GitHub has of the branch, and there may be a newer commit here, which
/// `gh` pushes first.
fn take_back(repo: &Repo, time: &Time) -> git::Result<Vec<Taken>> {
    let head = repo.head_if_any()?;
    let local: Vec<String> = head.into_iter().chain(tracked(repo)?).collect();
    let mut asked = false;
    for commit in &local {
        asked = asked || asks(repo, commit)?;
    }
    if !asked {
        return Ok(vec![]);
    }
    let name = RepoName::read_of_remote(repo, "origin")?.filter(|n| n.host() == "github.com");
    let (Some(name), Some(rev)) = (name, repo.default_branch()?) else {
        return Ok(vec![]);
    };
    let default = rev.strip_prefix("origin/").unwrap_or(&rev);
    let mut commits = local;
    if let Ok(Some(branch)) = repo.current_branch() {
        let gh = Gh::new(repo, &name, "gh pr create").with_limit(time.left());
        let there = gh.json(&format!("git/ref/heads/{branch}")).ok();
        let there = there.and_then(|v| Some(v["object"]["sha"].as_str()?.to_string()));
        commits
            .extend(there.filter(|id| id.len() >= 40 && id.bytes().all(|b| b.is_ascii_hexdigit())));
    }
    commits.sort();
    commits.dedup();
    Ok(std::thread::scope(|scope| {
        let all: Vec<_> = commits
            .iter()
            .map(|commit| scope.spawn(|| take_back_one(repo, &name, default, commit, time)))
            .collect();
        all.into_iter().filter_map(|t| t.join().ok()?).collect()
    }))
}

fn take_back_one(
    repo: &Repo,
    name: &RepoName,
    default: &str,
    commit: &str,
    time: &Time,
) -> Option<Taken> {
    let gh = Gh::new(repo, name, "gh pr create").with_limit(time.left());
    let variable = skip::variable(commit);
    let failed = |why: String| Some(Taken::Not(commit.into(), name.slug().into(), why));
    let value = match gh.json(&format!("actions/variables/{variable}")) {
        Ok(answer) => answer["value"].as_str().unwrap_or_default().to_string(),
        Err(GhError::NotFound) => return None,
        Err(e) => {
            let mine = Mark::last(repo).filter(|m| m.commit == commit && m.pulls);
            return mine.and_then(|_| failed(gh.explain(&e)));
        }
    };
    let (entries, run) = value.split_once(' ').unwrap_or((&value, ""));
    let is_pull = |entry: &&str| entry.starts_with("pull_request:");
    if !entries.split_inclusive(';').any(|e| is_pull(&e)) {
        return None;
    }
    let why = has_main(repo, &gh.with_limit(time.left()), default, commit).err()?;
    let kept: String = entries
        .split_inclusive(';')
        .filter(|e| !is_pull(e))
        .collect();
    let gh = Gh::new(repo, name, "gh pr create").with_limit(time.left());
    let done = match kept.is_empty() {
        true => gh.delete_variable(&variable),
        false => gh.set_variable(&variable, &format!("{kept} {run}")),
    };
    match done {
        Ok(()) | Err(GhError::NotFound) => Some(Taken::Back(why)),
        Err(e) => failed(gh.explain(&e)),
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
        .held_output(Input::Nothing);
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
        .held_output(Input::Nothing);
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
    let git = |e: GitError| with_next_step(&e.in_short(), "Run `git status`.");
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
/// the oldest above [`MOST`], [`ALL_MARKS`] and [`ALL_VARIABLES`]. Without that they would fill the space that the repo has for its own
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
    let is_mark = |v: &serde_json::Value| {
        let id = v["name"].as_str().and_then(|n| n.strip_prefix(VARIABLE));
        // Only what preci names so.
        id.is_some_and(|id| id.len() >= 40 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    let own: usize = all
        .iter()
        .filter(|v| !is_mark(v))
        .map(size_of_variable)
        .sum();
    let own = own + gh.size_of_organization_variables();
    let mut room = ALL_MARKS.min(ALL_VARIABLES.saturating_sub(own));
    let mut marks: Vec<(String, OffsetDateTime, bool, usize)> = all
        .iter()
        .filter_map(|v| {
            let name = v["name"].as_str()?;
            // Never the one that was just set.
            let is_mine = mine
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case(name));
            if !is_mark(v) {
                return None;
            }
            if is_mine {
                room = room.saturating_sub(size_of_variable(v));
                return None;
            }
            let at = OffsetDateTime::parse(v["updated_at"].as_str()?, &Rfc3339).ok()?;
            let value = v["value"].as_str().unwrap_or_default();
            let replaced = of_branch
                .iter()
                .flatten()
                .any(|start| value.starts_with(start.as_str()));
            Some((name.to_string(), at, replaced, size_of_variable(v)))
        })
        .collect();
    // The newest first.
    marks.sort_by_key(|(_, at, ..)| std::cmp::Reverse(*at));
    let now = OffsetDateTime::now_utc();
    let mut gone = 0;
    let mut kept = 0;
    for (name, at, replaced, size) in marks {
        if !replaced && now - at < KEEP && kept < MOST - 1 && size <= room {
            kept += 1;
            room -= size;
        } else if gh.delete_variable(&name).is_ok() {
            gone += 1;
        }
    }
    // What this clone knows about them ends with them.
    let dir = PreciPaths::for_repo(repo).state.join("hosted-sent");
    for file in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let age = file.metadata().and_then(|m| m.modified());
        let age = age.ok().and_then(|at| at.elapsed().ok());
        if age.is_some_and(|age| age > KEEP) {
            let _ = std::fs::remove_file(file.path());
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
