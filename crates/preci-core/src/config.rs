//! The `.preci.yml` model, its parser and its JSON Schema.
//!
//! The public types ([`Config`], [`CheckDef`]) hold resolved values. Parsing goes
//! through private `Raw*` types so that defaults which depend on other fields
//! (`rerun_failed` depends on `kind`) are applied in one place, and so that the
//! published JSON Schema describes what users may write, not what we store.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::repo_name::RepoName;

/// Config files with any other `version` are rejected.
pub const CONFIG_VERSION: u32 = 1;

/// A parsed and validated `.preci.yml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Config {
    pub version: u32,
    pub checks: IndexMap<String, CheckDef>,
    pub triggers: Vec<Trigger>,
    /// What a failing check does.
    pub mode: Mode,
    /// What a test-guard flag does. Follows `mode` when the file does not say.
    pub guard: GuardMode,
    /// `mode` as the file has it, `None` when it does not say. Never part of the JSON or the hash.
    #[serde(skip)]
    pub mode_set: Option<Mode>,
    /// `guard` as the file has it, `None` when it does not say. Never part of the JSON or the hash.
    #[serde(skip)]
    pub guard_set: Option<GuardMode>,
    /// The checks whose `required` is written in the file. Never part of the JSON or the hash.
    #[serde(skip)]
    pub required_set: BTreeSet<String>,
    /// What a push does that can't be checked because the computer lacks memory or disk space.
    #[serde(skip_serializing_if = "OnNoResources::is_push")]
    pub on_no_resources: OnNoResources,
    /// The org server this repo belongs to. The fields from here on are left out of the JSON when
    /// empty, so a config without them hashes as it did before they existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<OrgRef>,
    /// Commands that prepare a clean worktree, as argument arrays.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub setup: Vec<Vec<String>>,
    /// Globs of the files that `setup` reads. Only the org policy can name them; when empty,
    /// `setup` may read every file.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub setup_inputs: Vec<String>,
    /// The hosted CI jobs that local checks can stand in for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hosted: Vec<HostedJob>,
    /// Whether GitHub may skip the jobs of a pull request, too.
    #[serde(skip_serializing_if = "PullRequests::is_run")]
    pub hosted_pull_requests: PullRequests,
    /// Whether a push or a pull request checks a clean copy of the commit instead of the working copy.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub clean: bool,
    /// Names of variables that a run on a clean copy gets from the shell, too.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pass_env: Vec<String>,
    /// The central repo whose checks this repo shares.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared: Option<RepoName>,
    /// The checks that are turned off. [`crate::policy::switch_off`] takes them out of `checks`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disabled: Vec<Disabled>,
}

/// A check that does not run, and why. It holds for a check of that name that is added later, too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    deny_unknown_fields,
    expecting = "an entry with `check` and `reason`, like {check: e2e, reason: the test account is locked}"
)]
pub struct Disabled {
    /// The name of the check, compared exactly.
    pub check: String,
    /// Why it is off, for everyone who misses its result.
    pub reason: String,
}

/// Refuse entries that turn nothing off, or that don't say why.
pub(crate) fn resolve_disabled(entries: Vec<Disabled>) -> Result<Vec<Disabled>, ConfigError> {
    let mut seen = BTreeSet::new();
    for Disabled { check, reason } in &entries {
        let wrong = if check.trim().is_empty() {
            "`disabled` has an entry with an empty `check`; write the name of the check".to_string()
        } else if check.contains('*') {
            format!(
                "`disabled` has `check: {check}`, but names are compared exactly and `*` matches nothing; write one entry for each check"
            )
        } else if reason.trim().is_empty() {
            format!("`disabled` gives no `reason` for `{check}`; say why it is off")
        } else if !seen.insert(check) {
            format!("`disabled` lists `{check}` twice; keep one entry")
        } else {
            continue;
        };
        return Err(ConfigError::plain(wrong));
    }
    Ok(entries)
}

impl Config {
    /// Check that every `depends_on` names a check, that no checks wait for each other, and that
    /// every `replaces` names a hosted job.
    ///
    /// `parse_config` does this only for a file without `org` and `shared`. Whoever runs a config with one must
    /// call this first: the runner ignores names it does not know.
    pub fn check_names(&self) -> Result<(), ConfigError> {
        let or_policy = match (&self.org, &self.shared) {
            (Some(_), _) => " or in the org policy",
            (None, Some(_)) => " or in the shared checks",
            (None, None) => "",
        };
        for (name, def) in &self.checks {
            if let Some(dep) = def
                .depends_on
                .iter()
                .find(|d| !self.checks.contains_key(*d))
            {
                return Err(ConfigError::plain(format!(
                    "check `{name}` depends on `{dep}`, which is not defined under `checks`{or_policy}"
                )));
            }
            if let Some(job) = def
                .replaces
                .iter()
                .filter(|id| !names_a_step(id))
                .find(|id| !self.hosted.iter().any(|job| job.id == **id))
            {
                return Err(ConfigError::plain(format!(
                    "check `{name}` replaces `{job}`, which is not listed under `hosted`{or_policy}"
                )));
            }
        }
        self.check_cycles()
    }

