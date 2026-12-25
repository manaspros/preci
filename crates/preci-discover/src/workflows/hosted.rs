//! Whether a workflow file does nothing but check, so that GitHub may do without it.
//!
//! The opposite question to [`super::discover`]: not what can run here, but what would be missing
//! if GitHub didn't run it. Whatever isn't clearly a check, or the preparation of one, is a reason
//! to keep it.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::Path;

use preci_core::git::Repo;
use serde_norway::Value;

use super::{Job, WRAPPERS, Workflow, is_setup, may_write, stringify_env};
use crate::{DiscoverError, NotHere, Why, files, shell, shows, verdict};

/// One workflow file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedWorkflow {
    /// What GitHub calls it.
    pub name: String,
    /// Why it does more than check pushes and pull requests. `None`: it only checks.
    pub keep: Option<String>,
    /// Names of the checks that its jobs report.
    pub checks: Vec<CheckName>,
    /// The workflows that this one starts after (`workflow_run`).
    pub after: Vec<String>,
}

/// The name of a job's check on GitHub, as far as the file tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckName {
    title: String,
    matrix: bool,
}

impl HostedWorkflow {
    /// Whether it starts after the workflow `name` in the file `file`, such as `ci.yml`. For one
    /// without a `name:` GitHub uses the path of its file.
    pub fn starts_after(&self, name: &str, file: &str) -> bool {
        let is = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
        self.after.iter().any(|one| {
            // GitHub doesn't say whether a pattern works here, so one may mean any workflow.
            one.contains(['*', '?', '[', '+', '!'])
                || is(one, name)
                || is(one, file)
                || is(one, &format!(".github/workflows/{file}"))
        })
    }
}

