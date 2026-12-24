//! `preci policy workflows`: compare the `hosted` list of `.preci.yml` with the workflow files.
//!
//! It reads the files in the working copy, so it says what a commit of them would do. It checks
//! the repo's own list; `hosted` entries that only the org policy has are not seen.
//!
//! GitHub's job names are worked out from `name:`, the job id and a matrix with one key. A matrix
//! with several keys, `include` or a list that only GitHub can work out is left alone.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use clap::Args;
use preci_core::config::{HostedJob, Os, parse_config};
use serde_json::Value;

use super::store::fail;

/// The dispatch input that names the legs the server wants.
const INPUT: &str = "preci_legs";

#[derive(Args, Debug)]
pub struct WorkflowsArgs {
    /// Print a `hosted` block that matches the workflow files.
    #[arg(long)]
    pub fix_list: bool,
}

struct Workflow {
    /// What `on:` says, by trigger name. A trigger without settings is `null`.
    on: BTreeMap<String, Value>,
    jobs: BTreeMap<String, Job>,
}

struct Job {
    /// `None` when the names GitHub will show can't be worked out from the file.
    legs: Option<Vec<Leg>>,
}

struct Leg {
    value: Option<Value>,
    name: String,
    os: Option<Os>,
}

impl Workflow {
    fn runs_on_prs(&self) -> bool {
        self.on.contains_key("pull_request") || self.on.contains_key("pull_request_target")
    }

    fn takes_legs(&self) -> bool {
        self.on
            .get("workflow_dispatch")
            .is_some_and(|d| d["inputs"].get(INPUT).is_some())
    }
}

pub fn workflows(args: WorkflowsArgs) -> i32 {
    let repo = match super::open_repo() {
        Ok(Some(repo)) => repo,
        Ok(None) => return fail(super::NOT_A_REPO.trim_start_matches("preci: ")),
        Err(e) => return fail(format!("{e:#}. Run `preci doctor`.")),
    };
    let hosted = match hosted_list(&repo.root) {
        Ok(hosted) => hosted,
        Err(why) => return fail(why),
    };
    let files = match read_workflows(&repo.root) {
        Ok(files) => files,
        Err(why) => return fail(why),
    };
    if args.fix_list {
        print!("{}", fix_list(&files, &hosted));
        return 0;
    }
    let problems = problems(&files, &hosted);
    if problems.is_empty() {
        println!("The `hosted` list matches the workflow files.");
        return 0;
    }
    fail(format!(
        "{} found between `.preci.yml` and the workflow files:\n- {}\nFix them, using `preci policy workflows --fix-list` for the list itself, then run `preci policy workflows`.",
        if problems.len() == 1 {
            "1 problem".to_string()
        } else {
            format!("{} problems", problems.len())
        },
        problems.join("\n- ")
    ))
}

/// The `hosted` list of the repo's `.preci.yml`. No file is an empty list.
fn hosted_list(root: &Path) -> Result<Vec<HostedJob>, String> {
    let text = match fs::read_to_string(root.join(".preci.yml")) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "`.preci.yml` could not be read: {e}. Run `preci doctor`."
            ));
        }
    };
    parse_config(&text)
        .map(|config| config.hosted)
        .map_err(|e| e.to_string())
}

/// The workflow files by name, such as `ci.yml`.
fn read_workflows(root: &Path) -> Result<BTreeMap<String, Workflow>, String> {
    let dir = root.join(".github/workflows");
    let next = "Fix that, then run `preci policy workflows`.";
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{} could not be read: {e}. {next}", dir.display())),
    };
    let mut files = BTreeMap::new();
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("{} could not be read: {e}. {next}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.ends_with(".yml") || name.ends_with(".yaml")) {
            continue;
        }
        let text = fs::read_to_string(entry.path())
            .map_err(|e| format!("{name} could not be read: {e}. {next}"))?;
        let yaml: Value = serde_norway::from_str(&text)
            .map_err(|e| format!("{name} is not YAML preci can read: {e}. {next}"))?;
        files.insert(name, workflow(&yaml));
    }
    Ok(files)
}

fn workflow(yaml: &Value) -> Workflow {
    let on = match &yaml["on"] {
        Value::String(name) => [(name.clone(), Value::Null)].into(),
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .map(|n| (n.to_string(), Value::Null))
            .collect(),
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        _ => BTreeMap::new(),
    };
    let jobs = yaml["jobs"]
        .as_object()
        .map(|jobs| {
            jobs.iter()
                .map(|(id, body)| (id.clone(), job(id, body)))
                .collect()
        })
        .unwrap_or_default();
    Workflow { on, jobs }
}