    fn check_cycles(&self) -> Result<(), ConfigError> {
        let depends_on =
            |(name, def): (&'_ String, &'_ CheckDef)| (name.clone(), def.depends_on.clone());
        let Some(cycle) = find_cycle(&self.checks.iter().map(depends_on).collect()) else {
            return Ok(());
        };
        Err(ConfigError::plain(match cycle.as_slice() {
            [only] => format!("check `{only}` depends on itself, so it can never start"),
            names => format!(
                "the checks `{}` wait for each other through `depends_on`, so none of them can start",
                names.join("`, `")
            ),
        }))
    }
}

/// Whether an entry of `replaces` names one step of a hosted job, as in `ci.yml/test: npm test`, and
/// not a whole job. Then it needs no entry under `hosted`, and counts for no savings.
pub fn names_a_step(replaces: &str) -> bool {
    replaces.contains(": ")
}

/// Checks that wait for each other, in order, if there are any. `depends_on` is by check name;
/// names it does not have are ignored.
pub(crate) fn find_cycle(depends_on: &BTreeMap<String, Vec<String>>) -> Option<Vec<String>> {
    let mut left: BTreeSet<&str> = depends_on.keys().map(String::as_str).collect();
    let waits_for = |name: &str, left: &BTreeSet<&str>| {
        let dep = depends_on[name].iter().find(|d| left.contains(d.as_str()));
        dep.map(String::as_str)
    };
    while let Some(ready) = left.iter().copied().find(|n| waits_for(n, &left).is_none()) {
        left.remove(ready);
    }
    // Everything left waits for something left, so following that ends in a loop.
    let mut path = vec![left.first().copied()?];
    loop {
        let next = waits_for(path[path.len() - 1], &left)?;
        if let Some(start) = path.iter().position(|name| *name == next) {
            return Some(path[start..].iter().map(|n| (*n).to_string()).collect());
        }
        path.push(next);
    }
}

/// The org server and the keys its policy bundles must be signed with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OrgRef {
    /// The server's URL, such as `https://preci.example.com`.
    pub server: String,
    /// Public keys that may sign policy bundles, each written `ed25519:<base64>`.
    pub bundle_keys: Vec<String>,
}

/// One hosted CI job, or one matrix leg of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostedJob {
    /// Workflow file and job, such as `ci.yml/test`.
    pub id: String,
    /// The matrix value of this leg, such as `windows-latest`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg: Option<serde_json::Value>,
    /// The job name as GitHub shows it, such as `test (windows-latest)`.
    pub name: String,
    /// The operating system the job runs on.
    pub os: Os,
    /// Tool versions the job uses, such as `node: "22"`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub toolchain: BTreeMap<String, String>,
    /// The runner's price group: `linux`, `windows`, `macos` or a name of your own. Defaults to `os`.
    #[serde(default)]
    pub runner: String,
}

/// One check, with every default already applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckDef {
    pub run: Vec<String>,
    pub shell: bool,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    #[serde(serialize_with = "serialize_timeout")]
    pub timeout: Option<Duration>,
    pub depends_on: Vec<String>,
    pub paths: Vec<String>,
    pub report: Option<ReportSpec>,
    pub parser: Option<ParserKind>,
    pub rerun_failed: u32,
    pub required: bool,
    pub r#where: Where,
    pub os: Vec<Os>,
    pub kind: CheckKind,
    /// Ids of the `hosted` jobs that this check stands in for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub replaces: Vec<String>,
    /// How to run and judge a `kind: eval` check. Set exactly when `kind` is `eval`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eval: Option<EvalSpec>,
    /// Which build hosts may take a `where: host` check. `None` means any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<HostReq>,
    /// A CEL condition, as written. The check is skipped when it is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// The command with which `preci fix` repairs what the check finds. Written like `run`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<Vec<String>>,
    /// The most memory the check may use, in bytes. Above it only this check is stopped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<u64>,
}

/// Where a check writes a structured report, and in which format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportSpec {
    pub format: ReportFormat,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ReportFormat {
    Junit,
    GoTestJson,
    JestJson,
    VitestJson,
    CargoLibtestJson,
    EslintJson,
    RuffJson,
    Sarif,
}

/// Text parsers for tools that cannot write a structured report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ParserKind {
    Tsc,
    Pytest,
    Mypy,
    GolangciLint,
    Generic,
}

/// What a failing check does: stop the push, warn, or run in the background.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Block,
    Warn,
    Async,
}

/// What a test-guard flag does: stop the push, or only be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum GuardMode {
    Block,
    Warn,
}

impl GuardMode {
    /// The setting when `guard` is not in the file: the guard blocks exactly when `mode` does.
    pub fn following(mode: Mode) -> GuardMode {
        match mode {
            Mode::Block => GuardMode::Block,
            Mode::Warn | Mode::Async => GuardMode::Warn,
        }
    }
}

/// What happens to a push that can't be checked only because this computer lacks memory or disk
/// space. A real failure in another check holds the push either way.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum OnNoResources {
    /// The push goes ahead, marked as not checked, and hosted CI checks it.
    #[default]
    Push,
    Block,
}

