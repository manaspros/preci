//! Which hosted jobs a passing run on a computer can stand in for, and the lines in the workflow
//! file that make GitHub skip exactly those.
//!
//! Before a push preci writes a repo variable for the commit that names the jobs whose checks
//! passed here ([`variable`], [`entry`]). The condition of a job looks it up. GitHub answers it
//! without starting a runner, and when there is no such variable the job runs.
//!
//! A job counts only when preci understands all of it (the list is in `skip/known.rs`) and each step
//! that checks something is a check of this repo, too. Everything else keeps running, with the reason.
//!
//! [`HostedFile::plan`] says what preci would make of a file. [`judge`] looks at the files as they
//! are on a commit, and trusts nothing in them that isn't what preci would have written.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use preci_core::config::{CheckDef, Config, Os, PullRequests, Where};
use preci_core::hash::canonical_hash;
use serde_norway::Value;

use super::hosted::{events_of, not_a_check};
use super::{Job, Outer, Step, WRAPPERS, Workflow, is_posix, is_setup, may_write, names_in};
use super::{first_line, needs_github, runs, stringify_env, with_shell};
use crate::condition::{Facts, Runs};
use crate::{Why, shell, verdict};

mod edit;
mod known;
mod ours;
mod prepares;
mod reads;

pub use edit::{Changed, claim, skip_pull_requests, take_out};
pub use known::Version;
use ours::{AFTER, Ours, expression};

/// The system and the processor of a computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Computer {
    pub os: Os,
    /// It has an ARM processor.
    pub arm: bool,
}

/// The computer that GitHub gives to `ubuntu-latest`, `windows-latest` or `macos-latest`.
impl From<Os> for Computer {
    fn from(os: Os) -> Computer {
        let arm = os == Os::Macos;
        Computer { os, arm }
    }
}

/// The repo variable for `commit`.
pub fn variable(commit: &str) -> String {
    format!("{VARIABLE}{commit}")
}

/// What the names of all these variables start with.
pub const VARIABLE: &str = "PRECI_PASSED_";

/// What starts a workflow for a branch, as GitHub names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Push,
    PullRequest,
}

/// What the value of the variable holds for one job that passed. One entry is only about one kind
/// of event, because GitHub tests a pull request together with the default branch.
pub fn entry(event: Event, branch: &str, file: &str, job: &str) -> String {
    format!("{}{file}/{job};", entries_of(event, branch))
}

/// How all entries of `branch` start.
pub fn entries_of(event: Event, branch: &str) -> String {
    match event {
        Event::Push => format!("push:refs/heads/{branch}:"),
        Event::PullRequest => format!("pull_request:{branch}:"),
    }
}

/// One workflow file.
#[derive(Debug)]
pub struct HostedFile {
    /// Such as `ci.yml`.
    pub file: String,
    /// What GitHub calls it.
    pub name: String,
    pub jobs: Vec<HostedJob>,
    /// Why no job of it can be skipped.
    never: Option<String>,
    pushes: Pushes,
    /// A pull request starts it.
    pulls: bool,
    /// The first thing at its top that preci doesn't understand.
    unknown: Option<String>,
    /// What it is as a whole.
    about: super::hosted::HostedWorkflow,
    /// A mark is used in another place than the `if:` of a job.
    strange: bool,
}

/// The pushes that start a workflow.
#[derive(Debug)]
enum Pushes {
    None,
    All,
    /// Only to these.
    To(Vec<String>),
}

#[derive(Debug)]
pub struct HostedJob {
    pub id: String,
    /// What GitHub calls it.
    pub title: String,
    /// What its runner is. `None`: preci can't tell.
    pub on: Option<Computer>,
    /// Tool versions that the job asks for.
    pub versions: Vec<Version>,
    /// The commands that put more tools there, such as `rustup default 1.80`.
    pub prepares: Vec<String>,
    /// What keeps it running whatever the checks here are.
    pub kept: Option<Kept>,
    /// Why nothing here can stand in for it.
    never: Option<String>,
    /// It publishes, deploys or may write, so preci doesn't touch it.
    acts: bool,
    steps: Vec<Check>,
    /// Steps that preci can't compare with a check, by their first line.
    unknown: Vec<String>,
    /// The files that its installs read.
    reads: Vec<String>,
    needs: Vec<String>,
    /// Its own `if:`, as an expression, without what preci added.
    condition: Option<String>,
    /// preci's condition, which may be the one of another job when this one is a copy.
    ours: Option<Ours>,
    /// The text of an `if:` that uses marks and that preci didn't write like this.
    odd: Option<String>,
    /// Another job can use something that it leaves behind.
    leaves: bool,
    /// It looks at the jobs that it needs.
    reads_needs: bool,
}

/// Why GitHub always runs a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// It deploys, publishes or may write.
    Acts,
    /// preci doesn't know something in it.
    Unknown,
    /// Something else, such as a matrix.
    Other,
}

/// A step that checks something.
#[derive(Debug)]
struct Check {
    /// The command, or the command line that an action stands for.
    text: String,
    dir: Option<String>,
    env: BTreeMap<String, String>,
    shell: Option<String>,
    /// It needs a value that only GitHub has.
    github: bool,
    /// The first line, and a short hash of everything that the step says.
    says: String,
    /// Which step of the job it is, from 0.
    at: usize,
}

