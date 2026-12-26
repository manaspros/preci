//! Zero-config check discovery.
//!
//! [`discover`] looks for checks in this order. The later places only fill what is missing:
//!
//! 1. `.preci.yml` ([`Source::PreciYml`]), which is never mixed with anything else. Read from the
//!    working tree here; resolving it from the base branch is the caller's job.
//! 2. The repo's own CI entry point: `bin/ci`, `make ci`, `npm run ci`, `just ci`, `mise run ci`
//!    ([`Source::CiEntry`]), if all that it runs can run here.
//! 3. The `run:` steps of `.github/workflows/*.yml`, also in reusable workflows and composite
//!    actions of the repo ([`Source::Workflow`]). Setup `uses:` steps are dropped and known
//!    wrapper actions become their CLI. Whatever isn't clearly a check, and any other action,
//!    becomes a [`Where::Remote`] check, which doesn't run here.
//! 4. For lint, types and unit tests of which nothing runs here yet: the scripts of the repo
//!    ([`Source::Scripts`]), then the usual commands of its language ([`Source::Convention`]).
//!
//! What looks like a check but may need a database, a browser or the running app is only offered
//! ([`offers`]).

mod ci_entry;
mod condition;
mod database;
mod files;
mod gaps;
mod hosted_runs;
mod known;
mod needs;
mod offers;
mod path_filter;
mod scripts;
mod shell;
mod shows;
mod tidy;
pub mod typed;
mod values;
mod verdict;
mod workflows;

pub use hosted_runs::{hosted_runs, likely_heavy};
pub use workflows::{hosted, skip};

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use preci_core::config::{CheckDef, CheckKind, ConfigError, Where, parse_config};
use preci_core::git::Repo;
use preci_core::retry::PAUSE;

pub use offers::{Offer, grouped, offers, pick, refused};
pub use values::without_keys;

/// Where a discovered check came from. Variants are in precedence order, highest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    PreciYml,
    CiEntry,
    Workflow,
    Scripts,
    Convention,
}

/// A check found in the repo, with a note of where it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredCheck {
    pub name: String,
    pub def: CheckDef,
    pub source: Source,
    /// The file (and the part of it) the check came from, e.g. `.github/workflows/ci.yml#test`.
    pub origin: String,
    pub note: Option<Note>,
}

impl DiscoveredCheck {
    /// Not so for a workflow step that is known to check nothing, such as `git config`. It doesn't
    /// run here, and nobody has to wait for it.
    pub fn is_check(&self) -> bool {
        !matches!(&self.note, Some(Note::NotHere(n)) if !n.is_check)
    }
}

/// What the user should know about a check from a workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// Its `where` is [`Where::Remote`].
    NotHere(NotHere),
    /// It runs without these variables, because only GitHub can work out their values.
    Without(Vec<String>),
    /// It stands for this many steps of a workflow. Its `where` is [`Where::Remote`].
    Steps(usize),
}

/// Why a step doesn't run on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotHere {
    pub why: Why,
    /// The part of the step that is the reason. One line.
    pub line: String,
    /// A command of the same step that is a check, such as the `pytest` after a `pip install`.
    pub check: Option<String>,
    /// Whether the step may check something. `false` only when all of it is known to check nothing.
    pub is_check: bool,
    /// The scripts of the repo that it runs, each as `name: text`.
    pub script: Vec<String>,
    /// Stands for all of the text, also for the part that is too long to show.
    pub sum: u64,
    /// The secret, the setting or the service that hosted CI gives the step. The other tests of the
    /// repo may need it, too.
    pub setting: Option<String>,
}