impl OnNoResources {
    /// Left out of the JSON then, so that a config without the setting hashes as before.
    pub fn is_push(&self) -> bool {
        *self == OnNoResources::Push
    }
}

/// What GitHub does with the jobs of a pull request whose checks passed before the push. GitHub
/// tests a pull request together with the default branch as it is when the pull request opens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PullRequests {
    #[default]
    Run,
    Skip,
}

impl PullRequests {
    /// Left out of the JSON then, so that a config without the setting hashes as before.
    pub fn is_run(&self) -> bool {
        *self == PullRequests::Run
    }
}

/// Agent events that start a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    Push,
    Pr,
}

/// `local` checks run on this machine; `remote` ones are left to hosted CI; `host` ones run on a
/// build host of the org.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Where {
    #[default]
    Local,
    Remote,
    Host,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Linux,
    Macos,
    Windows,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum CheckKind {
    Test,
    Lint,
    Typecheck,
    Build,
    #[default]
    Other,
    /// Scores a model-backed feature and compares it with the base branch.
    Eval,
}

/// A config problem, with the position in the YAML when we know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub message: String,
    pub line: Option<usize>,
    pub column: Option<usize>,
    /// The file with the problem is the one on the base branch, and is deleted in the working copy.
    pub deleted_here: bool,
    /// What to do, when that isn't to fix the file and check it again. Ends the message.
    next: Option<&'static str>,
}

/// A `.preci.yml` can't excuse a test: that takes a reviewed change of the policy repo.
const QUARANTINE: &str = "A repo can't excuse its own tests; that takes a reviewed change of the org's policy. Remove `quarantine` here. Then, in the policy repo, run `preci quarantine add \"<test>\" --check <check> --repo <owner>/<name> --days 14 --reason \"<why>\"`.";

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, ".preci.yml")?;
        if self.deleted_here {
            write!(f, " on the base branch")?;
        }
        write!(f, " is invalid")?;
        match (self.line, self.column) {
            (Some(line), Some(column)) => write!(f, " at line {line}, column {column}")?,
            (Some(line), None) => write!(f, " at line {line}")?,
            _ => {}
        }
        if let Some(next) = self.next {
            return write!(f, ": {}. {next}", self.message);
        }
        let next = if self.deleted_here {
            "It is deleted here, but the base branch's file still applies. Put a corrected .preci.yml back"
        } else {
            "Fix that"
        };
        write!(
            f,
            ": {}. {next}, then run `preci doctor` to check the file.",
            self.message
        )
    }
}

impl std::error::Error for ConfigError {}

impl ConfigError {
    pub(crate) fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            line: None,
            column: None,
            deleted_here: false,
            next: None,
        }
    }

    /// The same problem, in the base branch's copy of a file that is deleted here.
    pub fn deleted_here(self) -> Self {
        Self {
            deleted_here: true,
            ..self
        }
    }
}

/// Parse and validate the text of a `.preci.yml`.
pub fn parse_config(yaml: &str) -> Result<Config, ConfigError> {
    let raw: RawConfig = serde_norway::from_str(yaml).map_err(|e| {
        let location = e.location();
        let full = e.to_string();
        // serde_norway appends " at line X column Y"; we print the position ourselves.
        let message = match full.rfind(" at line ") {
            Some(i) if location.is_some() => full[..i].to_string(),
            _ => full,
        };
        let quarantine = message.contains("unknown field `quarantine`");
        ConfigError {
            next: quarantine.then_some(QUARANTINE),
            message,
            line: location.as_ref().map(|l| l.line()),
            column: location.as_ref().map(|l| l.column()),
            deleted_here: false,
        }
    })?;
    raw.resolve()
}

/// The JSON Schema for `.preci.yml`, as committed in `schemas/preci.schema.json`.
pub fn json_schema() -> serde_json::Value {
    let schema = schemars::schema_for!(RawConfig);
    serde_json::to_value(schema).expect("a JSON Schema always serializes")
}

