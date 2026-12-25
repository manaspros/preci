//! Zero-config check discovery.
//!
//! [`discover`] looks for checks in four places, from most to least specific, and uses the
//! first one that yields at least one check. Sources are never merged (spec §6.3):
//!
//! 1. `.preci.yml` ([`Source::PreciYml`]). Read from the working tree here; resolving it from
//!    the base branch is the caller's job.
//! 2. The repo's own CI entry point: `bin/ci`, `make ci`, `npm run ci`, `just ci`, `mise run ci`
//!    ([`Source::CiEntry`]).
//! 3. The `run:` steps of `.github/workflows/*.yml` ([`Source::Workflow`]). Setup `uses:` steps
//!    are dropped and known wrapper actions become their CLI. Whatever isn't clearly a check, and
//!    any other action, becomes a [`Where::Remote`] check, which doesn't run here.
//! 4. Scripts and conventions: `package.json` scripts and Makefile targets
//!    ([`Source::Scripts`]), then `cargo test`, `go test ./...` and `pytest`
//!    ([`Source::Convention`]).

mod ci_entry;
mod condition;
mod conventions;
mod package;
mod path_filter;
mod scripts;
mod shell;
pub mod typed;
mod verdict;
mod workflows;

pub use workflows::{hosted, skip};

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use preci_core::config::{CheckDef, CheckKind, ConfigError, Where, parse_config};
use preci_core::git::Repo;
use preci_core::retry::again;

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Publishes,
    Installs,
    Settings,
    Outside,
    Repo,
    ReleaseJob,
    JobWrites,
    Action,
    OnlyOnGitHub,
    Condition,
    Shell,
    /// Its job has a database or a container of its own, or gets the address of one.
    Services,
    /// Production, staging and the like.
    RealUsers,
    /// It repairs or formats the files that it should only look at.
    Rewrites,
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
            Why::JobWrites => "a script in a job that may write to GitHub",
            Why::Action => "an action, only GitHub can run it",
            Why::OnlyOnGitHub => "needs values that only GitHub has",
            Why::Condition => "runs only under a condition",
            Why::Shell => "written for another shell",
            Why::Services => "needs the database or container of its job",
            Why::RealUsers => "uses production or staging settings",
            Why::Rewrites => "changes your files",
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
            Why::JobWrites => (
                "is a script in a job that may write to GitHub",
                "are scripts in a job that may write to GitHub",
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
            Why::Services => (
                "needs the database or container of its job",
                "need the database or container of their job",
            ),
            Why::RealUsers => (
                "uses production or staging settings",
                "use production or staging settings",
            ),
            Why::Rewrites => ("changes your files", "change your files"),
            Why::Unclear => ("is not clearly a check", "are not clearly checks"),
        };
        match count {
            1 => format!("1 step {one}"),
            n => format!("{n} steps {more}"),
        }
    }

    /// Whether it can be a check that the user may want to run here as it is.
    pub fn may_be_a_check(self) -> bool {
        matches!(
            self,
            Why::Unclear | Why::JobWrites | Why::Condition | Why::Services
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

/// One discovery source: looks under a repo root and returns the checks it finds, if any.
type Finder = fn(&Path) -> Result<Vec<DiscoveredCheck>, DiscoverError>;

/// Find the checks to run for `repo`, using the highest-precedence source that has any.
///
/// An empty repo is not an error: it yields `Ok(vec![])`, and the caller decides what to tell
/// the user. A `.preci.yml` that exists but is invalid *is* an error, so a typo never silently
/// falls back to guessed checks.
pub fn discover(repo: &Repo) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    discover_in(repo, true)
}

/// [`discover_detected`] with other workflows than the ones in the repo: their text by file name.
/// All else is read from the repo, because that is what their steps would run here.
pub fn discover_with_workflows(
    repo: &Repo,
    workflows: &BTreeMap<String, String>,
) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let root = repo.root.as_path();
    let found = ci_entry::discover(root)?;
    if !found.is_empty() {
        return Ok(found);
    }
    let found = workflows::of_files(root, workflows)?;
    if !found.is_empty() {
        return Ok(found);
    }
    let found = scripts::discover(root)?;
    if !found.is_empty() {
        return Ok(found);
    }
    conventions::discover(root)
}

/// [`discover`] without looking at `.preci.yml`: what preci would guess for this repo. `preci
/// init` uses it to write a `.preci.yml`, including when one already exists and is being replaced.
pub fn discover_detected(repo: &Repo) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    discover_in(repo, false)
}

/// Only the steps of the workflows under `root`, which need not be a repo. The `package.json` files
/// there say what the scripts do that a step runs.
pub fn discover_workflows(root: &Path) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    workflows::discover(root)
}

fn discover_in(repo: &Repo, with_config: bool) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let root = repo.root.as_path();
    let sources: [Finder; 5] = [
        preci_yml,
        ci_entry::discover,
        workflows::discover,
        scripts::discover,
        conventions::discover,
    ];
    for find in sources.into_iter().skip(usize::from(!with_config)) {
        let found = find(root)?;
        if !found.is_empty() {
            return Ok(found);
        }
    }
    Ok(vec![])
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

/// Read `rel` under `root`. `None` when it is missing, or a folder. Any other failure is an error,
/// but text that is not UTF-8 is none: these files belong to other tools.
pub(crate) fn read_optional(root: &Path, rel: &str) -> Result<Option<String>, DiscoverError> {
    let path = root.join(rel);
    let read = again(|| match std::fs::read(&path) {
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidInput) => Ok(None),
        Err(_) if path.is_dir() => Ok(None),
        read => read.map(Some),
    });
    match read {
        Ok(bytes) => Ok(bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())),
        Err(source) => Err(DiscoverError::Io {
            path: rel.to_string(),
            source,
        }),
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

/// Guess what a check does from its name and command, using whole words only so that
/// `latest` is not a test and `typecheck` is not a test.
pub(crate) fn infer_kind(text: &str) -> CheckKind {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has = |set: &[&str]| words.iter().any(|w| set.contains(w));
    if has(&["typecheck", "tsc", "mypy", "pyright"])
        || (has(&["type"]) && has(&["check", "checks"]))
    {
        CheckKind::Typecheck
    } else if has(&[
        "lint", "linter", "eslint", "clippy", "ruff", "golangci", "flake8", "rubocop", "fmt",
    ]) {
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
    for c in text.chars() {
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
    if is_file(root, "pnpm-lock.yaml") {
        "pnpm"
    } else if is_file(root, "yarn.lock") {
        "yarn"
    } else if is_file(root, "bun.lockb") || is_file(root, "bun.lock") {
        "bun"
    } else {
        "npm"
    }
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