impl NotHere {
    pub fn new(why: Why, line: impl Into<String>) -> NotHere {
        NotHere {
            why,
            line: line.into(),
            check: None,
            is_check: false,
            script: vec![],
            sum: 0,
            setting: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Publishes,
    Installs,
    Settings,
    Outside,
    Repo,
    ReleaseJob,
    Action,
    OnlyOnGitHub,
    Condition,
    Shell,
    /// Its job has a database or a container of its own, or gets the address of one.
    Services,
    /// Tests, in a repo that has a driver or settings for a database server.
    Database,
    /// Production, staging and the like.
    RealUsers,
    /// Tests of the whole app.
    EndToEnd,
    /// It repairs or formats the files that it should only look at.
    Rewrites,
    /// It empties or deletes a database or the like.
    Data,
    Unclear,
}

impl Why {
    pub fn text(self) -> &'static str {
        match self {
            Why::Publishes => "publishes, deploys or sends something",
            Why::Installs => "installs software on the computer",
            Why::Settings => "changes settings of the computer",
            Why::Outside => "writes or deletes outside the repo",
            Why::Repo => "changes the git repo itself",
            Why::ReleaseJob => "its job deploys or publishes",
            Why::Action => "an action, only GitHub can run it",
            Why::OnlyOnGitHub => "needs values that only GitHub has",
            Why::Condition => "runs only under a condition",
            Why::Shell => "written for another shell",
            Why::Services => "needs the database or container of its job",
            Why::Database => "may use the database on this computer",
            Why::RealUsers => "uses production or staging settings",
            Why::EndToEnd => "needs a browser or the running app",
            Why::Rewrites => "changes your files",
            Why::Data => "deletes or resets data",
            Why::Unclear => "not clearly a check",
        }
    }

    /// What `count` steps have in common: "3 steps change settings of the computer".
    pub fn count(self, count: usize) -> String {
        let (one, more) = match self {
            Why::Publishes => (
                "publishes, deploys or sends something",
                "publish, deploy or send something",
            ),
            Why::Installs => (
                "installs software on the computer",
                "install software on the computer",
            ),
            Why::Settings => (
                "changes settings of the computer",
                "change settings of the computer",
            ),
            Why::Outside => (
                "writes or deletes outside the repo",
                "write or delete outside the repo",
            ),
            Why::Repo => ("changes the git repo itself", "change the git repo itself"),
            Why::ReleaseJob => (
                "belongs to a job that deploys or publishes",
                "belong to a job that deploys or publishes",
            ),
            Why::Action => (
                "is an action, which only GitHub can run",
                "are actions, which only GitHub can run",
            ),
            Why::OnlyOnGitHub => (
                "needs values that only GitHub has",
                "need values that only GitHub has",
            ),
            Why::Condition => ("runs only under a condition", "run only under a condition"),
            Why::Shell => (
                "is written for another shell",
                "are written for another shell",
            ),
            Why::Database => (
                "may use the database on this computer",
                "may use the database on this computer",
            ),
            Why::Services => (
                "needs the database or container of its job",
                "need the database or container of their job",
            ),
            Why::RealUsers => (
                "uses production or staging settings",
                "use production or staging settings",
            ),
            Why::EndToEnd => (
                "needs a browser or the running app",
                "need a browser or the running app",
            ),
            Why::Rewrites => ("changes your files", "change your files"),
            Why::Data => ("deletes or resets data", "delete or reset data"),
            Why::Unclear => ("is not clearly a check", "are not clearly checks"),
        };
        match count {
            1 => format!("1 step {one}"),
            n => format!("{n} steps {more}"),
        }
    }

    /// Whether running it could cost the user something. It isn't offered either.
    pub fn does_harm(self) -> bool {
        matches!(
            self,
            Why::Publishes
                | Why::Installs
                | Why::Settings
                | Why::Outside
                | Why::Repo
                | Why::RealUsers
                | Why::Data
        )
    }

    /// Of several reasons the heaviest one counts.
    pub(crate) fn weight(self) -> u8 {
        match self {
            _ if self.does_harm() => 4,
            Why::Rewrites | Why::OnlyOnGitHub | Why::Shell | Why::Action | Why::ReleaseJob => 3,
            Why::Services | Why::Database | Why::EndToEnd => 2,
            _ => 1,
        }
    }

    /// Whether it can be a check that the user may want to run here as it is.
    pub fn may_be_a_check(self) -> bool {
        matches!(
            self,
            Why::Unclear | Why::Condition | Why::Services | Why::Database | Why::EndToEnd
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoverError {
    /// `.preci.yml` exists but is not valid. Its own message already says what to do next.
    #[error("{0}")]
    Config(#[from] ConfigError),
    #[error(
        "preci could not read `{path}`: {source}. Check the file's permissions, then run `preci doctor`."
    )]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "preci could not understand `{path}`: {reason}. Fix that file, or define your checks in `.preci.yml`, then run `preci doctor`."
    )]
    Parse { path: String, reason: String },
}

/// Find the checks to run for `repo`, using the highest-precedence source that has any, and the
/// repo's own scripts for the lint, types and unit tests that it doesn't have.
///
/// An empty repo is not an error: it yields `Ok(vec![])`, and the caller decides what to tell
/// the user. A `.preci.yml` that exists but is invalid *is* an error, so a typo never silently
/// falls back to guessed checks.
pub fn discover(repo: &Repo) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    discover_in(repo, true, &workflows::discover)
}