// ---- raw (as written) types -------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "preci configuration (.preci.yml)")]
struct RawConfig {
    /// Config format version. Only `1` exists.
    #[serde(default = "default_version")]
    version: u32,
    /// Checks to run, keyed by name. Order is kept.
    #[serde(default, deserialize_with = "unique_keys")]
    checks: IndexMap<String, RawCheck>,
    /// Agent events that start a run. Defaults to `[push, pr]`.
    #[serde(default = "default_triggers")]
    triggers: Vec<Trigger>,
    /// What a failing check does. `block` stops the push, `warn` reports it, `async` runs in the background.
    #[serde(default)]
    #[schemars(with = "Mode", default = "Mode::default")]
    mode: Option<Mode>,
    /// What a test-guard flag does. `block` stops the push, `warn` only shows it. Without it the guard blocks when `mode` is `block` and warns otherwise.
    #[serde(default)]
    guard: Option<GuardMode>,
    /// What a push does when a check can't run because this computer lacks memory or disk space. `push` lets it go ahead, marked as not checked, so that hosted CI checks it. `block` holds it. A real failure holds the push either way.
    #[serde(default)]
    on_no_resources: OnNoResources,
    /// The org server this repo belongs to, and the keys that may sign its policy.
    #[serde(default)]
    org: Option<OrgRef>,
    /// The central git repo whose checks this repo shares, as `owner/name` on github.com or `host/owner/name`. preci reads its default branch with your own git access. The key counts once it is on this repo's default branch.
    #[serde(default)]
    shared: Option<String>,
    /// Checks of this file that do not run, each with a reason. A check that the shared checks or the org policy define can only be turned off there.
    #[serde(default)]
    disabled: Vec<Disabled>,
    /// Commands that prepare a clean checkout, such as `npm ci`. Write one as an argument list if it needs quotes or shell characters.
    #[serde(default)]
    setup: Vec<StringOrList>,
    /// The hosted CI jobs that checks can stand in for with `replaces`.
    #[serde(default)]
    hosted: Vec<HostedJob>,
    /// What GitHub does with the jobs of a pull request that `preci hosted` can skip. `run` runs them, unless the default branch only takes branches that are up to date. `skip` skips them always: a pull request that is opened after the default branch moved is then not tested with the newest one.
    #[serde(default)]
    hosted_pull_requests: PullRequests,
    /// `true`: a push or a pull request checks a clean copy of the commit, as `preci run --clean` does, without files that git doesn't have and variables that only your shell sets. The key counts once it is on the default branch.
    #[serde(default)]
    clean: bool,
    /// Variables of your shell that `setup` and the checks get on a clean copy, too, such as a login for a private registry. Only names: the values stay on your computer. A person approves each name. The key counts once it is on the default branch. A build host passes none of them.
    #[serde(default)]
    pass_env: Vec<String>,
}

fn default_version() -> u32 {
    CONFIG_VERSION
}

fn default_triggers() -> Vec<Trigger> {
    vec![Trigger::Push, Trigger::Pr]
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawCheck {
    /// The command as an argument array. A single string is allowed only with `shell: true`.
    pub(crate) run: StringOrList,
    /// Run `run` through a shell. Several lines run in bash and stop at the first one that fails.
    /// One line runs in `sh`, or on Windows in `cmd` unless it is written for a shell such as bash.
    #[serde(default)]
    pub(crate) shell: bool,
    /// Working directory, relative to the repo root.
    #[serde(default)]
    pub(crate) cwd: Option<PathBuf>,
    /// Extra environment variables.
    #[serde(default, deserialize_with = "unique_keys")]
    pub(crate) env: BTreeMap<String, String>,
    /// Time limit such as `90s` or `15m`. Without one it is 30 minutes. In a hook, all checks
    /// together get 25.
    #[serde(default, deserialize_with = "deserialize_timeout")]
    #[schemars(with = "Option<String>")]
    pub(crate) timeout: Option<Duration>,
    /// Names of checks that must pass first.
    #[serde(default)]
    pub(crate) depends_on: Vec<String>,
    /// Globs, counted from the repo root, in which `*` also matches `/`. The check is skipped when
    /// none of them match a changed file.
    #[serde(default)]
    pub(crate) paths: Vec<String>,
    /// A structured report the check writes.
    #[serde(default)]
    pub(crate) report: Option<ReportSpec>,
    /// A text parser, for tools without a structured report.
    #[serde(default)]
    pub(crate) parser: Option<ParserKind>,
    /// Re-runs of failed tests, used to spot flaky tests. Defaults to 1 for `kind: test`, else 0.
    #[serde(default)]
    pub(crate) rerun_failed: Option<u32>,
    /// A failing required check fails the run. Defaults to true.
    #[serde(default)]
    #[schemars(with = "bool", default = "default_true")]
    pub(crate) required: Option<bool>,
    /// `remote` checks never run locally. `host` checks run on a build host of the org.
    #[serde(default)]
    pub(crate) r#where: Where,
    /// Operating systems the check runs on. Empty means all.
    #[serde(default)]
    pub(crate) os: Vec<Os>,
    /// What the check does; drives defaults and digest wording.
    #[serde(default)]
    pub(crate) kind: CheckKind,
    /// Ids of the `hosted` jobs this check stands in for, such as `ci.yml/test`. With a step, as in `ci.yml/test: npm test`, it says that this check does the same as that step, so that GitHub can skip the job after a passing run here (`preci hosted`).
    #[serde(default)]
    pub(crate) replaces: Vec<String>,
    /// How to run and judge a `kind: eval` check.
    #[serde(default)]
    pub(crate) eval: Option<RawEval>,
    /// Which build hosts may take a `where: host` check.
    #[serde(default)]
    pub(crate) host: Option<HostReq>,
    /// A CEL condition over `files`, `branch` and `repo`, such as `files.exists(f, f.startsWith("ml/"))`. `repo` is written as in the policy files: `acme/web` on github.com, `gitlab.com/acme/web` elsewhere. The check is skipped when it is false, and runs when that can't be told.
    #[serde(default)]
    pub(crate) when: Option<String>,
    /// The command that repairs what this check finds, written like `run`. Only `preci fix` runs it, never a push. For well-known tools preci finds it by itself. Not for `kind: test`.
    #[serde(default)]
    pub(crate) fix: Option<StringOrList>,
    /// The most memory the check may use together with every process it starts, such as `4GB` or `900MB`. Above it preci stops this check and nothing else. Without it only the computer's own memory counts.
    #[serde(default, deserialize_with = "deserialize_memory")]
    #[schemars(with = "Option<String>")]
    pub(crate) memory: Option<u64>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum StringOrList {
    One(String),
    Many(Vec<String>),
}

/// A mapping whose keys are all different. Without this the last of two equal keys wins, and
/// nobody notices that the first one doesn't count.
pub(crate) fn unique_keys<'de, D, M, V>(d: D) -> Result<M, D::Error>
where
    D: Deserializer<'de>,
    M: Default + Extend<(String, V)>,
    V: Deserialize<'de>,
{
    struct Unique<M, V>(PhantomData<(M, V)>);

    impl<'de, M, V> Visitor<'de> for Unique<M, V>
    where
        M: Default + Extend<(String, V)>,
        V: Deserialize<'de>,
    {
        type Value = M;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<M, A::Error> {
            let mut map = M::default();
            let mut seen = BTreeSet::new();
            while let Some(key) = entries.next_key::<String>()? {
                if seen.contains(&key) {
                    return Err(serde::de::Error::custom(format!(
                        "`{key}` is written twice, and only one of the two would count"
                    )));
                }
                seen.insert(key.clone());
                map.extend([(key, entries.next_value()?)]);
            }
            Ok(map)
        }
    }

    d.deserialize_map(Unique(PhantomData))
}

fn deserialize_timeout<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    let text = Option::<String>::deserialize(d)?;
    text.map(|t| {
        humantime::parse_duration(&t).map_err(|e| {
            serde::de::Error::custom(format!(
                "timeout `{t}` is not a duration like `90s` or `15m` ({e})"
            ))
        })
    })
    .transpose()
}

/// `4GB`, `900 MB` or `1.5GB` in bytes, counted in steps of 1024.
pub fn parse_memory(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let (number, unit) = text.split_at(split);
    let unit = match unit.trim().to_ascii_uppercase().as_str() {
        "MB" | "M" | "MIB" => 1u64 << 20,
        "GB" | "G" | "GIB" => 1 << 30,
        _ => return None,
    };
    let bytes = number.parse::<f64>().ok()? * unit as f64;
    (bytes >= 1.0 && bytes < u64::MAX as f64).then_some(bytes as u64)
}

fn deserialize_memory<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let text = Option::<String>::deserialize(d)?;
    text.map(|t| {
        parse_memory(&t).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "memory `{t}` is not an amount like `4GB` or `900MB`"
            ))
        })
    })
    .transpose()
}

