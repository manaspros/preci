//! Which hosted jobs a passing run on a computer can stand in for, and the lines in the workflow
//! file that make GitHub skip exactly those.
//!
//! Before a push preci writes a repo variable for the commit that names the jobs whose checks
//! passed here ([`variable`], [`entry`]). The condition of a job looks it up. GitHub answers it
//! without starting a runner, and when there is no such variable the job runs.
//!
//! A job counts only when preci understands all of it and each step that checks something is a
//! check of this repo, too. Everything else keeps running, with the reason.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use preci_core::config::{CheckDef, Config, Os, Where};
use serde_norway::Value;

use super::hosted::{events_of, not_a_check};
use super::{Job, Outer, Step, WRAPPERS, Workflow, is_posix, is_setup, may_write, names_in};
use super::{first_line, needs_github, runs, stringify_env};
use crate::condition::Runs;
use crate::{Why, shell, verdict};

/// Ends each line that preci adds to a file, so that [`take_out`] finds it again.
const ADDED: &str = " # added by preci hosted";
/// Starts the comment that keeps a line which preci replaced.
const BEFORE: &str = "# before preci hosted: ";
/// Around a job that preci split off.
const BLOCK: (&str, &str) = (
    "# start of a job added by preci hosted",
    "# end of a job added by preci hosted",
);

/// Lets a job run although one before it was skipped.
const AFTER: &str = "!failure() && !cancelled()";

/// The repo variable for `commit`.
pub fn variable(commit: &str) -> String {
    format!("{VARIABLE}{commit}")
}

/// What the names of all these variables start with.
pub const VARIABLE: &str = "PRECI_PASSED_";

/// What the value of the variable holds for one job that passed.
pub fn entry(branch: &str, file: &str, job: &str) -> String {
    format!("refs/heads/{branch}:{file}/{job};")
}

/// One workflow file.
#[derive(Debug)]
pub struct HostedFile {
    /// Such as `ci.yml`.
    pub file: String,
    pub jobs: Vec<HostedJob>,
    /// Why no job of it can be skipped.
    never: Option<String>,
    /// The branches whose pushes start it, when nothing else does.
    branches: Option<Vec<String>>,
    /// A person can start it by hand, and then it has to run.
    by_hand: bool,
    /// A push or a pull request starts it.
    by_push: bool,
    /// Whether all of it only checks: [`super::hosted`].
    only_checks: bool,
}

#[derive(Debug)]
pub struct HostedJob {
    pub id: String,
    /// What GitHub calls it.
    pub title: String,
    /// The system of its runner. `None`: preci can't tell.
    pub os: Option<Os>,
    /// Tool versions that the job asks for, such as `node-version 18`.
    pub versions: Vec<String>,
    /// Why nothing here can stand in for it.
    never: Option<String>,
    /// It publishes, deploys or may write, so preci doesn't touch it.
    acts: bool,
    steps: Vec<Check>,
    needs: Vec<String>,
    /// Its own `if:`, as an expression.
    condition: Option<String>,
    /// Its `if:` has preci's condition.
    prepared: bool,
    /// Another job can use something that it leaves behind.
    leaves: bool,
    /// It looks at the jobs that it needs.
    reads_needs: bool,
}

/// A step that checks something.
#[derive(Debug)]
struct Check {
    /// The command, or the command line that an action stands for.
    text: String,
    dir: Option<String>,
    env: BTreeMap<String, String>,
    /// It needs a value that only GitHub has.
    github: bool,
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
    /// Its checks run here, but on another system than the job has.
    OtherSystem { os: Os, claims: Vec<Claim> },
    /// It keeps running, and has to be told that it may although a job before it was skipped.
    RunsAfter,
    /// It keeps running, for this reason.
    Runs(String),
}

/// What a check has to say in `.preci.yml` to stand in for a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub check: String,
    /// `ci.yml/test: npm test`
    pub step: String,
}

pub type Plan = Vec<(String, Planned)>;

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
    let jobs = workflow
        .jobs
        .iter()
        .map(|(id, job)| read_job(root, id, job, &workflow, &raw["jobs"][id.as_str()]))
        .collect();
    Ok(HostedFile {
        file: file.to_string(),
        jobs,
        never,
        branches: events
            .iter()
            .find(|(e, _)| e == "push" && !has("pull_request"))
            .and_then(|(_, filter)| Some(names_in(Some(filter.as_ref()?.get("branches")?)))),
        by_hand: has("workflow_dispatch"),
        by_push: has("push") || has("pull_request"),
        only_checks: super::hosted::read(root, file, text)?.keep.is_none(),
    })
}