fn job(id: &str, body: &Value) -> Job {
    let name = body["name"].as_str();
    let runs_on = body["runs-on"].as_str();
    // A job that calls another workflow is shown as `caller / callee`, which is in that file.
    if body.get("uses").is_some() {
        return Job { legs: None };
    }
    let matrix = &body["strategy"]["matrix"];
    if matrix.is_null() {
        let legs = match name {
            Some(name) if name.contains("${{") => None,
            _ => Some(vec![Leg {
                value: None,
                name: name.unwrap_or(id).to_string(),
                os: runs_on.and_then(os_of),
            }]),
        };
        return Job { legs };
    }
    let Some((key, values)) = one_key(matrix) else {
        return Job { legs: None };
    };
    let legs = values
        .into_iter()
        .map(|value| {
            let word = scalar(&value)?;
            let expression = format!("matrix.{key}");
            let shown = match name {
                Some(name) if name.contains("${{") => substitute(name, &expression, &word)?,
                _ => format!("{} ({word})", name.unwrap_or(id)),
            };
            let os = match runs_on {
                Some(text) if text.contains("${{") => {
                    substitute(text, &expression, &word).and_then(|t| os_of(&t))
                }
                other => other.and_then(os_of),
            };
            Some(Leg {
                value: Some(value),
                name: shown,
                os,
            })
        })
        .collect();
    Job { legs }
}

/// The key and values of a matrix with one key. The values may be written out, or be the default
/// in `${{ fromJSON(inputs.preci_legs || '{...}').key }}`, which is what a push runs.
fn one_key(matrix: &Value) -> Option<(String, Vec<Value>)> {
    let map = matrix.as_object()?;
    let (key, values) = map.iter().next()?;
    if map.len() != 1 || key == "include" || key == "exclude" {
        return None;
    }
    let values = match values {
        Value::Array(values) => values.clone(),
        Value::String(text) => dispatch_default(text)?,
        _ => return None,
    };
    Some((key.clone(), values))
}

fn dispatch_default(expression: &str) -> Option<Vec<Value>> {
    let (_, rest) = expression.split_once(&format!("inputs.{INPUT} || '"))?;
    let (json, rest) = rest.split_once('\'')?;
    let path = rest.trim_start().strip_prefix(')')?.strip_prefix('.')?;
    let field = path.split([' ', '}']).next()?;
    let parsed: Value = serde_json::from_str(json).ok()?;
    parsed[field].as_array().cloned()
}