fn serialize_timeout<S: Serializer>(v: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(d) => s.serialize_some(&humantime::format_duration(*d).to_string()),
        None => s.serialize_none(),
    }
}

/// Characters that mean something to a shell. A `setup` string is split at spaces and never sees
/// a shell, so one with any of these would not do what it says.
const SHELL_CHARS: &[char] = &['"', '\'', '`', '\\', '|', '&', ';', '<', '>', '$'];

/// `setup` as argument arrays: a string is split at spaces, a list is taken as it is.
pub(crate) fn resolve_setup(raw: Vec<StringOrList>) -> Result<Vec<Vec<String>>, ConfigError> {
    raw.into_iter()
        .map(|command| {
            let argv = match command {
                StringOrList::Many(argv) => argv,
                StringOrList::One(text) if text.contains(SHELL_CHARS) => {
                    return Err(ConfigError::plain(format!(
                        "the `setup` command `{text}` has quotes or shell characters, and it does not run in a shell; write it as a list like [\"npm\", \"ci\"]"
                    )));
                }
                StringOrList::One(text) => text.split_whitespace().map(String::from).collect(),
            };
            if argv.first().is_none_or(|program| program.trim().is_empty()) {
                return Err(ConfigError::plain("`setup` has an empty command"));
            }
            Ok(argv)
        })
        .collect()
}

/// Each name of `pass_env` once.
fn resolve_pass_env(names: Vec<String>) -> Result<Vec<String>, ConfigError> {
    let mut found: Vec<String> = Vec::new();
    for name in names {
        // Whoever writes `NAME=value` may have put a secret there, so it is not repeated.
        if name.contains('=') {
            return Err(ConfigError::plain(
                "`pass_env` has an entry with a `=`. Write only the name of the variable: its value comes from your shell",
            ));
        }
        let fits = |c: char| c.is_ascii_alphanumeric() || "_().-".contains(c);
        if name.is_empty() || !name.chars().all(fits) {
            return Err(ConfigError::plain(format!(
                "`pass_env` has `{}`, which is not the name of a variable. Write one name for each entry, like `pass_env: [NPM_TOKEN]`",
                name.escape_debug()
            )));
        }
        if !found.contains(&name) {
            found.push(name);
        }
    }
    Ok(found)
}

