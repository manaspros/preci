//! Checks from `.github/workflows/*.yml`.
//!
//! Each job step becomes one check named `<job>/<step-slug>`:
//!
//! * A `run:` step that is clearly a check runs through the shell, as GitHub does.
//! * `uses:` setup steps (checkout, `setup-*`, caches) are dropped: the machine is already set up.
//! * Known wrapper actions (see [`WRAPPERS`]) become the CLI they wrap.
//! * A step that runs only after a failure is dropped.
//! * Everything else is [`Where::Remote`], with a [`Note`] that says why: other actions, steps that
//!   change the computer or the outside world (see [`crate::verdict`]), steps of a job that
//!   deploys, and steps that need a value or a condition that only GitHub knows.
//!
//! Only workflows that run on `push`, `pull_request`, `pull_request_target` or
//! `workflow_dispatch` are CI; release, schedule and `workflow_run` workflows are skipped, and so
//! are those for pushed tags only.
//!
//! Order is kept among the checks that run here: each waits for the one before it in its job, and
//! the first one of a job waits for the last one of every job in its `needs:`. Nothing waits for a
//! remote check.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use preci_core::config::{CheckKind, Where};
use serde::Deserialize;
use serde_norway::Value;

use crate::condition::{Facts, Runs, runs};
use crate::{
    DiscoverError, DiscoveredCheck, NotHere, Note, Source, Why, argv, infer_kind, known, make_def,
    read_optional, shows, slugify, values, verdict,
};

pub mod hosted;
mod plan;
pub mod skip;

/// Known wrapper actions and the command each one runs: `(action, argv, kind)`.
/// Matched case-insensitively against the part of `uses:` before `@`.
const WRAPPERS: &[(&str, &[&str], CheckKind)] = &[
    (
        "golangci/golangci-lint-action",
        &["golangci-lint", "run"],
        CheckKind::Lint,
    ),
    (
        "pre-commit/action",
        &["pre-commit", "run", "--all-files"],
        CheckKind::Lint,
    ),
];

/// Known actions with a name like `setup-node`, which only install a tool. Another one could do
/// more: `acme/setup-and-test`.
const SETUP_OWNERS: &[&str] = &[
    "actions",
    "android-actions",
    "actions-rust-lang",
    "arduino",
    "astral-sh",
    "aws-actions",
    "azure",
    "bazel-contrib",
    "bazelbuild",
    "browser-actions",
    "conda-incubator",
    "denoland",
    "docker",
    "erlef",
    "extractions",
    "google-github-actions",
    "gradle",
    "hashicorp",
    "julia-actions",
    "mamba-org",
    "microsoft",
    "mlugg",
    "moonrepo",
    "nuget",
    "opentofu",
    "oven-sh",
    "r-lib",
    "ruby",
    "sbt",
    "shivammathur",
    "supabase",
    "swift-actions",
];

/// Actions that only prepare the runner. Matched like [`WRAPPERS`].
const SETUP_ACTIONS: &[&str] = &[
    "actions/checkout",
    "actions/cache",
    "actions/upload-artifact",
    "actions/download-artifact",
    "dtolnay/rust-toolchain",
    "swatinem/rust-cache",
    "pnpm/action-setup",
];

/// Events that mean "this workflow is the repo's CI".
const CI_EVENTS: &[&str] = &[
    "push",
    "pull_request",
    "pull_request_target",
    "workflow_dispatch",
];

#[derive(Debug, Default, Deserialize)]
struct Workflow {
    /// A string, a list of strings, or a map keyed by event name.
    #[serde(default)]
    on: Option<Value>,
    /// Names can be numbers too.
    #[serde(default)]
    name: Option<Value>,
    #[serde(default)]
    permissions: Option<Value>,
    #[serde(default)]
    env: BTreeMap<String, Value>,
    #[serde(default)]
    defaults: Option<Defaults>,
    #[serde(default)]
    jobs: IndexMap<String, Job>,
}

