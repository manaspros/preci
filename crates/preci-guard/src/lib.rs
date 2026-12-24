//! Test-integrity guard: flags changes that make checks pass by weakening them.

mod edit;
mod markers;
mod rules;
mod tokens;

use preci_core::git::Repo;
use preci_core::report::GuardFlag;

pub use edit::edited;

/// Which files count as protected configuration.
#[derive(Debug, Clone)]
pub struct GuardConfig {
    /// Glob patterns. `path#section` protects only that section of a TOML file.
    pub protected: Vec<String>,
}

impl Default for GuardConfig {
    fn default() -> Self {
        GuardConfig {
            protected: [
                ".preci.yml",
                ".github/workflows/**",
                ".gitlab-ci.yml",
                "bitbucket-pipelines.yml",
                "**/jest.config.*",
                "**/vitest.config.*",
                "pytest.ini",
                "pyproject.toml#tool.pytest",
                "**/.eslintrc*",
            ]
            .map(String::from)
            .to_vec(),
        }
    }
}

/// A changed file without its contents, as a code host lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub path: String,
    /// The name before, when the file was renamed.
    pub old_path: Option<String>,
    pub deleted: bool,
}

/// What [`by_name`] finds.
#[derive(Debug, Clone, Default)]
pub struct ByName {
    pub flags: Vec<GuardFlag>,
    /// Files of which only a section is protected. Whether that changed needs their contents: see
    /// [`section_changed`].
    pub sections: Vec<(Changed, String)>,
}

/// The rules that need only the names of the changed files: deleted test files, and edits of
/// protected files. The others look at lines, so they need the repo.
pub fn by_name(changes: &[Changed], cfg: &GuardConfig) -> ByName {
    rules::by_name(changes, cfg)
}

/// Whether the guard takes the file at `path` for a test.
pub fn is_test(path: &str) -> bool {
    rules::is_test(path)
}

/// Whether the TOML tables named `section`, or below it, differ.
pub fn section_changed(before: &str, now: &str, section: &str) -> bool {
    rules::toml_section(before, section) != rules::toml_section(now, section)
}

pub fn evaluate(
    repo: &Repo,
    base: Option<&str>,
    cfg: &GuardConfig,
    tests_run_now: Option<u32>,
    tests_run_base: Option<u32>,
) -> Vec<GuardFlag> {
    evaluate_with_note(repo, base, cfg, tests_run_now, tests_run_base).0
}

/// Like [`evaluate`], plus a note when `base` was given but does not exist: the guard then
/// compared against HEAD only and says so here.
pub fn evaluate_with_note(
    repo: &Repo,
    base: Option<&str>,
    cfg: &GuardConfig,
    tests_run_now: Option<u32>,
    tests_run_base: Option<u32>,
) -> (Vec<GuardFlag>, Option<String>) {
    rules::evaluate_with_note(repo, base, cfg, tests_run_now, tests_run_base)
}