/// Check `hosted` entries and fill in `runner`.
pub(crate) fn resolve_hosted(mut jobs: Vec<HostedJob>) -> Result<Vec<HostedJob>, ConfigError> {
    for job in &mut jobs {
        if !matches!(job.id.split_once('/'), Some((file, name)) if !file.is_empty() && !name.is_empty())
        {
            return Err(ConfigError::plain(format!(
                "the `hosted` job id `{}` is not a workflow file and a job, like `ci.yml/test`",
                job.id
            )));
        }
        if job.runner.is_empty() {
            job.runner = match job.os {
                Os::Linux => "linux",
                Os::Macos => "macos",
                Os::Windows => "windows",
            }
            .to_string();
        }
    }
    Ok(jobs)
}

impl OrgRef {
    fn check(&self) -> Result<(), ConfigError> {
        if !["https://", "http://"].iter().any(|scheme| {
            self.server
                .strip_prefix(scheme)
                .is_some_and(|h| !h.is_empty())
        }) {
            return Err(ConfigError::plain(format!(
                "`org.server` is `{}`, which is not a URL like `https://preci.example.com`",
                self.server
            )));
        }
        if self.bundle_keys.is_empty() {
            return Err(ConfigError::plain(
                "`org.bundle_keys` is empty, so no policy could be trusted; add the public key of your policy repo",
            ));
        }
        for key in &self.bundle_keys {
            let bytes = key
                .strip_prefix("ed25519:")
                .and_then(|text| STANDARD.decode(text).ok());
            if bytes.is_none_or(|b| b.len() != 32) {
                return Err(ConfigError::plain(format!(
                    "`org.bundle_keys` has `{key}`, which is not a public key like `ed25519:<base64 of 32 bytes>`"
                )));
            }
        }
        Ok(())
    }
}

/// The value of `shared`. Not repeated in the error when it is a URL, which can hold a password.
fn shared_repo(text: &str) -> Result<RepoName, ConfigError> {
    RepoName::parse_plain(text).ok_or_else(|| {
        let shown = match text.contains(['@', ':']) {
            true => "an address".to_string(),
            false => format!("`{}`", text.escape_debug()),
        };
        ConfigError::plain(format!(
            "`shared` is {shown}, and it has to be the name of a repo, like `acme/ci-checks` on github.com or `gitlab.com/acme/ci-checks`"
        ))
    })
}

impl RawConfig {
    fn resolve(self) -> Result<Config, ConfigError> {
        if self.version != CONFIG_VERSION {
            return Err(ConfigError::plain(format!(
                "`version: {}` is not supported (this preci reads `version: {CONFIG_VERSION}`)",
                self.version
            )));
        }
        let mut checks = IndexMap::with_capacity(self.checks.len());
        let mut required_set = BTreeSet::new();
        for (name, raw) in self.checks {
            if raw.required.is_some() {
                required_set.insert(name.clone());
            }
            let def = raw.resolve(&name)?;
            if def.r#where == Where::Host && self.org.is_none() {
                return Err(ConfigError::plain(format!(
                    "check `{name}` has `where: host`, but there is no `org` block, and build hosts belong to an org server; add `org` or remove `where: host`"
                )));
            }
            checks.insert(name, def);
        }
        if let Some(org) = &self.org {
            org.check()?;
        }
        let shared = self.shared.as_deref().map(shared_repo).transpose()?;
        let disabled = resolve_disabled(self.disabled)?;
        let setup = resolve_setup(self.setup)?;
        let hosted = resolve_hosted(self.hosted)?;
        let pass_env = resolve_pass_env(self.pass_env)?;
        let mode = self.mode.unwrap_or_default();
        let config = Config {
            version: self.version,
            checks,
            triggers: self.triggers,
            mode,
            guard: self.guard.unwrap_or_else(|| GuardMode::following(mode)),
            mode_set: self.mode,
            guard_set: self.guard,
            required_set,
            on_no_resources: self.on_no_resources,
            org: self.org,
            setup,
            setup_inputs: Vec::new(),
            hosted,
            hosted_pull_requests: self.hosted_pull_requests,
            clean: self.clean,
            pass_env,
            shared,
            disabled,
        };
        // With an org or shared checks, a name may come from there: the merged config is checked
        // instead.
        if config.org.is_none() && config.shared.is_none() {
            config.check_names()?;
        } else {
            config.check_cycles()?;
        }
        Ok(config)
    }
}