#[derive(Debug, Default, Deserialize)]
struct Job {
    #[serde(default)]
    name: Option<Value>,
    /// Without it, those of the workflow hold.
    #[serde(default)]
    permissions: Option<Value>,
    #[serde(default)]
    environment: Option<Value>,
    /// Databases and the like that GitHub starts for the job, empty.
    #[serde(default)]
    services: Option<Value>,
    #[serde(default)]
    container: Option<Value>,
    #[serde(default)]
    strategy: Option<Value>,
    #[serde(default)]
    needs: Option<Value>,
    #[serde(default, rename = "if")]
    condition: Option<Value>,
    #[serde(default)]
    uses: Option<String>,
    /// What `uses` gets.
    #[serde(default)]
    with: BTreeMap<String, Value>,
    #[serde(default)]
    env: BTreeMap<String, Value>,
    #[serde(default)]
    defaults: Option<Defaults>,
    #[serde(default)]
    steps: Vec<Step>,
}

#[derive(Debug, Default, Deserialize)]
struct Defaults {
    #[serde(default)]
    run: Option<RunDefaults>,
}

#[derive(Debug, Default, Clone, Deserialize)]
struct RunDefaults {
    #[serde(default)]
    shell: Option<String>,
    #[serde(default, rename = "working-directory")]
    working_directory: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
struct Step {
    #[serde(default, rename = "if")]
    condition: Option<Value>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    run: Option<String>,
    #[serde(default)]
    uses: Option<String>,
    #[serde(default)]
    with: BTreeMap<String, Value>,
    #[serde(default)]
    env: BTreeMap<String, Value>,
    #[serde(default, rename = "working-directory")]
    working_directory: Option<String>,
    #[serde(default)]
    shell: Option<String>,
}

/// What the steps of a job get from the workflow around it.
#[derive(Clone, Default)]
struct Outer {
    env: BTreeMap<String, String>,
    /// Those of `env` that stand above all jobs.
    wide: HashSet<String>,
    shell: Option<String>,
    dir: Option<String>,
    /// Why nothing of the job that calls this workflow runs here.
    held: Option<NotHere>,
    /// What the workflow is called with. `None` for one that GitHub starts itself.
    inputs: Option<BTreeMap<String, String>>,
}

impl Outer {
    fn facts(&self) -> Facts {
        Facts {
            matrix: None,
            inputs: self.inputs.clone(),
        }
    }

    fn with(mut self, env: &BTreeMap<String, Value>, defaults: Option<&Defaults>) -> Outer {
        self.env.extend(stringify_env(env));
        if let Some(run) = defaults.and_then(|d| d.run.as_ref()) {
            self.shell = run.shell.clone().or(self.shell);
            self.dir = run.working_directory.clone().or(self.dir);
        }
        self
    }
}

pub(crate) fn discover(root: &Path) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let dir = root.join(".github").join("workflows");
    if !dir.is_dir() && !dir.is_symlink() {
        return Ok(vec![]);
    }
    let unreadable = |source| DiscoverError::Io {
        path: ".github/workflows".to_string(),
        source,
    };
    let entries = std::fs::read_dir(&dir).map_err(unreadable)?;
    let entries: Vec<_> = entries.collect::<Result<_, _>>().map_err(unreadable)?;
    let names = entries
        .into_iter()
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".yml") || n.ends_with(".yaml"));
    let mut files = BTreeMap::new();
    for file in names {
        let Some(text) = read_optional(root, &format!(".github/workflows/{file}"))? else {
            continue;
        };
        files.insert(file, text);
    }
    of_files(root, &files)
}

/// The checks of these workflows, by file name. `root` has the scripts that their steps run.
pub(crate) fn of_files(
    root: &Path,
    files: &BTreeMap<String, String>,
) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let mut out = Vec::new();
    let mut used = Names::new();
    for (file, text) in files {
        let rel = format!(".github/workflows/{file}");
        let workflow: Workflow =
            serde_norway::from_str(text).map_err(|e| DiscoverError::Parse {
                path: rel.clone(),
                reason: e.to_string(),
            })?;
        if !is_ci_workflow(workflow.on.as_ref()) {
            continue;
        }
        // `release.yml` can build and test too, so its name alone doesn't rule out a job.
        let outer = Outer::default();
        let mut calls = vec![rel.clone()];
        let when = crate::path_filter::of(workflow.on.as_ref());
        let start = out.len();
        jobs(
            root, files, &rel, workflow, "", &outer, &mut calls, &mut used, &mut out,
        );
        for check in &mut out[start..] {
            check.def.when.clone_from(&when);
        }
    }
    Ok(crate::tidy::tidy(out))
}