/// `text` with every `${{ <expression> }}` replaced. `None` if another expression is left.
fn substitute(text: &str, expression: &str, value: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("${{") {
        let (inside, after) = after.split_once("}}")?;
        if inside.trim() != expression {
            return None;
        }
        out.push_str(before);
        out.push_str(value);
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// The operating system of a GitHub-hosted runner label.
fn os_of(label: &str) -> Option<Os> {
    [
        ("ubuntu", Os::Linux),
        ("windows", Os::Windows),
        ("macos", Os::Macos),
    ]
    .into_iter()
    .find_map(|(prefix, os)| label.starts_with(prefix).then_some(os))
}

/// The workflows the list is about: those it names, those that run on PRs and those that the
/// server can already dispatch.
fn problems(files: &BTreeMap<String, Workflow>, hosted: &[HostedJob]) -> Vec<String> {
    let mut problems = Vec::new();
    if hosted.is_empty() {
        problems.push(
            "`.preci.yml` has no `hosted` list, so the server can't run any hosted job for this repo"
                .to_string(),
        );
    }
    let listed = |file: &str| hosted.iter().any(|j| j.id.split('/').next() == Some(file));
    for (file, workflow) in files {
        if workflow.runs_on_prs() {
            problems.push(format!(
                "{file} still runs on every push to a PR. Remove its `pull_request` trigger, so only the server starts it"
            ));
        }
        if !listed(file) {
            continue;
        }
        match workflow.on.get("push") {
            None => problems.push(format!(
                "{file} does not run on a push to the default branch. Add `push: {{ branches: [main] }}` with your branch"
            )),
            Some(push) if every_branch(push) => problems.push(format!(
                "{file} runs on a push to any branch, so it still runs on every push to a PR. Limit `push` to the default branch"
            )),
            Some(_) => {}
        }
        if !workflow.takes_legs() {
            problems.push(format!(
                "{file} has no `{INPUT}` input under `workflow_dispatch`, so the server can't say which legs to run"
            ));
        }
        for (id, job) in &workflow.jobs {
            unlisted(&format!("{file}/{id}"), job, hosted, &mut problems);
        }
    }
    for entry in hosted {
        listed_problem(files, entry, &mut problems);
    }
    problems
}

/// A `push` trigger with no filter, or one that matches every branch.
fn every_branch(push: &Value) -> bool {
    match push["branches"].as_array() {
        Some(branches) => branches
            .iter()
            .any(|b| matches!(b.as_str(), Some("*" | "**"))),
        None => push.get("tags").is_none() && push.get("branches-ignore").is_none(),
    }
}

/// Jobs and legs of a listed workflow that the list does not have.
fn unlisted(id: &str, job: &Job, hosted: &[HostedJob], problems: &mut Vec<String>) {
    let entries: Vec<&HostedJob> = hosted.iter().filter(|j| j.id == id).collect();
    if entries.is_empty() {
        problems.push(format!("`{id}` is not in `hosted`"));
        return;
    }
    for leg in job.legs.iter().flatten() {
        if let Some(value) = &leg.value
            && !entries.iter().any(|e| e.leg.as_ref() == Some(value))
        {
            problems.push(format!(
                "`{id}` leg `{}` is not in `hosted`",
                scalar(value).unwrap_or_default()
            ));
        }
    }
}

fn listed_problem(
    files: &BTreeMap<String, Workflow>,
    entry: &HostedJob,
    problems: &mut Vec<String>,
) {
    let id = &entry.id;
    let (file, name) = id.split_once('/').unwrap_or((id, ""));
    let Some(workflow) = files.get(file) else {
        problems.push(format!(
            "`hosted` lists `{id}`, but there is no .github/workflows/{file}"
        ));
        return;
    };
    let Some(job) = workflow.jobs.get(name) else {
        problems.push(format!(
            "`hosted` lists `{id}`, but {file} has no job `{name}`"
        ));
        return;
    };
    let Some(legs) = &job.legs else {
        return;
    };
    let shown = entry
        .leg
        .as_ref()
        .map(|leg| format!("`{id}` leg `{}`", scalar(leg).unwrap_or_default()))
        .unwrap_or_else(|| format!("`{id}`"));
    let Some(leg) = legs.iter().find(|l| l.value == entry.leg) else {
        let has: Vec<&str> = legs.iter().map(|l| l.name.as_str()).collect();
        problems.push(format!(
            "`hosted` has {shown}, but {file} has no such leg. GitHub shows: {}",
            has.join(", ")
        ));
        return;
    };
    if leg.name != entry.name {
        problems.push(format!(
            "{shown} is named `{}` in `hosted`, but GitHub shows it as `{}`",
            entry.name, leg.name
        ));
    }
}

/// A `hosted` block for every job of the workflows the list is about.
fn fix_list(files: &BTreeMap<String, Workflow>, hosted: &[HostedJob]) -> String {
    let quote = |v: &Value| v.to_string();
    let mut out = String::new();
    for (file, workflow) in files {
        let wanted = workflow.runs_on_prs()
            || workflow.takes_legs()
            || hosted.iter().any(|j| j.id.split('/').next() == Some(file));
        if !wanted {
            continue;
        }
        for (name, job) in &workflow.jobs {
            let id = quote(&Value::from(format!("{file}/{name}")));
            let Some(legs) = &job.legs else {
                out.push_str(&format!(
                    "  # {file}/{name}: preci can't work out its job names. Add them by hand.\n"
                ));
                continue;
            };
            for leg in legs {
                out.push_str(&format!("  - id: {id}\n"));
                if let Some(value) = &leg.value {
                    out.push_str(&format!("    leg: {}\n", quote(value)));
                }
                out.push_str(&format!(
                    "    name: {}\n",
                    quote(&Value::from(leg.name.clone()))
                ));
                match leg.os {
                    Some(Os::Linux) => out.push_str("    os: linux\n"),
                    Some(Os::Windows) => out.push_str("    os: windows\n"),
                    Some(Os::Macos) => out.push_str("    os: macos\n"),
                    None => out.push_str(
                        "    os: linux # check this: preci could not read it from `runs-on`\n",
                    ),
                }
            }
        }
    }
    if out.contains("  - ") {
        format!("hosted:\n{out}")
    } else {
        format!("hosted: []\n{out}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legs(yaml: &str) -> Option<Vec<String>> {
        let body: Value = serde_norway::from_str(yaml).unwrap();
        job("test", &body)
            .legs
            .map(|l| l.into_iter().map(|l| l.name).collect())
    }

    #[test]
    fn job_names_are_the_ones_github_shows() {
        assert_eq!(legs("runs-on: ubuntu-latest"), Some(vec!["test".into()]));
        assert_eq!(
            legs("name: Unit\nstrategy: { matrix: { node: [20, 22] } }"),
            Some(vec!["Unit (20)".into(), "Unit (22)".into()])
        );
        assert_eq!(
            legs("name: on ${{ matrix.os }}\nstrategy: { matrix: { os: [macos-14] } }"),
            Some(vec!["on macos-14".into()])
        );
        // Not guessed.
        assert_eq!(legs("strategy: { matrix: { a: [1], b: [2] } }"), None);
        assert_eq!(legs("uses: ./.github/workflows/x.yml"), None);
    }
}