fn read_job(root: &Path, id: &str, job: &Job, workflow: &Workflow, raw: &Value) -> HostedJob {
    let title = job.name.as_ref().and_then(Value::as_str).unwrap_or(id);
    let some = |value: &Option<Value>| value.as_ref().is_some_and(|v| !v.is_null());
    let writes = may_write(job.permissions.as_ref().or(workflow.permissions.as_ref()));
    let outer = Outer {
        writes,
        env: BTreeMap::new(),
        shell: None,
        dir: None,
    }
    .with(&workflow.env, workflow.defaults.as_ref())
    .with(&job.env, job.defaults.as_ref());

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
    let mut leaves = raw.get("outputs").is_some_and(|o| !o.is_null());
    let mut versions = Vec::new();
    for (step, raw) in job
        .steps
        .iter()
        .zip(raw["steps"].as_sequence().into_iter().flatten())
    {
        let uses = step.uses.as_deref().unwrap_or_default();
        leaves |= uses.to_lowercase().starts_with("actions/upload-artifact");
        for (key, value) in raw["with"].as_mapping().into_iter().flatten() {
            let key = key.as_str().unwrap_or_default();
            let value = match value {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            if key == "toolchain" || key.ends_with("-version") {
                versions.push(format!("{key} {value}"));
            }
        }
        match read_step(root, step, &raw["with"], &outer) {
            Ok(check) => {
                // What runs only after a failure is missed by nobody when the checks passed.
                steps.extend(check.filter(|_| runs(step.condition.as_ref()) != Runs::No));
            }
            Err((true, why)) => act(&mut never, why),
            Err((false, why)) => {
                never.get_or_insert(why);
            }
        }
    }
    if never.is_none() {
        never = if some(&job.strategy) {
            Some("it is a matrix, and GitHub names a skipped matrix job differently, so a required check would wait forever".into())
        } else if some(&job.services) {
            Some("it has `services:`, which don't run here".into())
        } else if some(&job.container) {
            Some("it runs in a `container:`".into())
        } else if steps.is_empty() {
            Some("preci knows no check in it".into())
        } else {
            None
        };
    }
    let text = serde_norway::to_string(raw).unwrap_or_default();
    let condition = expression(job.condition.as_ref());
    HostedJob {
        id: id.to_string(),
        title: title.to_string(),
        os: raw["runs-on"].as_str().and_then(system_of),
        versions,
        never,
        acts,
        steps,
        needs: names_in(job.needs.as_ref()),
        prepared: condition.as_ref().is_some_and(|c| c.contains(VARIABLE)),
        condition,
        leaves,
        reads_needs: text.contains("needs."),
    }
}

/// The check in a step, if it has one. `Err`: whether the step does something for others, and why
/// nothing here can stand in for it.
fn read_step(
    root: &Path,
    step: &Step,
    given: &Value,
    outer: &Outer,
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
            return Ok(Some(Check {
                text,
                dir: None,
                env,
                github,
            }));
        }
        if !is_setup(&name) {
            // It could send a coverage report, a message or a release.
            return Err((true, format!("preci doesn't know what `{uses}` does")));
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
        ];
        if !known.contains(&reason.why) {
            return Err((true, format!("`{}`: {}", reason.line, reason.why.text())));
        }
    } else if verdict::surely_no_check(text) {
        return Ok(None);
    }
    Ok(Some(Check {
        github: needs_github(text, dir.as_deref(), &env).is_some(),
        text: text.trim().to_string(),
        dir,
        env,
    }))
}

fn system_of(runner: &str) -> Option<Os> {
    [
        ("ubuntu-", Os::Linux),
        ("windows-", Os::Windows),
        ("macos-", Os::Macos),
    ]
    .into_iter()
    .find(|(start, _)| runner.starts_with(start))
    .map(|(_, os)| os)
}