/// Adds the checks of all jobs of one file. `outer`: what holds for the whole file. `calls`: the
/// files that led to it.
#[allow(clippy::too_many_arguments)]
fn jobs(
    root: &Path,
    files: &BTreeMap<String, String>,
    rel: &str,
    workflow: Workflow,
    prefix: &str,
    outer: &Outer,
    calls: &mut Vec<String>,
    used: &mut Names,
    out: &mut Vec<DiscoveredCheck>,
) -> IndexMap<String, JobInfo> {
    let mut infos: IndexMap<String, JobInfo> = IndexMap::new();
    for (job_id, job) in workflow.jobs {
        let needs = names_in(job.needs.as_ref());
        let mut outer = outer.clone();
        outer.wide.extend(workflow.env.keys().cloned());
        outer.wide.retain(|name| !job.env.contains_key(name));
        let outer = outer
            .with(&workflow.env, workflow.defaults.as_ref())
            .with(&job.env, job.defaults.as_ref());
        let name = format!("{prefix}{job_id}");
        let (first, last) = match called(root, files, &job, calls) {
            Some((file, called)) => {
                let start = out.len();
                let outer = inside(&job_id, &job, &called, outer);
                calls.push(file.clone());
                let inner = jobs(
                    root,
                    files,
                    &file,
                    called,
                    &format!("{name}-"),
                    &outer,
                    calls,
                    used,
                    out,
                );
                calls.pop();
                let first = inner.values().filter_map(|i| i.first).min();
                let last = inner.values().rev().find_map(|i| i.last.clone());
                (first.filter(|_| out.len() > start), last)
            }
            None => job_checks(root, rel, &name, job, outer, used, out),
        };
        infos.insert(job_id, JobInfo { needs, first, last });
    }
    link_needs(&infos, out);
    infos
}

/// The workflow of this repo that a job calls: `uses: ./.github/workflows/test.yml`.
fn called(
    root: &Path,
    files: &BTreeMap<String, String>,
    job: &Job,
    calls: &[String],
) -> Option<(String, Workflow)> {
    const MOST: usize = 4;
    let file = job.uses.as_ref()?.strip_prefix("./")?.to_string();
    if calls.contains(&file) || calls.len() > MOST || file.split('/').any(|p| p == "..") {
        return None;
    }
    // A workflow is the one of the same set as its caller, which need not be the checkout's.
    let text = match file.strip_prefix(".github/workflows/") {
        Some(name) => files.get(name)?.clone(),
        None => read_optional(root, &file).ok()??,
    };
    Some((file, serde_norway::from_str(&text).ok()?))
}

/// What holds for the jobs of a workflow that `job` calls.
fn inside(job_id: &str, job: &Job, called: &Workflow, outer: Outer) -> Outer {
    let title = job.name.as_ref().and_then(Value::as_str).unwrap_or(job_id);
    let condition = match runs(job.condition.as_ref(), &outer.facts()) {
        Runs::Yes => None,
        _ => {
            let text = job.condition.as_ref().and_then(Value::as_str);
            Some(reason(Why::Condition, text.unwrap_or("if:")))
        }
    };
    let own = called.on.as_ref().and_then(|on| on.get("workflow_call"));
    let mut inputs = defaults(own.and_then(|call| call.get("inputs")));
    let given = stringify_env(&job.with).into_iter();
    inputs.extend(given.map(|(name, text)| (name, plan::fill(&text, &outer.facts(), &outer.env))));
    Outer {
        held: outer
            .held
            .or_else(|| release_job(job_id, title, job.environment.as_ref()))
            .or(condition),
        inputs: Some(inputs),
        // Nothing else reaches it.
        ..Outer::default()
    }
}