impl RawCheck {
    pub(crate) fn resolve(self, name: &str) -> Result<CheckDef, ConfigError> {
        let run = match self.run {
            StringOrList::Many(v) => v,
            StringOrList::One(s) if self.shell => vec![s],
            StringOrList::One(_) => {
                return Err(ConfigError::plain(format!(
                    "check `{name}` has `run` as a single string; write it as a list like [\"npm\", \"test\"] or add `shell: true`"
                )));
            }
        };
        if run.is_empty() || run[0].trim().is_empty() {
            return Err(ConfigError::plain(format!(
                "check `{name}` has an empty `run` command"
            )));
        }
        let eval = resolve_eval(name, self.kind, self.eval)?;
        for path in &self.paths {
            if let Err(e) = globset::Glob::new(path) {
                return Err(ConfigError::plain(format!(
                    "check `{name}` has `{path}` under `paths`, which is not a valid glob ({})",
                    e.kind()
                )));
            }
        }
        let fix = resolve_fix(name, self.fix, self.shell, self.kind, self.r#where)?;
        let rerun_failed = self
            .rerun_failed
            .unwrap_or(if self.kind == CheckKind::Test { 1 } else { 0 });
        Ok(CheckDef {
            run,
            shell: self.shell,
            cwd: self.cwd,
            env: self.env,
            timeout: self.timeout,
            depends_on: self.depends_on,
            paths: self.paths,
            report: self.report,
            parser: self.parser,
            rerun_failed,
            required: self.required.unwrap_or(true),
            r#where: self.r#where,
            os: self.os,
            kind: self.kind,
            replaces: self.replaces,
            eval,
            host: self.host,
            when: self.when,
            fix,
            memory: self.memory,
        })
    }
}

fn resolve_fix(
    name: &str,
    fix: Option<StringOrList>,
    shell: bool,
    kind: CheckKind,
    place: Where,
) -> Result<Option<Vec<String>>, ConfigError> {
    let fail = |what: &str| Err(ConfigError::plain(format!("check `{name}` {what}")));
    let fix = match fix {
        None => return Ok(None),
        Some(StringOrList::Many(argv)) => argv,
        Some(StringOrList::One(text)) if shell => vec![text],
        Some(StringOrList::One(_)) => {
            return fail(
                "has `fix` as a single string; write it as a list like [\"npm\", \"run\", \"format\"], or add `shell: true`, which counts for `run` and `fix`",
            );
        }
    };
    if fix.first().is_none_or(|program| program.trim().is_empty()) {
        return fail("has an empty `fix` command");
    }
    if matches!(kind, CheckKind::Test | CheckKind::Eval) {
        return fail(
            "has a `fix`, but is a test or an eval, and no command may repair those; remove `fix`",
        );
    }
    if place == Where::Remote {
        return fail(
            "has a `fix`, but `where: remote` keeps it from running here, so nobody could tell whether the fix worked; remove one of them",
        );
    }
    Ok(Some(fix))
}

// ---- evals and build hosts --------------------------------------------------

/// How to run and judge a `kind: eval` check, with every default already applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvalSpec {
    pub tool: EvalTool,
    /// Where the tool writes its results. Needed when `run` calls it through a wrapper.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<PathBuf>,
    /// How often each side is measured, 1 to 20.
    pub trials: u8,
    /// Confidence of the interval in percent: 80, 90, 95 or 99.
    pub confidence: u8,
    /// The drop that is still accepted, in points of 100.
    pub max_drop: u8,
    /// The lowest accepted score, in points of 100, whatever the base scores.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_score: Option<u8>,
    pub on_inconclusive: OnInconclusive,
    pub budget: Budget,
    /// By model name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub prices: BTreeMap<String, Price>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum EvalTool {
    Promptfoo,
    Deepeval,
    Inspect,
    ClaudePlugin,
    /// Not a tool: a plain JSON file of cases and scores that any script can write.
    Cases,
}

/// What an eval does that can't tell whether the score dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OnInconclusive {
    #[default]
    Warn,
    Fail,
}

/// What all trials of one eval may use together. At least one cap is set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// Millionths of a US dollar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub micro_usd: Option<u64>,
}

/// What a model costs, in micro-USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Price {
    pub input: u64,
    pub output: u64,
    /// Input written to the provider's prompt cache. `None`: the provider's highest rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
}

/// Which build hosts may take a check, and how long it may wait for one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostReq {
    /// The host must have all of these labels.
    #[serde(default)]
    pub labels: Vec<String>,
    /// How long to wait for a free host, such as `10m`, which is the default.
    #[serde(
        default,
        deserialize_with = "deserialize_timeout",
        serialize_with = "serialize_timeout",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub queue_timeout: Option<Duration>,
}