/// The text of an `if:` without the `${{ }}` around it.
fn expression(condition: Option<&Value>) -> Option<String> {
    let text = match condition? {
        Value::String(text) => text.trim().to_string(),
        Value::Bool(b) => b.to_string(),
        _ => return None,
    };
    let inner = text.strip_prefix("${{").and_then(|t| t.strip_suffix("}}"));
    Some(match inner.filter(|t| !t.contains("${{")) {
        Some(inner) => inner.trim().to_string(),
        None => text,
    })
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

impl HostedFile {
    /// Whether a push or a pull request starts it.
    pub fn starts_by_itself(&self) -> bool {
        self.by_push
    }

    /// The jobs whose `if:` has preci's condition.
    pub fn prepared(&self) -> Vec<&str> {
        let prepared = self.jobs.iter().filter(|j| j.prepared);
        prepared.map(|j| j.id.as_str()).collect()
    }

    /// What happens to each job, in the order of the file, when the checks of `config` run on
    /// `here`. `default`: the default branch.
    pub fn plan(&self, config: &Config, here: Os, default: &str) -> Plan {
        let mut out: Plan = Vec::new();
        // GitHub always runs everything there, so a condition would do nothing.
        let only = self.branches.as_ref().is_some_and(|b| *b == [default]);
        for job in &self.jobs {
            let planned = match only {
                true => Planned::Runs(format!("it only runs on `{default}`")),
                false => self.plan_job(job, config, here),
            };
            out.push((job.id.clone(), planned));
        }
        // A job is skipped when one before it was, however far back. So everything after a covered
        // job has to be safe. To leave one alone can make another one safe, or not.
        loop {
            let skipped: BTreeSet<String> = out
                .iter()
                .filter(|(_, p)| matches!(p, Planned::Skipped { .. }))
                .map(|(id, _)| id.clone())
                .collect();
            let lost = skipped
                .iter()
                .find_map(|id| Some((id.clone(), self.lost_after(id, &skipped, default)?)));
            let Some((id, why)) = lost else {
                for (id, planned) in &mut out {
                    let job = self.jobs.iter().find(|j| j.id == *id);
                    let after =
                        job.is_some_and(|j| self.before(j).iter().any(|b| skipped.contains(b)));
                    match planned {
                        Planned::Skipped { after_skipped, .. } => *after_skipped = after,
                        Planned::Runs(_) | Planned::OtherSystem { .. }
                            if after && job.is_some_and(|j| j.condition.is_none()) =>
                        {
                            *planned = Planned::RunsAfter;
                        }
                        _ => {}
                    }
                }
                return out;
            };
            for (other, planned) in &mut out {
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

    /// Why a job after `id` would be missed if `id` is skipped.
    fn lost_after(&self, id: &str, skipped: &BTreeSet<String>, default: &str) -> Option<String> {
        let leaves = self.jobs.iter().any(|j| j.id == id && j.leaves);
        let after = self.jobs.iter().filter(|j| self.before(j).contains(id));
        after
            .filter(|j| {
                let only_there = j
                    .condition
                    .as_ref()
                    .is_some_and(|c| never_marked(c, default));
                if only_there {
                    return false;
                }
                let ours = j.prepared || j.condition.as_deref() == Some(AFTER);
                let own = j.condition.is_some() && !skipped.contains(&j.id) && !ours;
                leaves || j.reads_needs || j.acts || own
            })
            .map(|j| {
                let why = match (j.acts, leaves || j.reads_needs) {
                    (true, _) => "which preci doesn't touch",
                    (_, true) => "which uses its result",
                    _ => "which has an `if:` of its own",
                };
                format!("`{}` waits for it, {why}, and would be skipped, too", j.id)
            })
            .next()
    }

    fn plan_job(&self, job: &HostedJob, config: &Config, here: Os) -> Planned {
        if let Some(why) = self.never.as_ref().or(job.never.as_ref()) {
            return Planned::Runs(why.clone());
        }
        if let Some(own) = job.condition.as_ref().filter(|_| !job.prepared)
            && asks_for_status(own)
        {
            return Planned::Runs(format!("its own `if: {own}` asks how other jobs ended"));
        }
        let Some(os) = job.os else {
            return Planned::Runs("preci can't tell which system its runner has".into());
        };
        let mut checks = BTreeSet::new();
        let mut claims = Vec::new();
        for step in &job.steps {
            let first = first_line(&step.text).trim();
            let claim = format!("{}/{}: {first}", self.file, job.id);
            let claimed: Vec<&String> = local(config, here)
                .filter(|(_, def)| def.replaces.contains(&claim))
                .map(|(name, _)| name)
                .collect();
            if !claimed.is_empty() {
                checks.extend(claimed.into_iter().cloned());
                continue;
            }
            let Some(same) = step.same_as(config, here) else {
                return Planned::Runs(format!("no check here runs `{first}`"));
            };
            if os != here {
                claims.extend(same.iter().map(|check| Claim {
                    check: check.clone(),
                    step: claim.clone(),
                }));
            }
            checks.extend(same);
        }
        if claims.is_empty() {
            Planned::Skipped {
                checks,
                after_skipped: false,
            }
        } else {
            Planned::OtherSystem { os, claims }
        }
    }
}

/// The checks that run on this computer.
fn local(config: &Config, here: Os) -> impl Iterator<Item = (&String, &CheckDef)> {
    config.checks.iter().filter(move |(_, def)| {
        def.r#where == Where::Local && (def.os.is_empty() || def.os.contains(&here))
    })
}

impl Check {
    /// The checks that run the same: one for the whole step, or one for each of its lines.
    fn same_as(&self, config: &Config, here: Os) -> Option<BTreeSet<String>> {
        if self.github {
            return None;
        }
        let find = |text: &str| {
            local(config, here)
                .find(|(_, def)| self.is(text, def))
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
            if !verdict::surely_no_check(line) {
                out.insert(find(line)?);
            }
        }
        (!out.is_empty()).then_some(out)
    }

    fn is(&self, text: &str, def: &CheckDef) -> bool {
        // They change how a program prints, and `CI` is set on GitHub anyway.
        const NO_MATTER: &[&str] = &["CI", "CARGO_TERM_COLOR", "FORCE_COLOR", "NO_COLOR", "TERM"];
        let folder = |dir: &str| {
            let parts = dir
                .split(['/', '\\'])
                .filter(|p| !p.is_empty() && *p != ".");
            parts.map(str::to_string).collect::<Vec<_>>()
        };
        let there = folder(self.dir.as_deref().unwrap_or(""));
        let here = def.cwd.as_ref().map(|d| folder(&d.to_string_lossy()));
        let settings = |env: &BTreeMap<String, String>| -> BTreeMap<String, String> {
            let matters = env.iter().filter(|(k, _)| !NO_MATTER.contains(&k.as_str()));
            matters
                // What the step can't do without is `github`.
                .filter(|(_, v)| !v.contains("${{"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        if there != here.unwrap_or_default() || settings(&self.env) != settings(&def.env) {
            return false;
        }
        match def.run.as_slice() {
            [script] if def.shell => {
                let own = ["set -eo pipefail\n", "set -e\n"]
                    .iter()
                    .find_map(|start| script.strip_prefix(start));
                own.unwrap_or(script).trim() == text
            }
            words => words_of(text).is_some_and(|w| w == words),
        }
    }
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
// Editing

impl HostedFile {
    /// `text`, the file, with the conditions that `plan` asks for. `Err` when that can't be done
    /// line by line: then the line to add by hand is in it.
    pub fn edit(&self, text: &str, plan: &Plan, default: &str) -> Result<String, String> {
        let mut out = text.to_string();
        for (id, planned) in plan {
            let Some(job) = self.jobs.iter().find(|j| j.id == *id && !j.prepared) else {
                continue;
            };
            let condition = match planned {
                Planned::Skipped { after_skipped, .. } => {
                    self.condition(job, *after_skipped, default)
                }
                Planned::RunsAfter => AFTER.to_string(),
                _ => continue,
            };
            let line = format!("if: ${{{{ {condition} }}}}");
            if job.condition.as_deref() == Some(condition.as_str()) {
                continue;
            }
            let by_hand = || {
                format!(
                    "preci can't edit the job `{id}` in {} without changing more. Add this line to it by hand: {line}",
                    self.file
                )
            };
            let old = job.condition.is_some().then_some("if:");
            out = put(&out, "jobs", id, &line, old).ok_or_else(by_hand)?;
            // Nothing else may have changed.
            let parsed = |t: &str| serde_norway::from_str::<Value>(t).ok();
            let (mut was, mut is) = (parsed(text), parsed(&out));
            for value in [&mut was, &mut is] {
                strip_conditions(value.as_mut());
            }
            let set = parsed(&out).and_then(|v| expression(Some(&v["jobs"][id.as_str()]["if"])));
            if was.is_none() || was != is || set.as_deref() != Some(condition.as_str()) {
                return Err(by_hand());
            }
        }
        Ok(out)
    }

    fn condition(&self, job: &HostedJob, after_skipped: bool, default: &str) -> String {
        let hand = match self.by_hand {
            true => "github.event_name == 'workflow_dispatch' || ",
            false => "",
        };
        let mark = format!(
            "{hand}github.run_attempt > 1 || (github.base_ref != '' && github.base_ref != '{default}') || !contains(vars[format('{VARIABLE}{{0}}', github.event.pull_request.head.sha || github.sha)], format('{{0}}:{}/{};', github.head_ref || github.ref))",
            self.file, job.id
        );
        let mut parts = Vec::new();
        if after_skipped {
            parts.push(AFTER.to_string());
        }
        if let Some(own) = &job.condition {
            parts.push(format!("({own})"));
        }
        if parts.is_empty() {
            return mark;
        }
        parts.push(format!("({mark})"));
        parts.join(" && ")
    }

    /// `text` without runs that nobody needs: one that a newer push replaced is cancelled, and a
    /// commit of a pull request isn't checked twice. Unchanged unless the file only checks and says
    /// nothing about either.
    pub fn tidy(&self, text: &str, default: &str) -> String {
        let Ok(parsed) = serde_norway::from_str::<Value>(text) else {
            return text.to_string();
        };
        if !self.only_checks || self.never.is_some() {
            return text.to_string();
        }
        let end = line_end(text);
        let mut out = text.to_string();
        if parsed.get("concurrency").is_none()
            && let Some(at) = start_of(&out, "jobs:")
        {
            let block = [
                format!("concurrency:{ADDED}"),
                format!(
                    "  group: ${{{{ github.workflow }}}}-${{{{ github.event.pull_request.number || github.ref }}}}{ADDED}"
                ),
                format!(
                    "  cancel-in-progress: ${{{{ github.ref != 'refs/heads/{default}' }}}}{ADDED}"
                ),
            ];
            out.insert_str(at, &(block.join(end) + end));
        }
        // Without filters both start for the same commit, and both report the same checks.
        let events = parsed.get("on").map(|on| events_of(Some(on)));
        let events = events.unwrap_or_default();
        let free = |event: &str| {
            events
                .iter()
                .any(|(e, filter)| e == event && filter.is_none_or(Value::is_null))
        };
        if free("push") && free("pull_request") {
            let branches = format!("    branches: [{default}]{ADDED}");
            if let Some(at) = start_of(&out, "on: [") {
                let old = out[at..].lines().next().unwrap_or_default().to_string();
                let mut lines = vec![format!("{BEFORE}{old}"), format!("on:{ADDED}")];
                for (event, _) in &events {
                    lines.push(format!("  {event}:{ADDED}"));
                    if event == "push" {
                        lines.push(branches.clone());
                    }
                }
                out.replace_range(at..at + old.len(), &lines.join(end));
            } else if let Some(at) = start_of(&out, "on:")
                && let Some(push) = out[at..].find("\n  push:").map(|i| at + i + 1)
            {
                let stop = out[push..].find('\n').map_or(out.len(), |i| push + i + 1);
                out.insert_str(stop, &format!("{branches}{end}"));
            }
        }
        match serde_norway::from_str::<Value>(&out) {
            Ok(after) if after["jobs"] == parsed["jobs"] => out,
            _ => text.to_string(),
        }
    }

    /// `text` with one leg of each matrix over systems as a job of its own, when that leg is for
    /// `here` and nothing else changes: the check keeps its name, and the other legs stay.
    pub fn split(&self, text: &str, here: Os) -> String {
        let mut out = text.to_string();
        for job in &self.jobs {
            if let Some(new) = split_job(&out, job, &self.jobs, here) {
                out = new;
            }
        }
        out
    }
}

fn split_job(text: &str, job: &HostedJob, all: &[HostedJob], here: Os) -> Option<String> {
    let parsed: Value = serde_norway::from_str(text).ok()?;
    let raw = &parsed["jobs"][job.id.as_str()];
    let matrix = raw["strategy"]["matrix"].as_mapping()?;
    let (key, legs) = matrix.iter().next().filter(|_| matrix.len() == 1)?;
    let key = key.as_str()?;
    let legs: Vec<&str> = legs
        .as_sequence()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()?;
    let leg = *legs.iter().find(|l| system_of(l) == Some(here))?;
    let used = format!("${{{{ matrix.{key} }}}}");
    let new_id = format!("{}-{}", job.id, leg.replace('.', "-"));
    let waited = all.iter().any(|j| j.needs.contains(&job.id));
    let taken = all.iter().any(|j| j.id.eq_ignore_ascii_case(&new_id));
    if legs.len() < 2 || raw["runs-on"].as_str() != Some(&used) || waited || taken || job.leaves {
        return None;
    }
    let block = block_of(text, "jobs", &job.id)?;
    let body = &text[block.clone()];
    let end = line_end(text);
    let lines: Vec<&str> = body.lines().collect();
    let child = indent(lines.get(1..)?.iter().find(|l| is_code(l))?);
    // Its own block without `strategy:`.
    let mut copy = Vec::new();
    let mut inside = false;
    for line in &lines[1..] {
        if is_code(line) && indent(line) <= child {
            inside = line.trim_start().starts_with("strategy:");
        }
        if !inside {
            copy.push(line.replace(&used, leg));
        }
    }
    if copy.iter().any(|l| l.contains("matrix.")) {
        return None;
    }
    while copy.last().is_some_and(|l| l.trim().is_empty()) {
        copy.pop();
    }
    if raw["name"].is_null() {
        copy.insert(0, format!("{}name: {} ({leg})", " ".repeat(child), job.id));
    }
    let list = format!("{key}: [");
    let at = lines
        .iter()
        .position(|l| l.trim_start().starts_with(&list))?;
    let rest: Vec<&str> = legs.iter().copied().filter(|l| *l != leg).collect();
    let pad = " ".repeat(indent(lines[at]));
    let mut kept: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    kept[at] = format!(
        "{pad}{BEFORE}{}{end}{pad}{key}: [{}]{ADDED}",
        lines[at].trim_start(),
        rest.join(", ")
    );
    let pad = " ".repeat(indent(lines[0]));
    let mut new = vec![format!("{pad}{}", BLOCK.0), format!("{pad}{new_id}:")];
    new.extend(copy);
    new.push(format!("{pad}{}", BLOCK.1));
    let mut out = text[..block.start].to_string();
    for line in new.iter().chain(&kept) {
        out.push_str(line);
        out.push_str(end);
    }
    out.push_str(&text[block.end..]);
    let after: Value = serde_norway::from_str(&out).ok()?;
    let (mut was, mut is) = (raw.clone(), after["jobs"][new_id.as_str()].clone());
    let steps = |v: &Value| serde_norway::to_string(&v["steps"]).unwrap_or_default();
    let same_steps = steps(&was).replace(&used, leg) == steps(&is);
    let left = after["jobs"][job.id.as_str()]["strategy"]["matrix"][key]
        .as_sequence()?
        .len();
    for job in [&mut was, &mut is] {
        let map = job.as_mapping_mut()?;
        for key in ["steps", "strategy", "name", "runs-on"] {
            map.remove(key);
        }
    }
    let jobs = |v: &Value| v["jobs"].as_mapping().map_or(0, |m| m.len());
    (same_steps && left + 1 == legs.len() && jobs(&after) == jobs(&parsed) + 1)
        .then_some(out)
        .filter(|_| {
            serde_norway::to_string(&was)
                .ok()
                .map(|t| t.replace(&used, leg))
                == serde_norway::to_string(&is).ok()
        })
}

/// `.preci.yml` with `steps` as what `check` stands in for.
pub fn claim(text: &str, check: &str, steps: &[String]) -> Result<String, String> {
    let quoted: Vec<String> = steps
        .iter()
        .map(|s| serde_json::Value::from(s.as_str()).to_string())
        .collect();
    let line = format!("replaces: [{}]", quoted.join(", "));
    let by_hand = || {
        format!(
            "preci can't edit the check `{check}` in .preci.yml. Add this line to it by hand: {line}"
        )
    };
    let parsed = |t: &str| preci_core::config::parse_config(t).ok();
    let was = parsed(text).ok_or_else(by_hand)?;
    if was
        .checks
        .get(check)
        .is_none_or(|def| !def.replaces.is_empty())
    {
        return Err(by_hand());
    }
    let out = put(text, "checks", check, &line, None).ok_or_else(by_hand)?;
    let mut is = parsed(&out).ok_or_else(by_hand)?;
    let def = is.checks.get_mut(check).ok_or_else(by_hand)?;
    if std::mem::take(&mut def.replaces) != steps || is != was {
        return Err(by_hand());
    }
    Ok(out)
}

/// `text` without anything that preci added.
pub fn take_out(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_block = false;
    for line in text.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if bare.trim_start() == BLOCK.0 {
            in_block = true;
        }
        if in_block {
            in_block = bare.trim_start() != BLOCK.1;
        } else if let Some((pad, old)) = bare
            .split_once(BEFORE)
            .filter(|(pad, _)| pad.trim().is_empty())
        {
            out.push_str(pad);
            out.push_str(old);
            out.push_str(&line[bare.len()..]);
        } else if !bare.ends_with(ADDED) {
            out.push_str(line);
        }
    }
    out
}

fn strip_conditions(file: Option<&mut Value>) {
    let jobs = file
        .and_then(|f| f.get_mut("jobs"))
        .and_then(Value::as_mapping_mut);
    for (_, job) in jobs.into_iter().flatten() {
        if let Some(job) = job.as_mapping_mut() {
            job.remove("if");
        }
    }
}

fn line_end(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn is_code(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty() && !line.starts_with('#')
}

/// Where the line that starts with `start` begins, when it stands at the left edge.
fn start_of(text: &str, start: &str) -> Option<usize> {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with(start) {
            return Some(at);
        }
        at += line.len();
    }
    None
}

/// The lines of `section.name` in `text`, from its key up to the next thing beside it.
fn block_of(text: &str, section: &str, name: &str) -> Option<std::ops::Range<usize>> {
    let mut at = start_of(text, &format!("{section}:"))?;
    let mut lines = text[at..].split_inclusive('\n');
    at += lines.next()?.len();
    let (mut own, mut start, mut end) = (None, None, at);
    for line in lines {
        if is_code(line) {
            let depth = indent(line);
            if depth == 0 {
                break;
            }
            let own = *own.get_or_insert(depth);
            if start.is_some() && depth <= own {
                break;
            }
            let key = line
                .trim_start()
                .split('#')
                .next()
                .unwrap_or_default()
                .trim_end();
            let is_it = [
                format!("{name}:"),
                format!("\"{name}\":"),
                format!("'{name}':"),
            ];
            if depth == own && is_it.iter().any(|k| k == key) {
                start = Some(at);
            }
        }
        at += line.len();
        if start.is_some() && is_code(line) {
            end = at;
        }
    }
    start.map(|start| start..end)
}

/// `text` with `line` as the first one of `section.name`, or in place of the line there that starts
/// with `old`.
fn put(text: &str, section: &str, name: &str, line: &str, old: Option<&str>) -> Option<String> {
    let block = block_of(text, section, name)?;
    let end = line_end(text);
    let mut at = block.start;
    let mut lines = text[block].split_inclusive('\n');
    at += lines.next().filter(|l| l.ends_with('\n'))?.len();
    let first = lines.clone().find(|l| is_code(l))?;
    let depth = indent(first);
    let pad = " ".repeat(depth);
    let mut out = text.to_string();
    let Some(old) = old else {
        out.insert_str(at, &format!("{pad}{line}{ADDED}{end}"));
        return Some(out);
    };
    for l in lines {
        if indent(l) == depth && l.trim_start().starts_with(old) {
            let bare = l.trim_end_matches(['\n', '\r']);
            let new = format!("{pad}{BEFORE}{}{end}{pad}{line}{ADDED}", bare.trim_start());
            out.replace_range(at..at + bare.len(), &new);
            return Some(out);
        }
        at += l.len();
    }
    None
}