/// The values that `inputs:` gives when the caller doesn't.
fn defaults(inputs: Option<&Value>) -> BTreeMap<String, String> {
    let inputs = inputs.and_then(Value::as_mapping).into_iter().flatten();
    let defaults = inputs.filter_map(|(name, input)| {
        let value = input.get("default").cloned().unwrap_or(Value::Null);
        Some((name.as_str()?.to_string(), value))
    });
    stringify_env(&defaults.collect())
}

/// Adds the checks of one job. Returns the index of the first one that runs here, or of the first
/// one if none does, and the name of the last one that runs here.
fn job_checks(
    root: &Path,
    file: &str,
    job_id: &str,
    job: Job,
    outer: Outer,
    used: &mut Names,
    out: &mut Vec<DiscoveredCheck>,
) -> (Option<usize>, Option<String>) {
    let job_runs = runs(job.condition.as_ref(), &outer.facts());
    if job_runs == Runs::No {
        return (None, None);
    }
    let origin = format!("{file}#{job_id}");
    let start = out.len();
    let title = job.name.as_ref().and_then(Value::as_str).unwrap_or(job_id);
    let release = release_job(job_id, title, job.environment.as_ref()).or(outer.held.clone());

    // The same address means the user's own database here, and tests often empty theirs.
    let surroundings = [
        ("services", job.services.as_ref()),
        ("container", job.container.as_ref()),
    ];
    let mut services = surroundings.into_iter().find_map(|(key, value)| {
        value.filter(|v| !v.is_null()).map(|v| {
            let names = v.as_mapping().map(|m| m.keys().filter_map(Value::as_str));
            let names = names.map_or_else(
                || v.as_str().unwrap_or("").to_string(),
                |n| n.collect::<Vec<_>>().join(", "),
            );
            reason(Why::Services, &format!("{key}: {names}"))
        })
    });

    let mut first = None;
    let mut last: Option<String> = None;
    let mut push = |slug: String, mut check: DiscoveredCheck, not_here: Option<NotHere>| {
        check.name = unique(used, format!("{job_id}/{slug}"));
        check.origin.clone_from(&origin);
        // Steps of a job run in order, so each waits for the one before it that runs here.
        check.def.depends_on.extend(last.clone());
        match not_here {
            Some(reason) => {
                check.def.r#where = Where::Remote;
                check.note = Some(Note::NotHere(reason));
            }
            None => {
                first.get_or_insert(out.len());
                last = Some(check.name.clone());
            }
        }
        out.push(check);
    };

    // A job that calls a workflow of another repo has no steps of its own.
    if let Some(uses) = &job.uses {
        let (check, reason) = action(uses);
        push(String::new(), check, Some(reason));
        return (Some(start), None);
    }

    let mut started = None;
    // Whether an earlier step of the job doesn't run here.
    let mut gap = false;
    let around = (job_runs == Runs::Maybe).then(|| {
        let text = job.condition.as_ref().and_then(Value::as_str);
        text.unwrap_or("if:").to_string()
    });
    for (index, planned) in plan::steps(root, &job, &outer).iter().enumerate() {
        let step = &planned.step;
        // What an earlier step starts is as empty as a database in `services:`.
        let starts = match (&step.run, &step.uses) {
            (Some(run), _) => verdict::starts_a_service(run),
            (None, Some(uses)) => verdict::action_starts_a_service(uses).then(|| uses.clone()),
            (None, None) => None,
        };
        if services.is_none() {
            services = started.take();
        }
        let is_the_start = starts.is_some();
        started = starts.map(|line| reason(Why::Services, &line)).or(started);
        let condition = around
            .as_ref()
            .or(planned.condition.as_ref())
            .map(|text| reason(Why::Condition, text));
        let fallback = format!("step-{}", index + 1);
        if let Some(run) = &step.run {
            let text = run.trim_end().to_string();
            if text.trim().is_empty() {
                continue;
            }
            let label = step
                .name
                .clone()
                .unwrap_or_else(|| first_line(&text).to_string());
            let slug = non_empty(slugify(&label), &fallback);
            let mut env = outer.env.clone();
            env.extend(stringify_env(&step.env));
            let dir = step.working_directory.clone();
            let shell = step.shell.as_ref().or(outer.shell.as_ref());
            let other_shell = shell.filter(|s| !is_posix(s));

            // A linter needs no database, so neither the service nor its address matters to it.
            let in_job = services.is_some();
            let reads =
                verdict::only_reads(&text) || shows::only_reads(root, dir.as_deref(), &text);
            let services = services
                .clone()
                .or_else(|| {
                    verdict::local_store(&text, &env).map(|line| reason(Why::Services, &line))
                })
                .filter(|_| !reads);
            let mut without = vec![];
            if services.is_none() && in_job {
                env.retain(|name, value| {
                    let service = verdict::names_a_service(name, value);
                    if service {
                        without.push(name.clone());
                    }
                    !service
                });
            }

            // A linter needs no secret either. Tests without theirs are other tests, and may find the
            // person's own accounts.
            env.retain(|name, value| {
                // What stands above all jobs is often for one of them.
                let wide = outer.wide.contains(name)
                    && !step.env.contains_key(name)
                    && !["secrets", "vars.", "inputs."]
                        .iter()
                        .any(|v| value.contains(v))
                    && !verdict::names_a_service(name, value);
                let github = value.contains("${{") && (reads || wide || values::only_helps(name));
                // A linter does the same without a setting that the project made up.
                let own = !value.contains("${{") && !known::variable(name, value);
                // Another version of the tool is another check.
                let version = verdict::listed(
                    "RUSTUP_TOOLCHAIN GOTOOLCHAIN PYENV_VERSION RBENV_VERSION UV_PYTHON",
                    name,
                );
                let spare = (github || (reads && own && !version)) && !text.contains(&**name);
                if spare {
                    without.push(name.clone());
                }
                !spare
            });
            let of_env = verdict::judge_env(&env).err();
            let mut odd = env.iter();
            let odd = odd.find(|(n, v)| !v.contains("${{") && !known::variable(n, v));
            let odd_env = odd.map(|(n, v)| reason(Why::Unclear, &format!("{n}: {v}")));
            let of_github = needs_github("", None, &env);
            let setting = [&services, &of_env, &of_github, &odd_env].map(Option::as_ref);
            let setting = setting.into_iter().flatten().next();
            let setting = setting.map(|n| n.line.clone()).filter(|_| !reads);

            let read = shows::read(root, dir.as_deref(), &text);
            let judged = match read.held.is_none() {
                true => Ok(()),
                false => shows::judge(&text, dir.as_deref()),
            };
            // A harmful variable is a reason too, but a command says more.
            let judged = match judged {
                Err(r) if !r.why.may_be_a_check() => Err(r),
                judged => of_env.map_or(judged, Err),
            };
            let (harmful, unclear) = match judged {
                Err(r) if r.why.may_be_a_check() => (None, Some(r)),
                other => (other.err(), None),
            };
            let (inside, odd) = match read.held.clone() {
                Some(n) if n.why == Why::Unclear => (None, Some(n)),
                held => (held, None),
            };
            let first = harmful.or_else(|| verdict::production(&text, &env));
            // What a script does counts more than what the step says.
            let first = match (first, inside) {
                (Some(own), Some(n)) if n.why.weight() > own.why.weight() => Some(n),
                (own, inside) => own.or(inside),
            };
            let not_here = first
                .map(|n| match n.why {
                    // It is the step that brings the service, and needs none.
                    Why::Services if is_the_start => NotHere {
                        why: Why::Unclear,
                        ..n
                    },
                    _ => n,
                })
                .or_else(|| release.clone())
                .or_else(|| other_shell.map(|s| reason(Why::Shell, &format!("shell: {s}"))))
                // The other tests of the repo need the same, so this says more than the rest.
                .or(services)
                .or_else(|| needs_github(&text, dir.as_deref(), &env))
                .or(condition)
                .or(unclear)
                .or(odd)
                .or(odd_env)
                .or_else(|| {
                    // It looks at what a step made that doesn't run here, or at GitHub's computer.
                    let looks = verdict::only_looks(&text) && (gap || text.contains("uname"));
                    // One part of tests that are too many for one computer.
                    let part = env.keys().any(|name| verdict::has(name, "shard shards"));
                    let warms = verdict::has(step.name.as_deref().unwrap_or(""), "warm prewarm");
                    // Its toolchain comes from a step that installs it.
                    let cross = gap && text.contains("cargo ") && text.contains("--target ");
                    let held = looks || part || warms || cross || verdict::only_fails(&text);
                    held.then(|| reason(Why::Unclear, first_line(&text)))
                })
                .map(|n| {
                    let title = step.name.as_deref().unwrap_or("");
                    let is_check = n.check.is_some()
                        || verdict::title_names_a_check(title)
                        || !verdict::surely_no_check(&text);
                    let mut shown = (read.script.clone(), read.sum);
                    // The part that can run here has to be fine through every level, too.
                    let check = n.check.filter(|part| {
                        let part = shows::read(root, dir.as_deref(), part);
                        let good = part.held.as_ref().is_none_or(|n| !n.why.does_harm());
                        if good {
                            shown = (part.script.clone(), part.sum);
                        }
                        good
                    });
                    NotHere {
                        is_check,
                        check,
                        script: shown.0,
                        sum: shown.1,
                        setting: setting.clone(),
                        ..n
                    }
                });

            if not_here.is_none() {
                env.retain(|name, value| {
                    let known = !value.contains("${{");
                    if !known {
                        without.push(name.clone());
                    }
                    known
                });
            }
            let mut def = make_def(
                vec![with_shell(&text, shell)],
                true,
                infer_kind(&format!("{label} {text}")),
            );
            def.cwd = dir.map(PathBuf::from);
            def.env = env;
            let check = DiscoveredCheck {
                name: String::new(),
                def,
                source: Source::Workflow,
                note: (!without.is_empty()).then_some(Note::Without(without)),
                origin: String::new(),
            };
            gap |= not_here.is_some();
            push(slug, check, not_here);
        } else if let Some(uses) = &step.uses {
            let name = uses.split('@').next().unwrap_or(uses).to_lowercase();
            if is_setup(&name) {
                gap |= name.contains("artifact");
                continue;
            }
            let slug = non_empty(slugify(name.rsplit('/').next().unwrap_or(&name)), &fallback);
            match WRAPPERS.iter().find(|(wrapper, ..)| *wrapper == name) {
                Some((_, cli, kind)) => {
                    let check = DiscoveredCheck {
                        name: String::new(),
                        def: make_def(argv(cli), false, *kind),
                        source: Source::Workflow,
                        note: None,
                        origin: String::new(),
                    };
                    push(
                        slug,
                        check,
                        release
                            .clone()
                            .or(condition)
                            .or_else(|| services.clone())
                            .or_else(|| shows::held_back(root, None, &cli.join(" "))),
                    );
                }
                None => {
                    let (check, mut reason) = action(uses);
                    reason.setting = services.as_ref().map(|n| n.line.clone());
                    gap = true;
                    push(slug, check, Some(reason));
                }
            }
        }
    }
    let any = (out.len() > start).then_some(start);
    (first.or(any), last)
}