impl HostReq {
    /// `queue_timeout`, or 10 minutes.
    pub fn queue_limit(&self) -> Duration {
        self.queue_timeout.unwrap_or(Duration::from_secs(600))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawEval {
    /// The tool that `run` calls. `cases` reads a plain JSON file of cases and scores.
    tool: EvalTool,
    /// Where the tool writes its results. Needed when `run` calls it through a wrapper.
    #[serde(default)]
    output: Option<PathBuf>,
    /// How often to measure the change and the base, 1 to 20.
    #[serde(default = "default_trials")]
    trials: u8,
    /// Confidence of the interval in percent: 80, 90, 95 or 99.
    #[serde(default = "default_confidence")]
    confidence: u8,
    /// The drop that is still accepted, in points of 100.
    #[serde(default = "default_max_drop")]
    max_drop: u8,
    /// The lowest accepted score, in points of 100, whatever the base scores.
    #[serde(default)]
    min_score: Option<u8>,
    /// What to do when there are too few cases, or too much noise, to tell: `warn` or `fail`.
    #[serde(default)]
    on_inconclusive: OnInconclusive,
    /// What all trials may use together. An eval that reaches it does not pass.
    #[serde(default)]
    budget: RawBudget,
    /// What each model costs, by model name. Needed for a budget in dollars.
    #[serde(default)]
    prices: BTreeMap<String, RawPrice>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawBudget {
    /// Input and output tokens together.
    #[serde(default)]
    tokens: Option<u64>,
    /// US dollars, in quotes, such as `"2.50"`. Long prompts, audio and images can cost more than preci counts, and so can a dearer default set in the provider account.
    #[serde(default)]
    usd: Option<Dollars>,
}

/// A model's price as files write it: US dollars per million tokens, in quotes.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawPrice {
    /// US dollars per million input tokens, such as `"3.00"`.
    input: Dollars,
    /// US dollars per million output tokens, such as `"15.00"`.
    output: Dollars,
    /// US dollars per million input tokens written to the provider's prompt cache. Without it,
    /// the provider's highest rate for cache writes is used.
    #[serde(default)]
    cache_write: Option<Dollars>,
}

impl From<RawPrice> for Price {
    fn from(raw: RawPrice) -> Price {
        Price {
            input: raw.input.0,
            output: raw.output.0,
            cache_write: raw.cache_write.map(|price| price.0),
        }
    }
}

/// An amount in micro-USD. Files write dollars in quotes, because a float can't hold every amount.
#[derive(Debug, Clone, Copy, JsonSchema)]
#[schemars(with = "String")]
pub(crate) struct Dollars(pub(crate) u64);

impl Dollars {
    fn parse(text: &str) -> Option<Dollars> {
        let (whole, cents) = text.split_once('.').unwrap_or((text, "0"));
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !digits(whole) || !digits(cents) || cents.len() > 6 {
            return None;
        }
        let micro: u64 = format!("{cents:0<6}").parse().ok()?;
        let whole: u64 = whole.parse().ok()?;
        Some(Dollars(whole.checked_mul(1_000_000)?.checked_add(micro)?))
    }
}

impl<'de> Deserialize<'de> for Dollars {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Amount;
        impl serde::de::Visitor<'_> for Amount {
            type Value = Dollars;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an amount in US dollars in quotes, such as \"2.50\"")
            }
            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Dollars, E> {
                Dollars::parse(text).ok_or_else(|| {
                    E::custom(format!(
                        "`{text}` is not an amount in US dollars like \"2.50\" (digits, and at most 6 after the point)"
                    ))
                })
            }
        }
        d.deserialize_str(Amount)
    }
}

fn default_trials() -> u8 {
    3
}

fn default_confidence() -> u8 {
    95
}

fn default_max_drop() -> u8 {
    5
}

/// Check that `eval` and `kind: eval` come together, and that the settings make sense.
fn resolve_eval(
    name: &str,
    kind: CheckKind,
    raw: Option<RawEval>,
) -> Result<Option<EvalSpec>, ConfigError> {
    let fail = |what: String| Err(ConfigError::plain(format!("check `{name}` {what}")));
    let raw = match (kind == CheckKind::Eval, raw) {
        (false, None) => return Ok(None),
        (true, Some(raw)) => raw,
        (true, None) => {
            return fail(
                "has `kind: eval` but no `eval` block; add one with `tool` and `budget`".into(),
            );
        }
        (false, Some(_)) => {
            return fail("has an `eval` block but not `kind: eval`; add `kind: eval`".into());
        }
    };
    if !(1..=20).contains(&raw.trials) {
        return fail(format!("has `eval.trials: {}`; use 1 to 20", raw.trials));
    }
    if ![80, 90, 95, 99].contains(&raw.confidence) {
        return fail(format!(
            "has `eval.confidence: {}`; use 80, 90, 95 or 99",
            raw.confidence
        ));
    }
    for (field, value) in [
        ("max_drop", Some(raw.max_drop)),
        ("min_score", raw.min_score),
    ] {
        if let Some(value) = value.filter(|v| *v > 100) {
            return fail(format!("has `eval.{field}: {value}`; use 0 to 100"));
        }
    }
    let budget = Budget {
        tokens: raw.budget.tokens,
        micro_usd: raw.budget.usd.map(|d| d.0),
    };
    if budget == Budget::default() {
        return fail(
            "has no `eval.budget`, so nothing would limit what it spends; add `budget: { tokens: 200000 }` or a `usd` amount"
                .into(),
        );
    }
    for (field, cap) in [("tokens", budget.tokens), ("usd", budget.micro_usd)] {
        if cap == Some(0) {
            return fail(format!(
                "has an `eval.budget` with `{field}` at 0, so it could never finish; raise it"
            ));
        }
    }
    if budget.micro_usd.is_some() && raw.prices.is_empty() {
        return fail(
            "has an `eval.budget` in `usd` but no `prices`, and preci has no price list; add `eval.prices` for its models, or use `tokens`"
                .into(),
        );
    }
    Ok(Some(EvalSpec {
        tool: raw.tool,
        output: raw.output,
        trials: raw.trials,
        confidence: raw.confidence,
        max_drop: raw.max_drop,
        min_score: raw.min_score,
        on_inconclusive: raw.on_inconclusive,
        budget,
        prices: raw
            .prices
            .into_iter()
            .map(|(model, price)| (model, price.into()))
            .collect(),
    }))
}