/// [`discover_detected`] with other workflows than the ones in the repo: their text by file name.
/// All else is read from the repo, because that is what their steps would run here.
pub fn discover_with_workflows(
    repo: &Repo,
    workflows: &BTreeMap<String, String>,
) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    discover_in(repo, false, &|_| workflows::of_files(&repo.root, workflows))
}

/// [`discover`] without looking at `.preci.yml`: what preci would guess for this repo. `preci
/// init` uses it to write a `.preci.yml`, including when one already exists and is being replaced.
pub fn discover_detected(repo: &Repo) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    discover_in(repo, false, &workflows::discover)
}

/// Only the steps of the workflows under `root`, which need not be a repo. The `package.json` files
/// there say what the scripts do that a step runs.
pub fn discover_workflows(root: &Path) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    workflows::discover(root)
}

/// Gives the checks of the workflows of the repo in `root`.
type Workflows<'a> = dyn Fn(&Path) -> Result<Vec<DiscoveredCheck>, DiscoverError> + 'a;

fn discover_in(
    repo: &Repo,
    with_config: bool,
    workflows: &Workflows,
) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let once = || {
        shows::forget();
        files::forget();
        let found = search(repo.root.as_path(), with_config, workflows);
        let found = found.and_then(|found| files::unread(repo).map(|()| found));
        if found.is_err() {
            // Others use what is remembered, and here something is missing in it.
            shows::forget();
        }
        found
    };
    match once() {
        // Something may hold a file for a moment only.
        Err(DiscoverError::Io { .. }) => {
            std::thread::sleep(PAUSE);
            once()
        }
        found => found,
    }
}

fn search(
    root: &Path,
    with_config: bool,
    workflows: &Workflows,
) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    if with_config {
        let found = preci_yml(root)?;
        if !found.is_empty() {
            return Ok(found);
        }
    }
    let runs = |c: &DiscoveredCheck| c.def.r#where == Where::Local;
    let mut entry = ci_entry::discover(root)?;
    // One command that a person made for it does all.
    if matches!(&entry[..], [only] if runs(only)) {
        only_known(root, &mut entry);
        if entry.iter().any(runs) {
            return Ok(entry);
        }
    }
    let mut found = match entry.iter().any(runs) {
        true => std::mem::take(&mut entry),
        false => workflows(root)?,
    };
    if found.is_empty() {
        found = scripts::discover(root)?;
    }
    gaps::fill(root, &mut found)?;
    found.extend(entry);
    only_known(root, &mut found);
    Ok(found)
}