/// The text as it stands in the check. preci runs one line in the system's own shell, but a second
/// line makes it use bash. So a step that asks for a shell gets the options that GitHub gives it as
/// a line of its own.
fn with_shell(text: &str, shell: Option<&String>) -> String {
    let one_line = text.trim().lines().count() == 1;
    match shell.filter(|_| one_line).map(|s| s.trim()) {
        Some("bash") => format!("set -eo pipefail\n{text}"),
        Some(shell) if is_posix(shell) => format!("set -e\n{text}"),
        // GitHub ends `npm test; echo done` at the first failure.
        None if one_line && text.contains(';') => format!("set -e\n{text}"),
        _ => text.to_string(),
    }
}

/// `bash`, `sh`, or one of them with options as in `bash -e {0}`. preci runs a step in such a shell.
fn is_posix(shell: &str) -> bool {
    let mut words = shell.split_whitespace();
    matches!(words.next(), Some("bash" | "sh"))
        && words.all(|w| w == "{0}" || w == "pipefail" || w.starts_with('-') && !w.contains('c'))
}

fn reason(why: Why, text: &str) -> NotHere {
    NotHere {
        is_check: true,
        ..NotHere::new(why, first_line(text).trim())
    }
}

/// Set when all of a job is about a release: it has a deploy environment, or its name says so and
/// doesn't also name a check, as `build-and-deploy` does.
fn release_job(id: &str, title: &str, environment: Option<&Value>) -> Option<NotHere> {
    if let Some(environment) = environment.filter(|e| !e.is_null()) {
        let name = environment.get("name").unwrap_or(environment);
        let name = name.as_str().unwrap_or("set");
        return Some(reason(Why::ReleaseJob, &format!("environment: {name}")));
    }
    let named = [id, title]
        .into_iter()
        .find(|n| verdict::names_a_release(n))?;
    let checks = [id, title].into_iter().any(verdict::names_a_check);
    (!checks).then(|| reason(Why::ReleaseJob, named))
}