/// What happens to one job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Planned {
    /// GitHub skips it after a passing run here. `checks` stand in for its steps.
    Skipped {
        checks: BTreeSet<String>,
        /// It waits for another one that can be skipped.
        after_skipped: bool,
    },
    /// Its checks run here, but on another system or processor than the job has.
    OtherSystem { on: Computer, claims: Vec<Claim> },
    /// Somebody said that a check stands in for a step, and the step is another one now.
    Changed { claims: Vec<Claim> },
    /// It keeps running, and has to be told that it may although a job before it was skipped.
    RunsAfter,
    /// It keeps running, for this reason.
    Runs(String),
}

/// What a check has to say in `.preci.yml` to stand in for a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub check: String,
    /// `ci.yml/test: npm test #1f3a9c02`. The number is about the whole step, so a step that
    /// changes needs a new yes.
    pub step: String,
}

/// `claim` without the number at its end.
fn without_hash(claim: &str) -> &str {
    match claim.rsplit_once(" #") {
        Some((text, hash)) if is_hash(hash) => text,
        _ => claim,
    }
}

fn is_hash(text: &str) -> bool {
    text.len() == 8 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

pub type Plan = Vec<(String, Planned)>;

const UNKNOWN: &str = "preci doesn't know";

/// Read the workflow `text` called `file`. `root`: the repo, for the scripts that a step calls.
pub fn read(root: &Path, file: &str, text: &str) -> Result<HostedFile, String> {
    let workflow: Workflow = serde_norway::from_str(text).map_err(|e| e.to_string())?;
    let raw: Value = serde_norway::from_str(text).map_err(|e| e.to_string())?;
    let events = events_of(workflow.on.as_ref());
    let has = |event: &str| events.iter().any(|(e, _)| e == event);
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let mut seen = BTreeSet::new();
    let twins = !workflow
        .jobs
        .keys()
        .all(|id| seen.insert(id.to_lowercase()));
    let never = if !has("push") && !has("pull_request") {
        Some("no push or pull request starts it".to_string())
    } else if let Some(other) = ["pull_request_target", "workflow_call"]
        .into_iter()
        .find(|e| has(e))
    {
        Some(format!("it runs on `{other}`, too"))
    } else if !file.chars().all(plain) {
        Some("its file name has characters that a condition can't hold".to_string())
    } else if twins {
        // GitHub compares without regard to case.
        Some("two of its jobs have the same name but for the case".to_string())
    } else {
        None
    };
    let pushes = match events.iter().find(|(e, _)| e == "push") {
        None => Pushes::None,
        Some((_, None)) => Pushes::All,
        Some((_, Some(filter))) => match filter.get("branches") {
            Some(list) => Pushes::To(names_in(Some(list))),
            // Then only tags start it.
            None if filter.get("tags").is_some() && filter.get("branches-ignore").is_none() => {
                Pushes::None
            }
            None => Pushes::All,
        },
    };
    let jobs: Vec<HostedJob> = workflow
        .jobs
        .iter()
        .map(|(id, job)| read_job(root, id, job, &workflow, &raw["jobs"][id.as_str()]))
        .collect();
    let unknown = known::workflow(&raw);
    let mut rest = raw;
    edit::strip_conditions(Some(&mut rest));
    let about = super::hosted::read(root, file, text)?;
    Ok(HostedFile {
        file: file.to_string(),
        name: about.name.clone(),
        jobs,
        never,
        pushes,
        pulls: has("pull_request"),
        unknown,
        about,
        strange: uses_marks(&serde_norway::to_string(&rest).unwrap_or_default()),
    })
}

/// Whether `text` looks up a mark, in whatever way.
fn uses_marks(text: &str) -> bool {
    // GitHub takes the name of a variable in any case.
    text.to_uppercase().contains(VARIABLE)
}

fn read_job(root: &Path, id: &str, job: &Job, workflow: &Workflow, raw: &Value) -> HostedJob {
    let title = job.name.as_ref().and_then(Value::as_str).unwrap_or(id);
    let some = |value: &Option<Value>| value.as_ref().is_some_and(|v| !v.is_null());
    let writes = may_write(job.permissions.as_ref().or(workflow.permissions.as_ref()));
    let outer = Outer::default()
        .with(&workflow.env, workflow.defaults.as_ref())
        .with(&job.env, job.defaults.as_ref());

    let on = raw["runs-on"].as_str().and_then(Computer::of_runner);
    let mut not_known = known::job(raw);
    let mut never = None;
    let mut acts = false;
    let mut act = |never: &mut Option<String>, why: String| {
        acts = true;
        never.get_or_insert(why);
    };
    if some(&job.environment) {
        act(&mut never, "it uses a deploy environment".into());
    }
    if [id, title].into_iter().any(verdict::names_a_release) {
        act(
            &mut never,
            "its name says that it publishes or deploys".into(),
        );
    }
    if writes {
        act(&mut never, "it may write to GitHub".into());
    }
    if let Some(uses) = &job.uses {
        act(&mut never, format!("it calls another workflow, `{uses}`"));
    }
    let mut steps = Vec::new();
    let mut unknown = Vec::new();
    let mut reads = Vec::new();
    let mut leaves = raw.get("outputs").is_some_and(|o| !o.is_null());
    let mut versions = Vec::new();
    let mut prepares = Vec::new();
    // What every step can depend on: the runner, and what the steps that check nothing put there.
    let mut around = vec![serde_norway::to_string(&raw["runs-on"]).unwrap_or_default()];
    let all = || {
        let raw = raw["steps"].as_sequence().into_iter().flatten();
        job.steps.iter().zip(raw)
    };
    for (step, raw) in all() {
        let named = step.run.as_deref().or(step.uses.as_deref());
        let named = first_line(named.unwrap_or("?")).trim();
        not_known = not_known.or_else(|| known::step(raw, named));
        let mut env = outer.env.clone();
        env.extend(stringify_env(&step.env));
        if let Some(uses) = &step.uses {
            match known::action(root, uses, &raw["with"], &env) {
                Ok(one) => {
                    leaves |= one.stores;
                    if one.scripts {
                        not_known = not_known.or_else(|| prepares::own_code(root, "", true));
                    }
                    if !one.tools.is_empty() {
                        around.extend(one.tools);
                        around.extend(expression(step.condition.as_ref()));
                    }
                    versions.extend(one.versions);
                    reads.extend(one.reads);
                }
                Err(why) => {
                    not_known.get_or_insert(why);
                }
            }
        }
        if let Some(text) = &step.run {
            reads.extend(reads::of_text(text));
            let dir = step.working_directory.as_ref().or(outer.dir.as_ref());
            let dir = dir.map_or("", String::as_str);
            match reads::requirements(root, dir, text) {
                Ok(more) => reads.extend(more),
                Err(why) => {
                    not_known.get_or_insert(why);
                }
            }
            let mut lines = prepares::lines(text);
            lines.retain(|line| {
                let Some(one) = prepares::known(line) else {
                    return false;
                };
                if one.packages {
                    not_known = not_known
                        .take()
                        .or_else(|| prepares::own_code(root, dir, one.scripts));
                }
                reads.extend(one.paths);
                if one.shown {
                    prepares.push(line.clone());
                }
                true
            });
            if !lines.is_empty() {
                let shell = step.shell.as_ref().or(outer.shell.as_ref());
                let when = expression(step.condition.as_ref());
                around.push(canonical_hash(&(lines, dir, &env, shell, when)));
            }
        }
    }
    for (at, (step, raw)) in all().enumerate() {
        match read_step(root, step, &raw["with"], &outer, &around) {
            Ok(check) => {
                // What runs only after a failure is missed by nobody when the checks passed.
                let check = check.filter(|_| !only_after_a_failure(step));
                steps.extend(check.map(|check| Check { at, ..check }));
            }
            Err((acts, why)) => {
                let named = step.run.as_deref().or(step.uses.as_deref());
                unknown.extend(named.map(|n| first_line(n).trim().to_string()));
                match acts {
                    true => act(&mut never, why),
                    false => {
                        never.get_or_insert(why);
                    }
                }
            }
        }
    }
    // An action that isn't on the list could do anything, so it counts as one that acts. For people
    // it is one that preci doesn't know.
    let deploys = acts && !never.as_deref().is_some_and(|w| w.starts_with(UNKNOWN));
    let mut kept = never.as_ref().map(|_| match (deploys, acts) {
        (true, _) => Kept::Acts,
        (false, true) => Kept::Unknown,
        (false, false) => Kept::Other,
    });
    if never.is_none() {
        kept = Some(Kept::Other);
        never = if some(&job.strategy) {
            Some("it is a matrix, and GitHub names a skipped matrix job differently, so a required check would wait forever".into())
        } else if some(&job.services) {
            Some("it has `services:`, which don't run here".into())
        } else if some(&job.container) {
            Some("it runs in a `container:`".into())
        } else if not_known.is_some() {
            kept = Some(Kept::Unknown);
            not_known
        } else if steps.is_empty() {
            Some("preci knows no check in it".into())
        } else {
            kept = None;
            None
        };
    }
    let all = expression(job.condition.as_ref());
    let ours = all.as_deref().and_then(Ours::read);
    let odd = all.clone().filter(|c| ours.is_none() && uses_marks(c));
    HostedJob {
        id: id.to_string(),
        title: title.to_string(),
        on,
        versions,
        prepares,
        kept,
        never,
        acts,
        steps,
        unknown,
        reads,
        needs: names_in(job.needs.as_ref()),
        condition: match &ours {
            Some(ours) => ours.own.clone(),
            None => all,
        },
        ours,
        odd,
        leaves,
        reads_needs: reads_needs(raw),
    }
}

/// Whether an expression in `job` uses the results of other jobs, in whatever way: `needs.test.result`,
/// `needs['test']`, `toJSON(needs)`.
fn reads_needs(job: &Value) -> bool {
    let has = |text: &str| {
        let part = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
        let words = text.split(|c| !part(c));
        words.into_iter().any(|w| {
            w.split('.')
                .next()
                .is_some_and(|w| w.eq_ignore_ascii_case("needs"))
        })
    };
    match job {
        Value::String(text) => text
            .split("${{")
            .skip(1)
            .any(|after| has(after.split("}}").next().unwrap_or(after))),
        Value::Sequence(all) => all.iter().any(reads_needs),
        Value::Mapping(map) => map.iter().any(|(key, value)| match value {
            // An `if:` is an expression without the signs, too.
            Value::String(text) if key.as_str() == Some("if") => has(text),
            value => reads_needs(value),
        }),
        _ => false,
    }
}

/// Whether a step runs only when something failed. What the condition says about the event or the
/// branch doesn't count: a mark holds for every one of them.
fn only_after_a_failure(step: &Step) -> bool {
    let text = step.condition.as_ref().and_then(Value::as_str);
    runs(step.condition.as_ref(), &Facts::default()) == Runs::No
        && !text.is_some_and(|t| t.contains('.'))
}

/// The check in a step, if it has one. `Err`: whether the step does something for others, and why
/// nothing here can stand in for it.
fn read_step(
    root: &Path,
    step: &Step,
    given: &Value,
    outer: &Outer,
    around: &[String],
) -> Result<Option<Check>, (bool, String)> {
    let mut env = outer.env.clone();
    env.extend(stringify_env(&step.env));
    let dir = step.working_directory.clone().or_else(|| outer.dir.clone());
    if let Some(uses) = &step.uses {
        let name = uses.split('@').next().unwrap_or(uses).to_lowercase();
        if let Some((_, cli, _)) = WRAPPERS.iter().find(|(wrapper, ..)| *wrapper == name) {
            let text = cli.join(" ");
            // Its settings can make it stricter, so then the check here has to say that it is the same.
            let more = given.as_mapping().into_iter().flatten();
            let github = more
                .into_iter()
                .any(|(key, _)| !key.as_str().is_some_and(|k| k.ends_with("version")));
            let says = says(&text, step, given, None, &env, None, around);
            return Ok(Some(Check {
                text,
                dir: None,
                env,
                shell: None,
                github,
                says,
                at: 0,
            }));
        }
        if !is_setup(&name) {
            // It could send a coverage report, a message or a release.
            return Err((true, format!("{UNKNOWN} what `{uses}` does")));
        }
        return Ok(None);
    }
    let Some(text) = step.run.as_deref().filter(|t| !t.trim().is_empty()) else {
        return Ok(None);
    };
    let first = first_line(text).trim();
    let shell = step.shell.as_ref().or(outer.shell.as_ref());
    if shell.is_some_and(|s| !is_posix(s)) {
        return Err((false, format!("`{first}` is written for another shell")));
    }
    if let Some(reason) = not_a_check(root, text, dir.as_deref(), &env) {
        // What only isn't understood can still be a check of this repo.
        let known = [
            Why::Unclear,
            Why::Rewrites,
            Why::OnlyOnGitHub,
            Why::Services,
            Why::Database,
            Why::EndToEnd,
        ];
        if !known.contains(&reason.why) {
            return Err((true, format!("`{}`: {}", reason.line, reason.why.text())));
        }
    } else if prepares::only(text) {
        return Ok(None);
    }
    Ok(Some(Check {
        github: needs_github(text, dir.as_deref(), &env).is_some(),
        says: says(
            text.trim(),
            step,
            given,
            dir.as_deref(),
            &env,
            shell,
            around,
        ),
        text: text.trim().to_string(),
        shell: shell.cloned(),
        dir,
        env,
        at: 0,
    }))
}

/// `npm test #1f3a9c02`: the first line for people, and a number for all that the step says, and for
/// the computer and the tools that it runs with (`around`).
fn says(
    text: &str,
    step: &Step,
    given: &Value,
    dir: Option<&str>,
    env: &BTreeMap<String, String>,
    shell: Option<&String>,
    around: &[String],
) -> String {
    let given = serde_norway::to_string(given).unwrap_or_default();
    let all = canonical_hash(&(text, &step.uses, given, dir, env, shell, around));
    format!("{} #{}", first_line(text).trim(), &all[..8])
}

/// The runners of GitHub, each list with what they are. A bigger one has the name that its owner gave
/// it, and any image. See
/// https://docs.github.com/en/actions/reference/runners/github-hosted-runners and
/// https://docs.github.com/en/actions/reference/runners/larger-runners
const RUNNERS: &[(Os, bool, &str)] = &[
    (
        Os::Linux,
        false,
        "ubuntu-latest ubuntu-26.04 ubuntu-24.04 ubuntu-22.04",
    ),
    (
        Os::Linux,
        true,
        "ubuntu-26.04-arm ubuntu-24.04-arm ubuntu-22.04-arm",
    ),
    (
        Os::Windows,
        false,
        "windows-latest windows-2025 windows-2025-vs2026 windows-2022",
    ),
    (Os::Windows, true, "windows-11-arm windows-11-vs2026-arm"),
    (
        Os::Macos,
        true,
        "macos-latest macos-26 macos-15 macos-latest-xlarge macos-26-xlarge macos-15-xlarge",
    ),
    (
        Os::Macos,
        false,
        "macos-26-intel macos-15-intel macos-latest-large macos-26-large macos-15-large",
    ),
];

fn system_of(runner: &str) -> Option<Os> {
    Computer::of_runner(runner).map(|c| c.os)
}

impl Computer {
    /// What a runner of GitHub is, by its name.
    fn of_runner(name: &str) -> Option<Computer> {
        let found = RUNNERS
            .iter()
            .find(|(.., names)| names.split_whitespace().any(|n| n == name));
        found.map(|&(os, arm, _)| Computer { os, arm })
    }
}

/// Whether the condition can only hold on the default branch or for a tag. Neither ever gets a mark.
fn never_marked(condition: &str, default: &str) -> bool {
    const TAG: &str = "startsWith(github.ref, 'refs/tags/')";
    let text = condition.replace(TAG, "TAG");
    if text.contains(['(', ')']) || text.contains("||") {
        return false;
    }
    text.split("&&").map(str::trim).any(|part| {
        part == "TAG"
            || part == format!("github.ref == 'refs/heads/{default}'")
            || part == format!("github.ref_name == '{default}'")
    })
}

/// `always()` and the like, which change what a job does after one that failed or was skipped.
fn asks_for_status(condition: &str) -> bool {
    let low = condition.to_lowercase();
    ["always", "failure", "cancelled", "success"]
        .iter()
        .any(|f| low.contains(&format!("{f}(")) || low.contains(&format!("{f} (")))
}

/// `a waits for it, …, and would be skipped, too`
fn lost(job: &HostedJob, why: &str) -> String {
    format!(
        "`{}` waits for it, {why}, and would be skipped, too",
        job.id
    )
}

impl HostedFile {
    /// What a claim says about each step of `job` that checks something.
    #[cfg(test)]
    pub(crate) fn says(&self, job: &str) -> Vec<String> {
        let jobs = self.jobs.iter().filter(|j| j.id == job);
        jobs.flat_map(|j| j.steps.iter().map(|s| s.says.clone()))
            .collect()
    }

    /// Which step of `job` a claim that says `says` is about, while the step is still that one.
    pub(crate) fn step_of(&self, job: &str, says: &str) -> Option<usize> {
        let job = self.jobs.iter().find(|j| j.id == job)?;
        job.steps.iter().find(|s| s.says == says).map(|s| s.at)
    }

    /// Whether a push or a pull request starts it.
    pub fn starts_by_itself(&self) -> bool {
        self.pulls || !matches!(self.pushes, Pushes::None)
    }

    pub fn starts_on_pull_requests(&self) -> bool {
        self.pulls
    }

    /// Whether a push to another branch than `default` starts it. On the default one GitHub always
    /// runs everything.
    pub fn starts_on_pushes(&self, default: &str) -> bool {
        match &self.pushes {
            Pushes::None => false,
            Pushes::All => true,
            Pushes::To(branches) => branches.iter().any(|b| b != default),
        }
    }

    /// The jobs whose `if:` has preci's condition for them.
    pub fn prepared(&self) -> Vec<&str> {
        let prepared = self.jobs.iter().filter(|j| self.is_prepared(j));
        prepared.map(|j| j.id.as_str()).collect()
    }

    fn is_prepared(&self, job: &HostedJob) -> bool {
        let ours = job.ours.as_ref();
        ours.is_some_and(|o| o.is_for(&self.file, &job.id))
    }

    /// What keeps `job` running whatever the checks here are.
    pub fn kept(&self, job: &HostedJob) -> Option<Kept> {
        let unknown = self.unknown.as_ref().map(|_| Kept::Unknown);
        let never = self.never.as_ref().map(|_| Kept::Other);
        job.kept.or(unknown).or(never)
    }

    /// What happens to each job, in the order of the file, when the checks of `config` run on
    /// `here`. `default`: the default branch.
    pub fn plan(&self, config: &Config, here: impl Into<Computer>, default: &str) -> Plan {
        self.plan_without(config, here.into(), default, &BTreeMap::new())
    }

    /// The same, when the jobs in `fixed` can't be changed, each with the reason.
    fn plan_without(
        &self,
        config: &Config,
        here: Computer,
        default: &str,
        fixed: &BTreeMap<String, String>,
    ) -> Plan {
        let pulls = self.pulls && config.hosted_pull_requests == PullRequests::Skip;
        let only = match (self.starts_on_pushes(default) || pulls, self.pulls) {
            (true, _) => None,
            (false, false) => Some(format!("it only runs on `{default}`")),
            (false, true) => Some(
                "only pull requests start it before a merge, and GitHub runs those in full".into(),
            ),
        };
        let mut out: Plan = Vec::new();
        for job in &self.jobs {
            let planned = match only.as_ref().or(fixed.get(&job.id)) {
                Some(why) => Planned::Runs(why.clone()),
                None => self.plan_job(job, config, here),
            };
            out.push((job.id.clone(), planned));
        }
        self.settle(
            &mut out,
            |job, skipped| {
                if fixed.contains_key(&job.id) {
                    return Some("which preci can't edit");
                }
                let told = job.condition.is_none() || self.runs_after(job);
                (!told && !skipped.contains(&job.id)).then_some("which has an `if:` of its own")
            },
            default,
        );
        let skipped = skipped_in(&out);
        for (id, planned) in &mut out {
            let Some(job) = self.jobs.iter().find(|j| j.id == *id) else {
                continue;
            };
            let after = self.before(job).iter().any(|b| skipped.contains(b));
            match planned {
                Planned::Skipped { after_skipped, .. } => *after_skipped = after,
                Planned::Runs(_) | Planned::OtherSystem { .. } | Planned::Changed { .. }
                    if after && job.condition.is_none() =>
                {
                    *planned = Planned::RunsAfter;
                }
                _ => {}
            }
        }
        out
    }

    /// Its `if:` lets it run after a skipped job.
    fn runs_after(&self, job: &HostedJob) -> bool {
        job.ours.as_ref().is_some_and(|o| o.after) || job.condition.as_deref() == Some(AFTER)
    }

    /// A job is skipped when one before it was, however far back. So everything after a skipped job
    /// has to be safe. To leave one alone can make another one safe, or not. `missed` says why a
    /// job would be missed that waits for a skipped one.
    fn settle(
        &self,
        out: &mut Plan,
        missed: impl Fn(&HostedJob, &BTreeSet<String>) -> Option<&'static str>,
        default: &str,
    ) {
        loop {
            let skipped = skipped_in(out);
            let found = skipped.iter().find_map(|id| {
                let leaves = self.jobs.iter().any(|j| j.id == *id && j.leaves);
                let mut after = self.jobs.iter().filter(|j| self.before(j).contains(id));
                after.find_map(|j| {
                    let condition = j.condition.as_ref();
                    if condition.is_some_and(|c| never_marked(c, default)) {
                        return None;
                    }
                    let why = if j.acts {
                        Some("which preci doesn't touch")
                    } else if leaves || j.reads_needs {
                        Some("which uses its result")
                    } else {
                        missed(j, &skipped)
                    };
                    Some((id.clone(), lost(j, why?)))
                })
            });
            let Some((id, why)) = found else { return };
            for (other, planned) in out.iter_mut() {
                if *other == id {
                    *planned = Planned::Runs(why.clone());
                }
            }
        }
    }

    /// All jobs that have to end before `job`.
    fn before(&self, job: &HostedJob) -> BTreeSet<String> {
        let mut all = BTreeSet::new();
        let mut next = job.needs.clone();
        while let Some(id) = next.pop() {
            if let Some(job) = self.jobs.iter().find(|j| j.id == id)
                && all.insert(id)
            {
                next.extend(job.needs.clone());
            }
        }
        all
    }

    fn plan_job(&self, job: &HostedJob, config: &Config, here: Computer) -> Planned {
        let never = self.never.as_ref().or(job.never.as_ref());
        if let Some(why) = never.or(self.unknown.as_ref()) {
            return Planned::Runs(why.clone());
        }
        if let Some(own) = &job.condition {
            if own.contains("${{") {
                return Planned::Runs(
                    "its own `if:` mixes text and `${{ }}`, so preci can't add to it".into(),
                );
            }
            if asks_for_status(own) {
                return Planned::Runs(format!("its own `if: {own}` asks how other jobs ended"));
            }
        }
        let Some(on) = job.on else {
            return Planned::Runs("preci can't tell which system its runner has, because its name isn't one of GitHub's".into());
        };
        let mut checks = BTreeSet::new();
        let (mut elsewhere, mut changed) = (Vec::new(), Vec::new());
        for step in &job.steps {
            let claim = format!("{}/{}: {}", self.file, job.id, step.says);
            let claim_by = |check: &String| Claim {
                check: check.clone(),
                step: claim.clone(),
            };
            let who_says = |about: &dyn Fn(&String) -> bool| -> Vec<String> {
                local(config, here.os)
                    .filter(|(_, def)| def.replaces.iter().any(about))
                    .map(|(name, _)| name.clone())
                    .collect()
            };
            let claimed = who_says(&|said| *said == claim);
            if !claimed.is_empty() {
                checks.extend(claimed);
                continue;
            }
            // Said about the step as it was.
            let before = who_says(&|said| without_hash(said) == without_hash(&claim));
            match step.same_as(config, here.os, Some(on.os)) {
                Some(same) => {
                    if on != here {
                        let list = match before.is_empty() {
                            true => &mut elsewhere,
                            false => &mut changed,
                        };
                        list.extend(same.iter().map(claim_by));
                    }
                    checks.extend(same);
                }
                None if !before.is_empty() => changed.extend(before.iter().map(claim_by)),
                None => {
                    let first = without_hash(&step.says);
                    return Planned::Runs(format!("no check here runs `{first}`"));
                }
            }
        }
        if !changed.is_empty() {
            changed.append(&mut elsewhere);
            Planned::Changed { claims: changed }
        } else if !elsewhere.is_empty() {
            Planned::OtherSystem {
                on,
                claims: elsewhere,
            }
        } else {
            Planned::Skipped {
                checks,
                after_skipped: false,
            }
        }
    }

    /// The steps that no check here does, such as `ci.yml/test: npm test`.
    pub fn not_here(&self, config: &Config, here: Computer) -> Vec<String> {
        let here = here.os;
        let mut out = Vec::new();
        for job in &self.jobs {
            let missing = job.steps.iter().filter(|step| {
                let claim = format!("{}/{}: {}", self.file, job.id, step.says);
                let claimed = local(config, here).any(|(_, def)| def.replaces.contains(&claim));
                !claimed && step.same_as(config, here, job.on.map(|c| c.os)).is_none()
            });
            let missing = missing.map(|step| without_hash(&step.says).to_string());
            let all = missing.chain(job.unknown.iter().cloned());
            out.extend(all.map(|step| format!("{}/{}: {step}", self.file, job.id)));
        }
        out
    }
}

fn skipped_in(plan: &Plan) -> BTreeSet<String> {
    plan.iter()
        .filter(|(_, p)| matches!(p, Planned::Skipped { .. }))
        .map(|(id, _)| id.clone())
        .collect()
}

/// The checks that run on this computer.
fn local(config: &Config, here: Os) -> impl Iterator<Item = (&String, &CheckDef)> {
    config.checks.iter().filter(move |(_, def)| {
        def.r#where == Where::Local && (def.os.is_empty() || def.os.contains(&here))
    })
}

impl Check {
    /// The checks that run the same: one for the whole step, or one for each of its lines.
    fn same_as(&self, config: &Config, here: Os, os: Option<Os>) -> Option<BTreeSet<String>> {
        if self.github {
            return None;
        }
        let find = |text: &str| {
            local(config, here)
                .find(|(_, def)| self.is(text, def, os))
                .map(|(name, _)| name.clone())
        };
        if let Some(whole) = find(&self.text) {
            return Some(BTreeSet::from([whole]));
        }
        let lines: Vec<&str> = self
            .text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        let mut out = BTreeSet::new();
        for line in lines {
            // Not one line of a loop or of a longer command.
            words_of(line)?;
            if prepares::known(line).is_none() {
                out.insert(find(line)?);
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// `os`: that of the job, whose own shell a step has when it names none.
    fn is(&self, text: &str, def: &CheckDef, os: Option<Os>) -> bool {
        // They change how a program prints.
        const NO_MATTER: &[&str] = &["CARGO_TERM_COLOR", "FORCE_COLOR", "NO_COLOR", "TERM"];
        let folder = |dir: &str| {
            let parts = dir
                .split(['/', '\\'])
                .filter(|p| !p.is_empty() && *p != ".");
            parts.map(str::to_string).collect::<Vec<_>>()
        };
        let there = folder(self.dir.as_deref().unwrap_or(""));
        let here = def.cwd.as_ref().map(|d| folder(&d.to_string_lossy()));
        let settings = |env: &BTreeMap<String, String>| -> BTreeMap<String, String> {
            let matters = env.iter().filter(|(k, v)| {
                // Both sides have this one: GitHub sets it, and so does preci for such a check.
                let same = k.as_str() == "CI" && v.as_str() == "true";
                !same && !NO_MATTER.contains(&k.as_str())
            });
            matters.map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        if there != here.unwrap_or_default() || settings(&self.env) != settings(&def.env) {
            return false;
        }
        let words = words_of(text);
        let [script] = def.run.as_slice() else {
            return words.is_some_and(|w| w == def.run);
        };
        if !def.shell {
            return words.is_some_and(|w| w == def.run);
        }
        // One plain command ends as it ends, in any shell.
        let (given, body) = strictness(script);
        if words.is_some() {
            return body == text;
        }
        // PowerShell reads the text in another way.
        if self.shell.is_none() && os == Some(Os::Windows) {
            return false;
        }
        let (wanted, _) = strictness(&with_shell(text, self.shell.as_ref()));
        body == text && given >= wanted
    }
}

/// How soon a script ends at a failure: 0 at its end, 1 at the first command, 2 also in a pipe. And
/// its text without the line that says so.
fn strictness(script: &str) -> (u8, &str) {
    let script = script.trim();
    let (said, body) = [("set -eo pipefail\n", 2), ("set -e\n", 1)]
        .iter()
        .find_map(|(start, level)| Some((*level, script.strip_prefix(start)?)))
        .unwrap_or((0, script));
    // preci runs more than one line as GitHub's `shell: bash` does.
    let lines = script.lines().count() > 1;
    (if lines { 2 } else { said }, body.trim())
}

/// The words of `line` when it is one plain command.
fn words_of(line: &str) -> Option<Vec<String>> {
    const SHELL: &[&str] = &[
        "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
        "{", "}", "!", "function", "export", "set", "cd", "pushd", "popd",
    ];
    if line.contains([
        ';', '&', '|', '<', '>', '(', ')', '`', '$', '*', '?', '\\', '\n',
    ]) {
        return None;
    }
    let mut commands = shell::commands(line)?;
    let one = commands.pop().filter(|_| commands.is_empty())?;
    let first = one.words.first()?;
    (!SHELL.contains(&first.as_str())).then_some(one.words)
}

// ---------------------------------------------------------------------------------------------
// The mark

/// What the workflows of a commit are judged by.
pub struct Now<'a> {
    pub config: &'a Config,
    pub here: Computer,
    pub default: &'a str,
    /// Why a check says nothing good about the commit. `None`: it does.
    pub fails: &'a dyn Fn(&str) -> Option<String>,
    /// The files in which the commit differs from the default branch.
    pub changed: &'a [String],
    /// The workflow files of the default branch. GitHub starts a workflow after another one only
    /// from there.
    pub there: &'a [(String, String)],
}

/// Another one of `files` whose name is `file` but for the case. GitHub compares an entry without
/// regard to it, so the two would share one.
pub fn twin<'a>(files: &'a [(String, String)], file: &str) -> Option<&'a str> {
    let same = |name: &str| name != file && name.to_lowercase() == file.to_lowercase();
    let mut names = files.iter().map(|(name, _)| name.as_str());
    names.find(|name| same(name))
}

/// What a passing run means for one job.
#[derive(Debug)]
pub struct Verdict {
    pub file: String,
    pub job: String,
    /// Its `if:` has preci's condition.
    pub prepared: bool,
    /// A push to a branch starts it.
    pub push: bool,
    pub pull_request: bool,
    /// Why GitHub has to run it. `None`: it can be skipped.
    pub runs: Option<String>,
}

/// Which jobs of `files` (name and text) can be skipped, exactly as they are. Whatever isn't what
/// preci would have written gets no mark: a condition is evaluated on GitHub, by its text, and not
/// as it was meant.
pub fn judge(root: &Path, files: &[(String, String)], now: &Now) -> Vec<Verdict> {
    let mut read_all = Vec::new();
    let mut strange: Option<String> = None;
    for (file, text) in files {
        match read(root, file, text) {
            Ok(read) => read_all.push(read),
            Err(_) if uses_marks(text) => {
                strange.get_or_insert(format!("preci can't read {file}, which uses marks, too"));
            }
            Err(_) => {}
        }
    }
    let known: Vec<String> = read_all
        .iter()
        .flat_map(|f| f.jobs.iter().map(move |j| target(&f.file, &j.id)))
        .collect();
    // Which entries make somebody else react, and who that is.
    let mut asked: BTreeMap<String, String> = BTreeMap::new();
    for file in &read_all {
        if file.strange {
            strange.get_or_insert(format!(
                "{} uses marks in a way that preci didn't write",
                file.file
            ));
        }
        for job in &file.jobs {
            let me = format!("`{}/{}`", file.file, job.id);
            if let Some(ours) = &job.ours
                && !ours.is_for(&file.file, &job.id)
            {
                asked
                    .entry(target(&ours.file, &ours.job))
                    .or_insert(format!("{me} asks for its mark, too"));
            }
            let Some(odd) = &job.odd else { continue };
            // Where people find it.
            let mut lines = files
                .iter()
                .filter(|(name, _)| *name == file.file)
                .flat_map(|(_, text)| text.lines());
            let line = lines.position(|l| ours::in_line(l).as_ref() == Some(odd));
            let me = match line {
                Some(at) => format!("{me} (line {})", at + 1),
                None => me,
            };
            let odd = odd.to_lowercase();
            let named: Vec<&String> = known.iter().filter(|t| odd.contains(*t)).collect();
            if named.is_empty() || named.len() != odd.matches("vars").count() {
                strange.get_or_insert(format!(
                    "the `if:` of {me} uses marks in a way that preci didn't write"
                ));
            }
            for one in named {
                asked
                    .entry(one.clone())
                    .or_insert(format!("the `if:` of {me} is not as preci wrote it"));
            }
        }
    }
    let there = now.there.iter();
    let there: Vec<_> = there
        .filter_map(|(file, text)| super::hosted::read(root, file, text).ok())
        .collect();
    let mut out = Vec::new();
    for file in read_all.iter().filter(|f| f.starts_by_itself()) {
        let here = read_all.iter().map(|f| &f.about);
        let follower = here
            .chain(&there)
            .find(|w| w.starts_after(&file.name, &file.file));
        let path = format!(".github/workflows/{}", file.file);
        let of_file = strange.clone().or_else(|| {
            let follower = follower?;
            Some(format!(
                "`{}` starts after this workflow and looks at how it ended",
                follower.name
            ))
        });
        let of_file = of_file.or_else(|| {
            let twin = twin(files, &file.file)?;
            Some(format!(
                "only the case of its file name tells it from {twin}"
            ))
        });
        let of_file = of_file.or_else(|| {
            let differs = now.changed.contains(&path);
            differs.then(|| format!("the file differs from `{}`", now.default))
        });
        let mut plan: Plan = Vec::new();
        for job in &file.jobs {
            let why = of_file
                .clone()
                .or_else(|| asked.get(&target(&file.file, &job.id)).cloned())
                .or_else(|| file.why_not(job, now));
            plan.push((
                job.id.clone(),
                match why {
                    Some(why) => Planned::Runs(why),
                    None => file.plan_job(job, now.config, now.here),
                },
            ));
        }
        for (_, planned) in &mut plan {
            if let Planned::Skipped { checks, .. } = planned
                && let Some(why) = checks.iter().find_map(|c| (now.fails)(c))
            {
                *planned = Planned::Runs(why);
            }
        }
        file.settle(
            &mut plan,
            |job, skipped| {
                let safe = skipped.contains(&job.id) || file.runs_after(job);
                (!safe).then_some("without a condition that lets it run then")
            },
            now.default,
        );
        out.extend(plan.into_iter().map(|(id, planned)| Verdict {
            prepared: file.jobs.iter().any(|j| j.id == id && uses(j)),
            file: file.file.clone(),
            job: id,
            push: file.starts_on_pushes(now.default),
            pull_request: file.pulls,
            runs: match planned {
                Planned::Skipped { .. } => None,
                Planned::OtherSystem { .. } => {
                    Some("it is for another system or processor, and no check says that it counts for it".into())
                }
                Planned::Changed { .. } => {
                    Some("a step changed after a check said that it stands in for it".into())
                }
                Planned::RunsAfter => Some("nothing here stands in for it".into()),
                Planned::Runs(why) => Some(why),
            },
        }));
    }
    out
}

/// Somebody meant this job to be skipped.
fn uses(job: &HostedJob) -> bool {
    job.ours.is_some() || job.odd.is_some()
}

/// How an entry names a job, in lower case because GitHub compares without regard to it.
fn target(file: &str, job: &str) -> String {
    format!(":{file}/{job};").to_lowercase()
}

impl HostedFile {
    /// Why the condition of `job` on the commit is no reason to skip it.
    fn why_not(&self, job: &HostedJob, now: &Now) -> Option<String> {
        let ours = match (&job.ours, &job.odd) {
            (Some(ours), _) if ours.is_for(&self.file, &job.id) => ours,
            (Some(ours), _) => {
                return Some(format!(
                    "its `if:` asks for the mark of `{}/{}`",
                    ours.file, ours.job
                ));
            }
            (None, Some(_)) => return Some("its `if:` is not as preci wrote it".into()),
            (None, None) => return Some("it doesn't have the condition".into()),
        };
        if ours.default != now.default {
            return Some(format!("its `if:` is about the branch `{}`", ours.default));
        }
        let file = reads::first_changed(&job.reads, now.changed)?;
        Some(format!(
            "`{file}` changed, and only GitHub installs from it"
        ))
    }
}

/// The checks of `config` that stand in for a hosted job with preci's condition. They run with `CI`
/// set, as the steps do on GitHub.
pub fn stand_ins(
    root: &Path,
    files: &[(String, String)],
    config: &Config,
    here: Computer,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (file, text) in files.iter().filter(|(_, text)| uses_marks(text)) {
        let Ok(read) = read(root, file, text) else {
            continue;
        };
        for job in read.jobs.iter().filter(|j| uses(j)) {
            if let Planned::Skipped { checks, .. } = read.plan_job(job, config, here) {
                out.extend(checks);
            }
        }
    }
    out
}