/// The gate that every check goes through, wherever it was found.
fn only_known(root: &Path, found: &mut [DiscoveredCheck]) {
    let mut database = None;
    // Tests that are only offered may use the database just as well, so the offer says why.
    for check in found.iter_mut() {
        let command = check.def.run.join(" ");
        let Some(Note::NotHere(reason)) = &mut check.note else {
            continue;
        };
        if reason.why == Why::Unclear
            && offers::may_test(reason.check.as_ref().unwrap_or(&command), reason)
            && let Some(line) = database.get_or_insert_with(|| database::evidence(root))
        {
            reason.why = Why::Database;
            reason.line.clone_from(line);
        }
    }
    for check in found.iter_mut().filter(|c| c.def.r#where == Where::Local) {
        let text = check.def.run.join(" ");
        let reason = match known::check(root, &check.def) {
            None => NotHere::new(Why::Unclear, text.as_str()),
            Some(calls) if !database::may_test(&calls) => continue,
            Some(_) => match database.get_or_insert_with(|| database::evidence(root)) {
                Some(line) => NotHere::new(Why::Database, line.as_str()),
                None => continue,
            },
        };
        // What preci could read of what it runs, for the person who decides.
        let dir = check
            .def
            .cwd
            .as_ref()
            .map(|d| d.to_string_lossy().into_owned());
        let shown = shows::look_through(root, dir.as_deref(), &text);
        check.def.r#where = Where::Remote;
        check.note = Some(Note::NotHere(NotHere {
            is_check: true,
            script: shown.script.clone(),
            sum: shown.sum,
            ..reason
        }));
    }
}

fn preci_yml(root: &Path) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let text = match std::fs::read_to_string(root.join(".preci.yml")) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(source) => {
            return Err(DiscoverError::Io {
                path: ".preci.yml".to_string(),
                source,
            });
        }
    };
    let config = parse_config(&text)?;
    Ok(config
        .checks
        .into_iter()
        .map(|(name, def)| DiscoveredCheck {
            origin: format!(".preci.yml#{name}"),
            name,
            def,
            source: Source::PreciYml,
            note: None,
        })
        .collect())
}

// ---- helpers shared by the source modules ----------------------------------

/// A script or a file with recipes that is bigger than this is not read.
const MOST_BYTES: u64 = 512 * 1024;

/// The text of a file that says what runs. `None` when nobody can say: it isn't there, it is too big
/// or it is no UTF-8. For one that can't be read see [`files`].
pub(crate) fn text_of(root: &Path, rel: &str) -> Option<String> {
    files::text(root, rel, Some(MOST_BYTES))
}

/// Read `rel` under `root`. `None` when it is missing, or a folder. Any other failure is an error,
/// but text that is not UTF-8 is none: these files belong to other tools.
pub(crate) fn read_optional(root: &Path, rel: &str) -> Result<Option<String>, DiscoverError> {
    match files::bytes(root, rel, None) {
        Ok(bytes) => Ok(bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())),
        Err(source) => {
            // Some callers go on without it.
            files::note(rel, files::same(&source));
            Err(DiscoverError::Io {
                path: rel.to_string(),
                source,
            })
        }
    }
}

pub(crate) fn is_file(root: &Path, rel: &str) -> bool {
    root.join(rel).is_file()
}

/// A `CheckDef` with the same defaults `parse_config` would apply.
pub(crate) fn make_def(run: Vec<String>, shell: bool, kind: CheckKind) -> CheckDef {
    CheckDef {
        run,
        shell,
        cwd: None::<PathBuf>,
        env: BTreeMap::new(),
        timeout: None::<Duration>,
        depends_on: vec![],
        paths: vec![],
        report: None,
        parser: None,
        // Same default as `.preci.yml`: re-run failed tests once to spot flakes.
        rerun_failed: u32::from(kind == CheckKind::Test),
        required: true,
        r#where: Where::Local,
        os: vec![],
        kind,
        replaces: vec![],
        eval: None,
        host: None,
        when: None,
        fix: None,
        memory: None,
    }
}

pub(crate) fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| (*p).to_string()).collect()
}