/// Whether `permissions:` lets the job change something on GitHub.
fn may_write(permissions: Option<&Value>) -> bool {
    match permissions {
        Some(Value::String(all)) => all == "write-all",
        Some(Value::Mapping(map)) => map.values().any(|v| v.as_str() == Some("write")),
        _ => false,
    }
}

/// Set when the step can't do without a value that only GitHub can work out. A variable that the
/// step doesn't mention isn't one of them, unless it holds a secret or the result of another step.
fn needs_github(text: &str, dir: Option<&str>, env: &BTreeMap<String, String>) -> Option<NotHere> {
    const GITHUB_ONLY: [&str; 7] = [
        "secrets", "github.", "vars.", "needs.", "steps.", "inputs.", "fromJSON",
    ];
    if let Some(line) = text.lines().chain(dir).find(|l| l.contains("${{")) {
        return Some(reason(Why::OnlyOnGitHub, line));
    }
    env.iter()
        .filter(|(_, value)| value.contains("${{"))
        .find(|(name, value)| {
            // Without `DB: ${{ matrix.db }}` the tests could take another database.
            let store = verdict::names_a_store(name) && !value.contains("matrix.os");
            store || text.contains(name.as_str()) || GITHUB_ONLY.iter().any(|g| value.contains(g))
        })
        .map(|(name, value)| reason(Why::OnlyOnGitHub, &format!("{name}: {value}")))
}

