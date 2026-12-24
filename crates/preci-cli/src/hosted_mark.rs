//! Before a push: tell GitHub which hosted jobs already passed here, so that it skips exactly
//! those.
//!
//! The mark is a repo variable for the commit, and `preci hosted` put a condition that looks it up
//! into the workflow file. The commit isn't changed. Whatever goes wrong here, the push goes ahead
//! and GitHub runs everything: a job is only ever skipped for a check that passed on exactly the
//! files that are pushed.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use preci_agents::signoff::{is_pushed, other_files};
use preci_core::config::{Config, Os};
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::proc::command;
use preci_core::repo_name::RepoName;
use preci_core::report::{CheckStatus, RunReport, SkipReason, name_some};
use preci_discover::skip::{self, HostedFile, Planned, VARIABLE};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::cmd::ci::gh::{Gh, GhError};

/// A push doesn't wait longer for GitHub.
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

/// Set the mark for `HEAD`, which is about to be pushed to `branches` of `remote` and whose checks
/// just passed. Returns what to say about it: which jobs GitHub skips, or why it runs them all.
pub(crate) fn before_push(
    repo: &Repo,
    branches: &[String],
    remote: Option<&str>,
) -> Option<String> {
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
    let remote = remote.unwrap_or("origin");
    let name = RepoName::of_remote(repo, remote).filter(|n| n.host() == "github.com")?;
    let all = |why: String| Some(format!("preci: GitHub runs all jobs of this push: {why}"));
    let (run, config) = match passing_run(repo, &rev, &default) {
        Ok(found) => found,
        Err(why) => return all(why),
    };
    let jobs = jobs_of(repo, &files, &rev, &default, &run, &config);
    if jobs.skipped.is_empty() {
        return jobs
            .why
            .map(|why| format!("preci: GitHub runs all jobs of this push. {why}"));
    }
    let value: String = branches
        .iter()
        .flat_map(|b| {
            jobs.skipped
                .iter()
                .map(|(file, job)| skip::entry(b, file, job))
        })
        .collect();
    let started = Instant::now();
    let gh = Gh::new(repo, &name, "git push").with_limit(LIMIT);
    let head = repo.head().ok()?;
    if let Err(why) = has_main(repo, &gh, &default, &head) {
        return all(why);
    }
    // Both questions share the time that a push waits.
    let left = LIMIT.saturating_sub(started.elapsed());
    let gh = gh.with_limit(left.max(Duration::from_secs(1)));
    if let Err(e) = gh.set_variable(&skip::variable(&head), &format!("{value} {}", run.id.0)) {
        return all(match e {
            GhError::NoRight | GhError::NotFound => format!(
                "your `gh` login may not write to {}, so preci can't tell it what passed here. Ask for write access, or run `gh auth status`.",
                name.slug()
            ),
            e => gh.explain(&e),
        });
    }
    let names = |list: &[(String, String)]| -> Vec<String> {
        list.iter()
            .map(|(file, job)| format!("{file}/{job}"))
            .collect()
    };
    let mark = Mark {
        commit: head,
        branch: branches[0].clone(),
        run: run.id.0.clone(),
        skipped: names(&jobs.skipped),
    };
    if let Ok(text) = serde_json::to_vec(&mark) {
        let _ = preci_core::atomic::write(&Mark::file(repo), text);
    }
    clean_later(repo, remote);
    let total = jobs.skipped.len() + jobs.running.len();
    let mut said = format!(
        "preci: {} of {total} jobs skipped on GitHub, checked here.",
        jobs.skipped.len()
    );
    if !jobs.running.is_empty() {
        said.push_str(&format!(
            " Still running there: {}.",
            name_some(&names(&jobs.running))
        ));
    }
    if let Some(why) = jobs.why {
        said.push_str(&format!(" {why}"));
    }
    Some(said)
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

/// The checks of `run` that say something good about the commit.
fn passed(run: &RunReport) -> BTreeSet<&str> {
    let good = |status| match status {
        CheckStatus::Passed | CheckStatus::Cached => true,
        // What the change doesn't touch is as good as it is on the base, and that was checked only
        // when a remote has it.
        CheckStatus::Skipped(SkipReason::PathsUnaffected | SkipReason::Condition) => {
            run.base_pushed
        }
        _ => false,
    };
    let checks = run.checks.iter();
    checks
        .filter(|c| good(c.status) && c.quarantined.is_empty())
        .map(|c| c.name.as_str())
        .collect()
}

#[derive(Default)]
struct Jobs {
    skipped: Vec<(String, String)>,
    /// Only those that a push or a pull request starts.
    running: Vec<(String, String)>,
    /// Why one that has the condition runs all the same.
    why: Option<String>,
}

fn jobs_of(
    repo: &Repo,
    files: &[(String, String)],
    rev: &str,
    default: &str,
    run: &RunReport,
    config: &Config,
) -> Jobs {
    let passed = passed(run);
    let mut out = Jobs::default();
    for (file, text) in files {
        let read: HostedFile = match skip::read(&repo.root, file, text) {
            Ok(read) if read.starts_by_itself() => read,
            _ => continue,
        };
        let path = format!(".github/workflows/{file}");
        let same = repo.show(rev, &path).ok().flatten().as_ref() == Some(text);
        let prepared = read.prepared();
        for (id, planned) in read.plan(config, here(), default) {
            let job = (file.clone(), id.clone());
            if !prepared.contains(&id.as_str()) {
                out.running.push(job);
                continue;
            }
            let why = match planned {
                _ if !same => format!("the file differs from `{default}`"),
                Planned::Skipped { checks, .. } => {
                    match checks.iter().find(|c| !passed.contains(c.as_str())) {
                        None => {
                            out.skipped.push(job);
                            continue;
                        }
                        Some(check) => format!("the check `{check}` did not pass here"),
                    }
                }
                Planned::OtherSystem { .. } => {
                    "it is for another system, and no check says that it counts for it".into()
                }
                Planned::RunsAfter => "nothing here stands in for it".into(),
                Planned::Runs(why) => why,
            };
            out.why.get_or_insert_with(|| {
                format!("`{file}/{id}` runs, because {why}. To see the plan, run `preci hosted`.")
            });
            out.running.push(job);
        }
    }
    out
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
    let branch = last.as_ref().map(|m| format!("refs/heads/{}:", m.branch));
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
            let replaced = branch
                .as_ref()
                .is_some_and(|b| value.starts_with(b.as_str()));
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