/// The words of a command without the names of packages, and without the `test` of the shell.
/// `yarn workspace @acme/eslint-plugin build` is no lint, and `test -z "$(gofmt -l .)"` no test.
pub(crate) fn without_names<'a>(words: &[&'a str]) -> Vec<&'a str> {
    const BEFORE: &str = "workspace --filter -F --package -p --bin --project --projects";
    let is_name = |i: usize| {
        let word = words[i];
        let before = i.checked_sub(1).map_or("", |i| words[i]);
        let after = words.get(i + 1).copied().unwrap_or("");
        (word.starts_with('@') && word.contains('/'))
            || word.starts_with("--filter=")
            || word.starts_with("--project")
            || verdict::listed(BEFORE, before)
            || (word == "test"
                && verdict::listed("-z -n -f -d -e -s -x !", after)
                && !verdict::listed("npm pnpm yarn bun go cargo", before))
    };
    let kept = (0..words.len()).filter(|i| !is_name(*i));
    kept.map(|i| words[i]).collect()
}

const LINTS: [&str; 9] = [
    "lint",
    "eslint",
    "clippy",
    "ruff",
    "golangci-lint",
    "flake8",
    "rubocop",
    "fmt",
    "gofmt",
];

/// Guess what a check does from its name and command, using whole words only so that
/// `latest` is not a test and `typecheck` is not a test.
pub(crate) fn infer_kind(text: &str) -> CheckKind {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let lower = without_names(&words).join(" ");
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has = |set: &[&str]| words.iter().any(|w| set.contains(w));
    // In `Build the linter`, or `cargo build -p clippy-helper`, no linter runs.
    let whole: Vec<&str> = lower.split([' ', ':', '/']).collect();
    let builds = whole.contains(&"build") && !whole.iter().any(|w| LINTS.contains(w));
    if has(&["typecheck", "tsc", "mypy", "pyright"])
        || (has(&["type"]) && has(&["check", "checks"]))
    {
        CheckKind::Typecheck
    } else if !builds && (has(&LINTS) || has(&["linter", "golangci"])) {
        CheckKind::Lint
    } else if has(&[
        "test", "tests", "pytest", "vitest", "jest", "nextest", "mocha", "rspec", "spec",
    ]) {
        CheckKind::Test
    } else if has(&["build", "compile"]) {
        CheckKind::Build
    } else {
        CheckKind::Other
    }
}

/// Lowercase `text` into a dash-separated slug of at most 40 characters.
pub(crate) fn slugify(text: &str) -> String {
    let mut out = String::new();
    for c in without_keys(text).chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(40);
    out.trim_end_matches('-').to_string()
}

/// The package manager a JS repo uses, judged by its lockfile. Defaults to npm.
pub(crate) fn package_manager(root: &Path) -> &'static str {
    package_manager_in(root, "")
}

/// The same for the project in `folder`. Without a lockfile of its own, `packageManager` counts, and
/// then the lockfile at the root.
pub(crate) fn package_manager_in(root: &Path, folder: &str) -> &'static str {
    let by_lockfile = |folder: &str| {
        let files = [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lockb", "bun"),
            ("bun.lock", "bun"),
            ("package-lock.json", "npm"),
        ];
        let mut files = files.into_iter();
        files.find_map(|(file, name)| is_file(root, &known::file_in(folder, file)).then_some(name))
    };
    let by_field = |folder: &str| {
        let text = files::text(root, &known::file_in(folder, "package.json"), None)?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        let name = value.get("packageManager")?.as_str()?;
        let names = ["pnpm", "yarn", "bun", "npm"];
        names
            .into_iter()
            .find(|n| name.split('@').next() == Some(*n))
    };
    by_lockfile(folder)
        .or_else(|| by_field(folder))
        .or_else(|| by_lockfile(""))
        .or_else(|| by_field(""))
        .unwrap_or("npm")
}

/// True when a Makefile or justfile line defines the target/recipe `name`: it starts at
/// column 0 with `name`, then `:` (or recipe parameters), and is not a `:=` assignment.
pub(crate) fn defines_target(text: &str, name: &str) -> bool {
    text.lines().any(|line| {
        let Some(rest) = line.strip_prefix(name) else {
            return false;
        };
        let after = rest.trim_start();
        let boundary_ok = rest.is_empty() || rest.starts_with(':') || rest.starts_with([' ', '\t']);
        boundary_ok
            && after.contains(':')
            && !after.starts_with(":=")
            && !after.starts_with("::=")
            && !after.starts_with('=')
    })
}