/// What `link_needs` needs to know about a job once its steps are turned into checks.
struct JobInfo {
    needs: Vec<String>,
    /// Index in the output of the job's first check that runs here, or else of its first one.
    first: Option<usize>,
    /// Name of the job's last check that runs here.
    last: Option<String>,
}

/// Make the first check of each job wait for the last one of every job in `needs:`. A needed job
/// of which nothing runs here passes its own needs through.
fn link_needs(infos: &IndexMap<String, JobInfo>, out: &mut [DiscoveredCheck]) {
    fn tails(
        id: &str,
        infos: &IndexMap<String, JobInfo>,
        seen: &mut HashSet<String>,
    ) -> Vec<String> {
        let Some(info) = infos.get(id) else {
            return vec![];
        };
        if let Some(last) = &info.last {
            return vec![last.clone()];
        }
        if !seen.insert(id.to_string()) {
            return vec![];
        }
        info.needs
            .iter()
            .flat_map(|n| tails(n, infos, seen))
            .collect()
    }

    for (id, info) in infos {
        let Some(first) = info.first else { continue };
        let mut seen = HashSet::from([id.clone()]);
        for need in &info.needs {
            for dep in tails(need, infos, &mut seen) {
                let deps = &mut out[first].def.depends_on;
                if !deps.contains(&dep) {
                    deps.push(dep);
                }
            }
        }
    }
}