/// Text, a number, or yes and no.
pub(super) fn plain(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

impl CheckName {
    /// Whether the check that GitHub calls `context` can come from this job. A name that only
    /// GitHub can work out matches everything that starts the same.
    pub fn may_be(&self, context: &str) -> bool {
        match self.title.split_once("${{") {
            Some((start, _)) => context.starts_with(start),
            None => {
                context == self.title
                    || (self.matrix && context.starts_with(&format!("{} (", self.title)))
            }
        }
    }
}

/// Read the workflow `text`, called `file` (such as `ci.yml`). `root`: the repo, for the scripts that
/// a step calls. `Err` says why the file can't be read.
pub fn read(root: &Path, file: &str, text: &str) -> Result<HostedWorkflow, String> {
    let workflow: Workflow = serde_norway::from_str(text).map_err(|e| e.to_string())?;
    let name = workflow
        .name
        .as_ref()
        .and_then(plain)
        .filter(|n| !n.is_empty());
    let name = name.unwrap_or_else(|| file.to_string());
    let checks = workflow
        .jobs
        .iter()
        .map(|(id, job)| CheckName {
            title: title_of(id, job),
            matrix: job.strategy.is_some(),
        })
        .collect();
    let on = workflow.on.as_ref();
    let after = on
        .and_then(|on| on.get("workflow_run"))
        .and_then(|run| run.get("workflows"));
    Ok(HostedWorkflow {
        keep: keep_events(on)
            .or_else(|| {
                (verdict::names_a_release(file) || verdict::names_a_release(&name))
                    .then(|| "its name says that it publishes or deploys".to_string())
            })
            .or_else(|| keep_jobs(root, &workflow)),
        after: match after {
            Some(Value::Sequence(all)) => all.iter().filter_map(plain).collect(),
            Some(one) => plain(one).into_iter().collect(),
            None => vec![],
        },
        checks,
        name,
    })
}

fn title_of(id: &str, job: &Job) -> String {
    let name = job.name.as_ref().and_then(Value::as_str);
    name.unwrap_or(id).to_string()
}

/// A reason in what starts the workflow.
fn keep_events(on: Option<&Value>) -> Option<String> {
    let events = events_of(on);
    for (event, filter) in &events {
        let tags = filter.is_some_and(|f| f.get("tags").is_some());
        match event.as_str() {
            "push" if tags => return Some("it runs for tags, too".into()),
            "push" | "pull_request" | "workflow_dispatch" => {}
            "schedule" => return Some("it runs on a schedule".into()),
            other => return Some(format!("it runs on `{other}`, too")),
        }
    }
    let checks_code = |(event, _): &(String, _)| event == "push" || event == "pull_request";
    (!events.iter().any(checks_code)).then(|| "no push or pull request starts it".into())
}

/// What starts the workflow, each with its filter.
pub(super) fn events_of(on: Option<&Value>) -> Vec<(String, Option<&Value>)> {
    let name = |v: &Value| v.as_str().unwrap_or("?").to_string();
    match on {
        Some(Value::String(one)) => vec![(one.clone(), None)],
        Some(Value::Sequence(all)) => all.iter().map(|v| (name(v), None)).collect(),
        Some(Value::Mapping(map)) => map.iter().map(|(k, v)| (name(k), Some(v))).collect(),
        _ => vec![],
    }
}

/// Why a command is more than a check on a machine that is thrown away. To install something or to
/// set git up is no loss when the checks don't run. Of several reasons the heaviest one counts, so
/// that harm never hides behind something that is only not understood.
pub(super) fn not_a_check(
    root: &Path,
    text: &str,
    dir: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Option<NotHere> {
    const FINE: &[Why] = &[Why::Installs, Why::Settings];
    let of_env = env.iter().filter_map(|(name, value)| {
        let one = BTreeMap::from([(name.clone(), value.clone())]);
        verdict::judge_env(&one).err()
    });
    of_env
        .chain(verdict::judge_but(text, dir, FINE).err())
        .chain(verdict::production(text, env))
        .chain(shows::on_github(root, dir, text, FINE))
        .chain(unread(root))
        .min_by_key(|reason| Reverse(reason.why.weight()))
}

/// A file of the repo that a step may use and that can't be read now. The next question reads again.
pub(super) fn unread(root: &Path) -> Option<NotHere> {
    if files::all_read() {
        return None;
    }
    let unknown = |path: &str| NotHere::new(Why::Unclear, format!("{path}: preci can't read it"));
    let why = match Repo::discover(root) {
        Ok(Some(repo)) => match files::unread(&repo) {
            Ok(()) => return None,
            Err(DiscoverError::Io { path, .. }) => unknown(&path),
            Err(_) => unknown("."),
        },
        _ => unknown("."),
    };
    shows::forget();
    Some(why)
}

/// Whether each command of a step is one that preci knows as a check, or as one that only prepares.
/// `Some(true)` when one of them is a check. That it runs here unasked is another question, which
/// only [`crate::known`] answers.
fn understood(text: &str) -> Option<bool> {
    let mut any = false;
    for command in shell::commands(text)? {
        let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
        let words = verdict::without_keywords(&words);
        let kind = crate::infer_kind(&words.join(" "));
        let check = verdict::works_on_the_project(words, kind);
        if !check && !verdict::is_glue(words) && !verdict::prepares_or_publishes(words) {
            return None;
        }
        any |= check;
    }
    Some(any)
}

fn keep_jobs(root: &Path, workflow: &Workflow) -> Option<String> {
    let mut any = false;
    for (id, job) in &workflow.jobs {
        match keep_job(root, id, job, workflow) {
            Ok(checks) => any |= checks,
            Err(why) => return Some(format!("job `{id}`: {why}")),
        }
    }
    (!any).then(|| "preci knows no check in it".to_string())
}

/// Whether the job checks something, or why it has to stay.
fn keep_job(root: &Path, id: &str, job: &Job, workflow: &Workflow) -> Result<bool, String> {
    if let Some(environment) = job.environment.as_ref().filter(|e| !e.is_null()) {
        let name = environment.get("name").unwrap_or(environment).as_str();
        return Err(format!("it uses the environment `{}`", name.unwrap_or("?")));
    }
    if [id, &title_of(id, job)]
        .into_iter()
        .any(verdict::names_a_release)
    {
        return Err("its name says that it publishes or deploys".into());
    }
    if may_write(job.permissions.as_ref().or(workflow.permissions.as_ref())) {
        return Err("it may write to GitHub".into());
    }
    if let Some(uses) = &job.uses {
        return Err(format!("it calls another workflow, `{uses}`"));
    }
    let run_defaults =
        |d: &Option<super::Defaults>| d.as_ref().and_then(|d| d.run.as_ref()).cloned();
    let (inner, outer) = (
        run_defaults(&job.defaults),
        run_defaults(&workflow.defaults),
    );
    let default = |get: fn(&super::RunDefaults) -> &Option<String>| {
        inner
            .as_ref()
            .and_then(|d| get(d).clone())
            .or_else(|| outer.as_ref().and_then(|d| get(d).clone()))
    };
    let mut any = false;
    // Also the steps that run only after a failure: a message to someone is no check.
    for step in &job.steps {
        if let Some(uses) = &step.uses {
            let name = uses.split('@').next().unwrap_or(uses).to_lowercase();
            if WRAPPERS.iter().any(|(wrapper, ..)| *wrapper == name) {
                any = true;
            } else if !is_setup(&name) {
                return Err(format!("preci doesn't know what `{uses}` does"));
            }
        }
        let Some(run) = &step.run else { continue };
        let first = super::first_line(run).trim().to_string();
        let shell = step.shell.clone().or_else(|| default(|d| &d.shell));
        if shell.is_some_and(|s| !super::is_posix(&s)) {
            return Err(format!("`{first}` is written for another shell"));
        }
        let mut env = stringify_env(&workflow.env);
        env.extend(stringify_env(&job.env));
        env.extend(stringify_env(&step.env));
        let dir = step
            .working_directory
            .clone()
            .or_else(|| default(|d| &d.working_directory));
        let text = without_matrix(run)
            .ok_or_else(|| format!("`{first}` needs values that only GitHub has"))?;
        if let Some(reason) = not_a_check(root, &text, dir.as_deref(), &env) {
            return Err(format!("`{}`: {}", reason.line, reason.why.text()));
        }
        any |= understood(&text).ok_or_else(|| {
            format!(
                "`{}`: {}",
                super::first_line(&text).trim(),
                Why::Unclear.text()
            )
        })?;
    }
    Ok(any)
}

/// `text` with a word that no list knows in place of each value of the matrix. `None` when it has
/// another expression.
fn without_matrix(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("${{") {
        let (inner, after) = after.split_once("}}")?;
        let inner = inner.trim();
        let key = inner.strip_prefix("matrix.")?;
        let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        if !key.chars().all(plain) {
            return None;
        }
        out.push_str(before);
        out.push_str("zzz");
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}