/// `needs: a` or `needs: [a, b]` as a list of job ids.
fn names_in(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Sequence(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => vec![],
    }
}

/// True when the workflow's `on:` includes a CI event. A workflow with no `on:` is kept.
fn is_ci_workflow(on: Option<&Value>) -> bool {
    let events: Vec<String> = match on {
        None => return true,
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Sequence(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Some(Value::Mapping(map)) => map
            .iter()
            .filter(|(event, filter)| event.as_str() != Some("push") || !tags_only(filter))
            .filter_map(|(k, _)| k.as_str().map(str::to_string))
            .collect(),
        Some(_) => return true,
    };
    events.iter().any(|e| CI_EVENTS.contains(&e.as_str()))
}

/// Whether the workflow runs when a change is pushed or proposed, not only when somebody starts it.
pub(crate) fn runs_on_changes(text: &str) -> bool {
    let Ok(workflow) = serde_norway::from_str::<Workflow>(text) else {
        return false;
    };
    let on = workflow.on.as_ref();
    let named = |event: &str| match on {
        Some(Value::String(s)) => s == event,
        Some(Value::Sequence(items)) => items.iter().any(|v| v.as_str() == Some(event)),
        Some(Value::Mapping(map)) => map.iter().any(|(k, filter)| {
            k.as_str() == Some(event) && !(event == "push" && tags_only(filter))
        }),
        _ => false,
    };
    ["push", "pull_request", "pull_request_target"]
        .into_iter()
        .any(named)
}

/// Whether the workflow has a job with this id.
pub(crate) fn has_job(text: &str, job: &str) -> bool {
    serde_norway::from_str::<Workflow>(text).is_ok_and(|w| w.jobs.contains_key(job))
}

/// GitHub starts a push workflow that names tags and no branches only for tags.
fn tags_only(filter: &Value) -> bool {
    let has = |key: &str| filter.get(key).is_some();
    (has("tags") || has("tags-ignore")) && !has("branches") && !has("branches-ignore")
}

fn is_setup(action: &str) -> bool {
    let repo = action.rsplit('/').next().unwrap_or(action);
    let owner = action.split('/').next().unwrap_or(action);
    SETUP_ACTIONS.contains(&action) || (repo.starts_with("setup-") && SETUP_OWNERS.contains(&owner))
}

/// A check for an action or a reusable workflow. `run` is only there to show what it was.
fn action(uses: &str) -> (DiscoveredCheck, NotHere) {
    let check = DiscoveredCheck {
        name: String::new(),
        def: make_def(vec![uses.to_string()], false, CheckKind::Other),
        source: Source::Workflow,
        note: None,
        origin: String::new(),
    };
    let is_check = !verdict::action_is_no_check(uses);
    let why = reason(Why::Action, uses);
    (check, NotHere { is_check, ..why })
}

fn stringify_env(env: &BTreeMap<String, Value>) -> BTreeMap<String, String> {
    env.iter()
        .filter_map(|(k, v)| match v {
            Value::String(s) => Some((k.clone(), s.clone())),
            Value::Bool(b) => Some((k.clone(), b.to_string())),
            Value::Number(n) => Some((k.clone(), n.to_string())),
            _ => None,
        })
        .collect()
}

fn first_line(text: &str) -> &str {
    text.lines().find(|l| !l.trim().is_empty()).unwrap_or("")
}

fn non_empty(slug: String, fallback: &str) -> String {
    if slug.is_empty() {
        fallback.to_string()
    } else {
        slug
    }
}

/// The names that are taken, each with the last number that was added to it.
type Names = HashMap<String, usize>;

/// `name`, or `name-2`, `name-3`... if it is already taken.
fn unique(used: &mut Names, name: String) -> String {
    let name = name.trim_end_matches('/').to_string();
    let mut n = used.get(&name).copied().unwrap_or(0);
    let mut candidate = name.clone();
    while used.contains_key(&candidate) {
        n = n.max(1) + 1;
        candidate = format!("{name}-{n}");
    }
    used.insert(name, n);
    used.entry(candidate.clone()).or_default();
    candidate
}
