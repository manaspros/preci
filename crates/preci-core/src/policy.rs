//! Org policy: the files of a policy repo, and how they combine with a repo's `.preci.yml`.
//!
//! Layers apply in order: `org.yml`, each team in name order, the repo's file, `.preci.yml`.
//! A lower layer may add checks and tighten what is there. It changes anything else only where
//! the check lists the field under `overridable`. A check that a layer turns off stays off below it,
//! whoever defines it. The CLI and the server both call [`effective`],
//! so they agree on the config, and on its hash.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;
use std::path::Path;

use globset::{Glob, GlobSetBuilder};
use indexmap::IndexMap;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::value::MapAccessDeserializer;
use serde::de::{
    DeserializeOwned, DeserializeSeed, Error as _, IntoDeserializer, MapAccess, Visitor,
};
use serde::{Deserialize, Deserializer, Serialize};

use crate::config::{
    Budget, CheckDef, CheckKind, Config, ConfigError, Disabled, Dollars, EvalSpec, GuardMode,
    HostedJob, Mode, OnInconclusive, OnNoResources, Price, RawCheck, RawPrice, StringOrList, Where,
    find_cycle, resolve_disabled, resolve_hosted, resolve_setup, unique_keys,
};
use crate::hash::canonical_hash;
use crate::repo_name::RepoName;

const ORG_FILE: &str = "org.yml";
const QUARANTINE_FILE: &str = "quarantine.yml";
const REPO_CONFIG: &str = ".preci.yml";

/// How far ahead the end date of a quarantined test may be.
pub const MAX_QUARANTINE_DAYS: i64 = 30;
const DAY: i64 = 24 * 60 * 60;

/// How far a policy has been rolled out.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Published, but not used.
    #[default]
    Draft,
    /// Results are labelled and nothing is blocked.
    Report,
    /// The verified check requires compliance.
    Enforce,
}

/// Every file of a policy repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicySet {
    pub org: OrgPolicy,
    /// By file name: `teams/payments.yml` is `payments`.
    pub teams: BTreeMap<String, TeamPolicy>,
    /// By lowercase file name: `repos/App.yml` is `app`, for the org's repo of that name on
    /// github.com. On another host the whole path is written: `repos/gitlab.com/acme/app.yml`.
    pub repos: BTreeMap<String, PolicyLayer>,
    /// `quarantine.yml`. No other file can hold entries.
    pub quarantine: Vec<Quarantined>,
}

/// One flaky test that may fail without failing its check, until a date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Quarantined {
    /// Lowercase `host/owner/name`.
    pub repo: String,
    pub check: String,
    /// The test as the digest names it, compared exactly.
    pub test: String,
    /// The last day it counts, in UTC, as `YYYY-MM-DD`.
    pub until: String,
    pub reason: String,
}

impl Quarantined {
    /// Whether the entry counts at `now`, in Unix seconds. One that ends more than
    /// [`MAX_QUARANTINE_DAYS`] ahead doesn't, in case a policy got past [`PolicySet::problems_at`].
    pub fn counts(&self, now: i64) -> bool {
        self.days_left(now)
            .is_some_and(|days| (0..=MAX_QUARANTINE_DAYS).contains(&days))
    }

    /// Days from today to the last day, both in UTC. Negative once it is over.
    pub fn days_left(&self, now: i64) -> Option<i64> {
        Some(day_number(&self.until)? - now.div_euclid(DAY))
    }

    fn is_for(&self, other: &Quarantined) -> bool {
        (&self.repo, &self.check, &self.test) == (&other.repo, &other.check, &other.test)
    }
}

/// Days from 1970-01-01 to `date`, which has to be a real day written `YYYY-MM-DD`.
fn day_number(date: &str) -> Option<i64> {
    let bytes = date.as_bytes();
    let shape = |(i, b): (usize, &u8)| match i {
        4 | 7 => *b == b'-',
        _ => b.is_ascii_digit(),
    };
    if bytes.len() != 10 || !bytes.iter().enumerate().all(shape) {
        return None;
    }
    let part = |range: std::ops::Range<usize>| date.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (part(0..4)?, part(5..7)?, part(8..10)?);
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let length = match month {
        2 => 28 + i64::from(leap),
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return None,
    };
    if !(1..=length).contains(&day) {
        return None;
    }
    // Counted from March, so that a leap day is the last day of its year.
    let (y, m) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let leap_days = y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400);
    Some(y * 365 + leap_days + (153 * m + 2) / 5 + day - 1 - 719_468)
}

/// `org.yml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgPolicy {
    /// The GitHub organization. Repos named without an owner belong to it.
    pub name: String,
    pub layer: PolicyLayer,
    /// Beginnings of the commands that policy files may use.
    pub allow: Vec<Vec<String>>,
    /// Names of the environment variables that checks in policy files may set.
    pub allow_env: Vec<String>,
    pub spot_check_percent: u8,
    /// 0 starts the hosted fallback at once.
    pub fallback_after_minutes: u32,
    /// Micro-USD per minute.
    pub runner_rates: BTreeMap<String, u32>,
    /// How evals reach their models through the org server.
    pub model_proxy: Option<ModelProxy>,
}

/// `model_proxy` in `org.yml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelProxy {
    /// An eval counts only when its model calls went through the server.
    pub required: bool,
    /// The models it passes calls on to. Empty means any.
    pub models: Vec<String>,
    /// For the whole org.
    pub tokens_per_day: Option<u64>,
    pub micro_usd_per_day: Option<u64>,
    /// How long the server keeps answers. 0 means it keeps none.
    pub cache_hours: u32,
    /// By model name. These win over the `prices` of any check.
    pub prices: BTreeMap<String, Price>,
}

/// `teams/<name>.yml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamPolicy {
    /// Lowercase `host/owner/name` of each repo.
    pub repos: Vec<String>,
    pub layer: PolicyLayer,
}

/// The settings every policy file can hold. `None` means the file has no opinion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PolicyLayer {
    pub stage: Option<Stage>,
    pub mode: Option<Mode>,
    pub guard: Option<GuardMode>,
    pub on_no_resources: Option<OnNoResources>,
    pub checks: IndexMap<String, PolicyCheck>,
    pub setup: Vec<Vec<String>>,
    /// Globs of the files that `setup` reads, that of the files above included.
    pub setup_inputs: Vec<String>,
    pub hosted: Vec<HostedJob>,
    /// Globs whose changes the test guard flags.
    pub protected: Vec<String>,
    /// Checks that don't run, wherever they come from.
    pub disabled: Vec<Disabled>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyCheck {
    pub def: CheckDef,
    /// Whether the file says `required`, instead of leaving it at its default.
    pub required_set: bool,
    /// The fields of `def` that lower layers may change.
    pub overridable: BTreeSet<String>,
}

/// Policy files that can't be read, or names that no layer defines. One message each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError {
    pub problems: Vec<String>,
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.problems.join("\n"))
    }
}

impl std::error::Error for PolicyError {}

/// What applies to one repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effective {
    /// Without the checks that are off.
    pub config: Config,
    pub stage: Stage,
    /// `stage` if a file says it.
    pub stage_set: Option<Stage>,
    pub protected: Vec<String>,
    /// The checks that a policy file defines.
    pub from_policy: BTreeSet<String>,
    /// The file that each check comes from, those that are off included.
    pub origins: BTreeMap<String, String>,
    /// The checks that are off, by name.
    pub off: BTreeMap<String, Off>,
    /// The file that owns each hosted job, by job id: the highest one that lists the job under
    /// `hosted` or names it in a check's `replaces`. Only checks from that file or above may claim
    /// the job, and `config` holds no other claims.
    pub job_owners: BTreeMap<String, String>,
    /// This repo's entries of `quarantine.yml`, ended ones included. Ask
    /// [`quarantined`](Effective::quarantined).
    pub quarantine: Vec<Quarantined>,
    pub model_proxy: Option<ModelProxy>,
    /// One line for each setting that isn't used: it would loosen the policy, or does nothing.
    pub notes: Vec<String>,
    /// What `.preci.yml` tries to loosen, which has no effect. `notes` says it, too.
    pub no_effect: Vec<NoEffect>,
}

/// A setting of `.preci.yml` that isn't used, because it would loosen the policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoEffect {
    /// The check it is about, if it is about one.
    pub check: Option<String>,
    pub what: String,
}

/// Why a check doesn't run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Off {
    /// The file that turns it off.
    pub file: String,
    pub reason: String,
    /// The check, if any layer defines it for this repo.
    pub def: Option<CheckDef>,
    /// Checks under other names that run the same command.
    pub again: Vec<String>,
}

impl Effective {
    /// The hash a verified run must carry. The `org` block isn't part of it, so rotating a key
    /// doesn't change it. Neither is `shared`, which only says where the rest came from.
    pub fn hash(&self) -> String {
        #[derive(Serialize)]
        struct Hashed<'a> {
            config: &'a Config,
            protected: &'a [String],
            // Left out when empty, so that a policy without them hashes as before.
            #[serde(skip_serializing_if = "<[_]>::is_empty")]
            quarantine: &'a [Quarantined],
            #[serde(skip_serializing_if = "Option::is_none")]
            model_proxy: Option<&'a ModelProxy>,
        }
        let config = Config {
            org: None,
            shared: None,
            ..self.config.clone()
        };
        canonical_hash(&Hashed {
            config: &config,
            protected: &self.protected,
            quarantine: &self.quarantine,
            model_proxy: self.model_proxy.as_ref(),
        })
    }

    /// Take `checks`, apart from those that `off` names.
    pub fn set_checks(&mut self, checks: IndexMap<String, CheckDef>, off: BTreeMap<String, Off>) {
        (self.config.checks, self.off) = split_off(checks, off);
        self.config.disabled = disabled_by(&self.off);
    }

    /// Whether `test` may fail in `check` at `now`, in Unix seconds.
    pub fn quarantined(&self, check: &str, test: &str, now: i64) -> bool {
        self.quarantine
            .iter()
            .any(|q| q.check == check && q.test == test && q.counts(now))
    }

    /// The checks that stand in for the hosted job `job`.
    pub fn claimers(&self, job: &str) -> Vec<&str> {
        let claims = |def: &CheckDef| def.replaces.iter().any(|id| id == job);
        let checks = self.config.checks.iter();
        checks
            .filter(|(_, def)| claims(def))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Whether local results can stand in for the hosted job `job`, given which checks passed.
    ///
    /// When several checks claim one job, it is covered only if ALL of them passed. A job that
    /// no check claims is never covered, nor is one that a check claims which is off. The caller
    /// still has to compare the platform.
    pub fn covers(&self, job: &str, passed: impl Fn(&str) -> bool) -> bool {
        let claimers = self.claimers(job);
        let mut off = self.off.values().filter_map(|off| off.def.as_ref());
        let waits_for_off = off.any(|def| def.replaces.iter().any(|id| id == job));
        !waits_for_off && !claimers.is_empty() && claimers.into_iter().all(passed)
    }
}

/// The config of `repo`, whose `.preci.yml` on the base branch is `base`.
///
/// A setting that would loosen the policy is left out and noted. A name that no layer defines, or
/// checks that wait for each other, are an error. Callers refuse a set that has
/// [`problems`](PolicySet::problems) before they get here.
pub fn effective(
    set: &PolicySet,
    repo: &RepoName,
    base: &Config,
) -> Result<Effective, PolicyError> {
    let mut merge = Merge::of(&set.org);
    let full_name = repo.to_string();
    for (file, layer) in set.layers_for(&full_name) {
        merge.apply(&file, layer);
    }
    let from_policy = merge.checks.keys().cloned().collect();
    merge.apply(REPO_CONFIG, &layer_of(base));
    merge.finish_names()?;

    let mut notes: Vec<String> = merge.refusals.iter().map(Refusal::note).collect();
    let own = merge.refusals.iter().filter(|r| r.file == REPO_CONFIG);
    let no_effect = own
        .map(|r| NoEffect {
            check: r.check.clone(),
            what: r.what.clone(),
        })
        .collect();
    notes.extend(
        merge
            .idle_hosts()
            .filter(|(_, file)| *file == REPO_CONFIG)
            .map(|(name, file)| idle_host(name, file)),
    );
    notes.extend(set.other_hosts(repo));
    let origins = merge.origins();
    let (checks, off) = merge.take_off();
    notes.extend(same_commands(&off));

    let mode = merge.mode.map_or(base.mode, |(mode, _)| mode);
    // Nobody setting the guard means nobody set `mode` either, so the defaults in `base` hold.
    let guard = merge.guard.map_or(base.guard, |(guard, _)| guard);
    let required_set = checks.keys().cloned().collect();
    Ok(Effective {
        config: Config {
            version: base.version,
            checks,
            triggers: base.triggers.clone(),
            mode,
            guard,
            org: base.org.clone(),
            setup: merge.setup,
            // One command that may read any file is enough to need them all.
            setup_inputs: if merge.reads_all.is_empty() {
                merge.setup_inputs
            } else {
                Vec::new()
            },
            hosted: merge.hosted,
            hosted_pull_requests: base.hosted_pull_requests,
            clean: base.clean,
            pass_env: base.pass_env.clone(),
            shared: base.shared.clone(),
            disabled: disabled_by(&off),
            mode_set: Some(mode),
            guard_set: Some(guard),
            required_set,
            on_no_resources: merge
                .on_no_resources
                .map_or(base.on_no_resources, |(what, _)| what),
        },
        stage: merge.stage.as_ref().map_or(Stage::default(), |s| s.0),
        stage_set: merge.stage.map(|(stage, _)| stage),
        protected: merge.protected,
        from_policy,
        origins,
        off,
        job_owners: merge.job_owners,
        quarantine: set
            .quarantine
            .iter()
            .filter(|q| q.repo == full_name)
            .cloned()
            .collect(),
        model_proxy: set.org.model_proxy.clone(),
        notes,
        no_effect,
    })
}

/// `config` without the checks that it turns off itself, and those checks. For a `.preci.yml` that is
/// used without a policy.
pub fn switch_off(config: &Config) -> (Config, BTreeMap<String, Off>) {
    if config.disabled.is_empty() {
        return (config.clone(), BTreeMap::new());
    }
    let mut merge = Merge::default();
    merge.apply(REPO_CONFIG, &layer_of(config));
    let (checks, off) = merge.take_off();
    let config = Config {
        checks,
        ..config.clone()
    };
    (config, off)
}

/// Split `all` into the checks that run and those that `off` names. A check that waits for one that
/// is off runs without it.
pub fn split_off(
    all: IndexMap<String, CheckDef>,
    mut off: BTreeMap<String, Off>,
) -> (IndexMap<String, CheckDef>, BTreeMap<String, Off>) {
    let mut on = IndexMap::new();
    for (name, mut def) in all {
        if let Some(off) = off.get_mut(&name) {
            off.def = Some(def);
        } else {
            def.depends_on.retain(|dep| !off.contains_key(dep));
            on.insert(name, def);
        }
    }
    for off in off.values_mut() {
        let Some(this) = &off.def else { continue };
        let same = |def: &CheckDef| def.run.join(" ") == this.run.join(" ") && def.cwd == this.cwd;
        off.again = on
            .iter()
            .filter(|(_, def)| same(def))
            .map(|(name, _)| name.clone())
            .collect();
    }
    (on, off)
}

fn disabled_by(off: &BTreeMap<String, Off>) -> Vec<Disabled> {
    off.iter()
        .map(|(check, off)| Disabled {
            check: check.clone(),
            reason: off.reason.clone(),
        })
        .collect()
}

/// One line for each check that runs what another one, which is off, would run.
pub fn same_commands(off: &BTreeMap<String, Off>) -> Vec<String> {
    let mut notes = Vec::new();
    for (name, off) in off {
        for again in &off.again {
            notes.push(format!(
                "check `{again}` runs the same command as `{name}`, which {} turned off ({}). If that command should stay off, add `{again}` to `disabled` as well, then run `preci propose`.",
                off.file, off.reason
            ));
        }
    }
    notes
}

/// Check the names in a `.preci.yml` that is used without a policy.
///
/// With an `org` block or `shared`, `parse_config` accepts names that the file doesn't define, because the
/// policy may. [`effective`] checks them after the merge. Call this when there is no merge.
pub fn check_names(base: &Config) -> Result<(), PolicyError> {
    let mut merge = Merge::default();
    merge.apply(REPO_CONFIG, &layer_of(base));
    merge.finish_names()
}

fn layer_of(config: &Config) -> PolicyLayer {
    let checks = config.checks.iter().map(|(name, def)| {
        let check = PolicyCheck {
            def: def.clone(),
            required_set: config.required_set.contains(name),
            overridable: BTreeSet::new(),
        };
        (name.clone(), check)
    });
    PolicyLayer {
        stage: None,
        mode: config.mode_set,
        guard: config.guard_set,
        // `push` is the default, so a file that has it has no opinion.
        on_no_resources: (!config.on_no_resources.is_push()).then_some(config.on_no_resources),
        checks: checks.collect(),
        setup: config.setup.clone(),
        setup_inputs: Vec::new(),
        hosted: config.hosted.clone(),
        protected: Vec::new(),
        disabled: config.disabled.clone(),
    }
}

// ---- merge ------------------------------------------------------------------

/// The layers applied so far. Every value is kept with the file that set it.
#[derive(Default)]
struct Merge<'a> {
    /// Whose allow-list holds for what `.preci.yml` changes in a policy check, and whose model
    /// prices hold everywhere.
    org: Option<&'a OrgPolicy>,
    stage: Option<(Stage, String)>,
    mode: Option<(Mode, String)>,
    guard: Option<(GuardMode, String)>,
    on_no_resources: Option<(OnNoResources, String)>,
    /// Those that are off, too.
    checks: IndexMap<String, MergedCheck>,
    /// By the name of a check, whether or not there is one yet.
    off: BTreeMap<String, Off>,
    setup: Vec<Vec<String>>,
    setup_inputs: Vec<String>,
    /// The files that added a `setup` command and that no `setup_inputs` speaks for.
    reads_all: Vec<String>,
    hosted: Vec<HostedJob>,
    protected: Vec<String>,
    /// By job id. See [`Effective::job_owners`].
    job_owners: BTreeMap<String, String>,
    refusals: Vec<Refusal>,
    conflicts: Vec<Conflict>,
    /// Names that weren't defined when the file using them was applied, and loops.
    broken: Vec<String>,
    looped: bool,
}

struct MergedCheck {
    check: PolicyCheck,
    /// The file that added the check.
    file: String,
    /// The files that changed one of its fields later.
    changed_by: BTreeMap<&'static str, String>,
}

/// A setting in `file` that would loosen what `upper` says.
struct Refusal {
    file: String,
    /// The check it is about, if it is about one.
    check: Option<String>,
    what: String,
    upper: String,
}

/// Two teams that give one field different values.
struct Conflict {
    first: String,
    second: String,
    check: String,
    field: &'static str,
}

impl Refusal {
    fn note(&self) -> String {
        format!(
            "{}: {}, so it isn't used. To change that for everyone, edit {} in the policy repo, then run `preci propose`.",
            self.file, self.what, self.upper
        )
    }

    fn problem(&self) -> String {
        format!(
            "{}: {}. Remove that line, or change {} first, then run `preci policy check`.",
            self.file, self.what, self.upper
        )
    }
}

/// `host` without `where: host`.
fn idle_host(name: &str, file: &str) -> String {
    format!(
        "{file}: check `{name}` has a `host` block but not `where: host`, so the block does nothing. Add `where: host` or remove the block."
    )
}

impl<'a> Merge<'a> {
    fn of(org: &'a OrgPolicy) -> Self {
        Merge {
            org: Some(org),
            ..Merge::default()
        }
    }

    /// The checks whose `host` block does nothing, each with the file that wrote the block.
    fn idle_hosts(&self) -> impl Iterator<Item = (&str, &str)> {
        self.checks
            .iter()
            .filter(|(_, c)| c.check.def.host.is_some() && c.check.def.r#where != Where::Host)
            .map(|(name, c)| {
                (
                    name.as_str(),
                    c.changed_by.get("host").unwrap_or(&c.file).as_str(),
                )
            })
    }

    fn apply(&mut self, file: &str, layer: &PolicyLayer) {
        // Without `guard`, a layer that sets `mode` still says how strict the guard is. That can
        // raise the guard, but it isn't worth a complaint when the guard is already stricter.
        let implied = layer.mode.map(GuardMode::following);
        let loosened = [
            raise(&mut self.stage, layer.stage, file, |s| *s as u8)
                .map(|upper| ("stage", word(&layer.stage), upper)),
            raise(&mut self.mode, layer.mode, file, mode_rank)
                .map(|upper| ("mode", word(&layer.mode), upper)),
            raise(&mut self.guard, layer.guard.or(implied), file, guard_rank)
                .filter(|_| layer.guard.is_some())
                .map(|upper| ("guard", word(&layer.guard), upper)),
            raise(
                &mut self.on_no_resources,
                layer.on_no_resources,
                file,
                |o| *o as u8,
            )
            .map(|upper| ("on_no_resources", word(&layer.on_no_resources), upper)),
        ];
        for (field, value, (upper_value, upper)) in loosened.into_iter().flatten() {
            self.refusals.push(Refusal {
                file: file.to_string(),
                check: None,
                what: format!(
                    "`{field}: {value}` is less strict than `{field}: {upper_value}` in {upper}"
                ),
                upper,
            });
        }

        self.turn_off(file, &layer.disabled);
        for job in &layer.hosted {
            let owner = self.job_owners.entry(job.id.clone());
            owner.or_insert_with(|| file.to_string());
        }
        for (name, check) in &layer.checks {
            let mut check = self.without_foreign_claims(name, check, file);
            self.use_org_prices(name, &mut check, file);
            if file == REPO_CONFIG {
                self.keep_to_allow_list(name, &mut check);
            }
            match self.checks.get_mut(name) {
                Some(upper) => {
                    upper.change(name, &check, file, &mut self.refusals, &mut self.conflicts);
                }
                None => {
                    let added = MergedCheck {
                        check,
                        file: file.to_string(),
                        changed_by: BTreeMap::new(),
                    };
                    self.checks.insert(name.clone(), added);
                }
            }
        }
        if !layer.setup_inputs.is_empty() {
            // It speaks for its own commands and those of the files above it. Another team's file
            // is not above it.
            let is_team = |file: &str| file.starts_with("teams/");
            self.reads_all.retain(|f| is_team(f) && is_team(file));
        } else if layer.setup.iter().any(|run| !self.setup.contains(run)) {
            self.reads_all.push(file.to_string());
        }
        append(&mut self.setup_inputs, &layer.setup_inputs);
        append(&mut self.setup, &layer.setup);
        append(&mut self.hosted, &layer.hosted);
        append(&mut self.protected, &layer.protected);
        self.find_broken(file, layer);
        for name in layer.checks.keys() {
            for job in &self.checks[name].check.def.replaces {
                let owner = self.job_owners.entry(job.clone());
                owner.or_insert_with(|| file.to_string());
            }
        }
    }

    /// Only a file at the same height as the one that defines a check, or above it, turns it off.
    fn turn_off(&mut self, file: &str, disabled: &[Disabled]) {
        for Disabled { check, reason } in disabled {
            // The highest file that says so is the one to name.
            if self.off.contains_key(check) {
                continue;
            }
            let upper = self.checks.get(check).map(|c| c.file.clone());
            if let Some(upper) = upper.filter(|upper| !(is_team(upper) && is_team(file))) {
                self.refusals.push(Refusal {
                    file: file.to_string(),
                    check: Some(check.clone()),
                    what: format!(
                        "`disabled` names the check `{check}`, which only {upper} can turn off"
                    ),
                    upper,
                });
                continue;
            }
            let off = Off {
                file: file.to_string(),
                reason: reason.clone(),
                def: None,
                again: Vec::new(),
            };
            self.off.insert(check.clone(), off);
        }
    }

    fn origins(&self) -> BTreeMap<String, String> {
        let files = self.checks.iter();
        files.map(|(n, c)| (n.clone(), c.file.clone())).collect()
    }

    /// Take out the checks: those that run, and those that are off.
    fn take_off(&mut self) -> (IndexMap<String, CheckDef>, BTreeMap<String, Off>) {
        let all = std::mem::take(&mut self.checks);
        let all = all.into_iter().map(|(name, c)| (name, c.check.def));
        split_off(all.collect(), std::mem::take(&mut self.off))
    }

    /// `check` without the hosted jobs that belong to a file above `file`. If a lower file could
    /// claim those, a check that always passes would keep a job the org relies on from running.
    fn without_foreign_claims(
        &mut self,
        name: &str,
        check: &PolicyCheck,
        file: &str,
    ) -> PolicyCheck {
        let mut check = check.clone();
        let upper = self.checks.get(name).map(|c| &c.check.def.replaces);
        check.def.replaces.retain(|job| {
            let Some(owner) = self.job_owners.get(job).filter(|owner| *owner != file) else {
                return true;
            };
            // Repeating a claim that the check already has is fine.
            if upper.is_some_and(|jobs| jobs.contains(job)) {
                return true;
            }
            self.refusals.push(Refusal {
                file: file.to_string(),
                check: Some(name.to_string()),
                what: format!(
                    "check `{name}` claims to replace the hosted job `{job}`, which belongs to {owner}"
                ),
                upper: owner.clone(),
            });
            false
        });
        check
    }

    /// A price that is too low makes a budget in dollars last longer, so the org's own prices win.
    fn use_org_prices(&mut self, name: &str, check: &mut PolicyCheck, file: &str) {
        let proxy = self.org.and_then(|org| org.model_proxy.as_ref());
        let (Some(proxy), Some(eval)) = (proxy, &mut check.def.eval) else {
            return;
        };
        for (model, price) in &mut eval.prices {
            let Some(org) = proxy.prices.get(model).filter(|org| *org != price) else {
                continue;
            };
            *price = *org;
            self.refusals.push(Refusal {
                file: file.to_string(),
                check: Some(name.to_string()),
                what: format!(
                    "check `{name}` gives `{model}` another price in `eval.prices` than `model_proxy.prices` in {ORG_FILE} does"
                ),
                upper: ORG_FILE.to_string(),
            });
        }
    }

    /// Take back what `.preci.yml` changes in a policy check when a policy file couldn't say it
    /// either. Fields that aren't open are left for [`MergedCheck::change`] to refuse.
    fn keep_to_allow_list(&mut self, name: &str, check: &mut PolicyCheck) {
        let (Some(org), Some(upper)) = (self.org, self.checks.get(name)) else {
            return;
        };
        let (old, new) = (&upper.check.def, &mut check.def);
        let open = |field: &str| upper.check.overridable.contains(field);
        let mut refused = Vec::new();

        let changed = new.run != old.run || (new.shell && !old.shell);
        let may_change =
            (new.run == old.run || open("run")) && (new.shell == old.shell || open("shell"));
        if changed && may_change && !org.allows(&new.run, new.shell) {
            refused.push(format!(
                "check `{name}` changes its command to `{}`, which no `allow` entry in {ORG_FILE} covers",
                new.run.join(" ")
            ));
            new.run.clone_from(&old.run);
            new.shell = old.shell;
        }
        if let Some(fix) = new
            .fix
            .as_ref()
            .filter(|_| open("fix") && new.fix != old.fix)
            && !org.allows(fix, new.shell)
        {
            refused.push(format!(
                "check `{name}` changes its `fix` to `{}`, which no `allow` entry in {ORG_FILE} covers",
                fix.join(" ")
            ));
            new.fix.clone_from(&old.fix);
        }
        if open("env")
            && new.env != old.env
            && let Some((what, _)) = org.env_problem(name, new)
        {
            refused.push(what);
            new.env.clone_from(&old.env);
        }
        if open("cwd")
            && new.cwd != old.cwd
            && let Some((what, _)) = cwd_problem(name, new)
        {
            refused.push(what);
            new.cwd.clone_from(&old.cwd);
        }
        if open("eval")
            && new.eval != old.eval
            && let Some((what, _)) = output_problem(name, new)
        {
            refused.push(what);
            new.eval.clone_from(&old.eval);
            new.kind = old.kind;
        }
        self.refusals
            .extend(refused.into_iter().map(|what| Refusal {
                file: REPO_CONFIG.to_string(),
                check: Some(name.to_string()),
                what,
                upper: ORG_FILE.to_string(),
            }));
    }

    /// Note the names in `layer` that neither it nor a file above it defines, and the first loop.
    fn find_broken(&mut self, file: &str, layer: &PolicyLayer) {
        let is_repo = file == REPO_CONFIG;
        let command = if is_repo {
            "preci doctor"
        } else {
            "preci policy check"
        };
        for (name, check) in &layer.checks {
            for dep in &check.def.depends_on {
                if !self.checks.contains_key(dep) && !self.off.contains_key(dep) {
                    self.broken.push(format!(
                        "{file}: check `{name}` depends on `{dep}`, which neither this file nor the policy above it defines. Add `{dep}` or remove the dependency, then run `{command}`."
                    ));
                }
            }
            // A policy file may name a job that only some repos list.
            for job in check.def.replaces.iter().filter(|_| is_repo) {
                if !self.job_owners.contains_key(job) && !crate::config::names_a_step(job) {
                    self.broken.push(format!(
                        "{file}: check `{name}` replaces `{job}`, which neither this file nor the policy above it lists under `hosted`. Add the job there or remove it from `replaces`, then run `{command}`."
                    ));
                }
            }
        }
        if !self.looped
            && let Some(cycle) = find_cycle(&self.depends_on())
        {
            let names = cycle.join("`, `");
            self.broken.push(format!(
                    "{file}: the checks `{names}` wait for each other, so none of them can start. Remove one `depends_on`, then run `{command}`."
                ));
            self.looped = true;
        }
    }

    fn finish_names(&mut self) -> Result<(), PolicyError> {
        if self.broken.is_empty() {
            return Ok(());
        }
        Err(PolicyError {
            problems: std::mem::take(&mut self.broken),
        })
    }

    fn depends_on(&self) -> BTreeMap<String, Vec<String>> {
        self.checks
            .iter()
            .map(|(name, c)| (name.clone(), c.check.def.depends_on.clone()))
            .collect()
    }
}

/// Take `new` if it is stricter. If it is looser, return the value that stays and its file.
fn raise<T: Copy + PartialEq + Serialize>(
    slot: &mut Option<(T, String)>,
    new: Option<T>,
    file: &str,
    rank: impl Fn(&T) -> u8,
) -> Option<(String, String)> {
    let new = new?;
    match slot {
        Some((old, upper)) if rank(&new) < rank(old) => {
            return Some((word(&Some(*old)), upper.clone()));
        }
        Some((old, _)) if *old == new => {}
        _ => *slot = Some((new, file.to_string())),
    }
    None
}

fn mode_rank(mode: &Mode) -> u8 {
    match mode {
        Mode::Async => 0,
        Mode::Warn => 1,
        Mode::Block => 2,
    }
}

fn guard_rank(guard: &GuardMode) -> u8 {
    match guard {
        GuardMode::Warn => 0,
        GuardMode::Block => 1,
    }
}

/// How a setting is written in YAML.
fn word<T: Serialize>(value: &Option<T>) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        _ => String::new(),
    }
}

fn append<T: Clone + PartialEq>(list: &mut Vec<T>, more: &[T]) {
    for item in more {
        if !list.contains(item) {
            list.push(item.clone());
        }
    }
}

macro_rules! check_fields {
    ($($field:ident $name:literal,)*) => {
        /// The fields of a check that `overridable` can name.
        const FIELDS: &[&str] = &[$($name),*];
        // A field of `CheckDef` that is missing below stops this from compiling.
        const _: fn(&CheckDef) = |CheckDef { $($field: _),* }| ();
    };
}

check_fields! {
    run "run",
    shell "shell",
    cwd "cwd",
    env "env",
    timeout "timeout",
    depends_on "depends_on",
    paths "paths",
    report "report",
    parser "parser",
    rerun_failed "rerun_failed",
    required "required",
    r#where "where",
    os "os",
    kind "kind",
    replaces "replaces",
    eval "eval",
    host "host",
    when "when",
    fix "fix",
    memory "memory",
}

impl MergedCheck {
    /// Apply what a lower layer says about a check that exists.
    ///
    /// A layer repeats the check to change part of it, so a field at its default counts as left
    /// out: it changes nothing and isn't reported. `required` counts whenever it is written.
    fn change(
        &mut self,
        name: &str,
        lower: &PolicyCheck,
        file: &str,
        refusals: &mut Vec<Refusal>,
        conflicts: &mut Vec<Conflict>,
    ) {
        let new = &lower.def;
        // For a new field, decide below what a lower layer may do with it. Then add it here.
        let CheckDef {
            run: _,
            shell: _,
            cwd: _,
            env: _,
            timeout: _,
            depends_on: _,
            paths: _,
            report: _,
            parser: _,
            rerun_failed: _,
            required: _,
            r#where: _,
            os: _,
            kind: _,
            replaces: _,
            eval: _,
            host: _,
            when: _,
            fix: _,
            memory: _,
        } = new;
        // `change` says more than the field's name does.
        let mut refuse = |upper: &str, field: &str, change: Option<&str>| {
            refusals.push(Refusal {
                file: file.to_string(),
                check: Some(name.to_string()),
                what: match change {
                    None => format!(
                        "check `{name}` changes `{field}`, which {upper} doesn't list under `overridable`"
                    ),
                    Some(change) => format!(
                        "check `{name}` changes {change}, and {upper} doesn't list `{field}` under `overridable`"
                    ),
                },
                upper: upper.to_string(),
            });
        };
        let mut set = |changed_by: &mut BTreeMap<&'static str, String>, field: &'static str| {
            let before = changed_by.insert(field, file.to_string());
            if let Some(first) = before.filter(|f| is_team(f) && is_team(file)) {
                conflicts.push(Conflict {
                    first,
                    second: file.to_string(),
                    check: name.to_string(),
                    field,
                });
            }
        };
        let old = &mut self.check.def;
        let open = &self.check.overridable;

        // `run` and `shell` only mean something together, so they change together or not at all.
        let run = (new.run != old.run).then_some("run");
        let shell = (new.shell != old.shell && (new.shell || run.is_some())).then_some("shell");
        let command: Vec<&'static str> = run.into_iter().chain(shell).collect();
        if let Some(field) = command.iter().find(|field| !open.contains(**field)) {
            refuse(&self.file, field, None);
        } else if !command.is_empty() {
            old.run.clone_from(&new.run);
            old.shell = new.shell;
            for field in command {
                set(&mut self.changed_by, field);
            }
        }

        macro_rules! change {
            ($($field:ident $name:literal $default:expr;)*) => {$(
                if new.$field != $default && new.$field != old.$field {
                    if open.contains($name) {
                        old.$field.clone_from(&new.$field);
                        set(&mut self.changed_by, $name);
                    } else {
                        refuse(&self.file, $name, None);
                    }
                }
            )*};
        }
        change! {
            cwd "cwd" None;
            env "env" BTreeMap::new();
            timeout "timeout" None;
            depends_on "depends_on" [""; 0];
            paths "paths" [""; 0];
            report "report" None;
            parser "parser" None;
            r#where "where" Where::Local;
            os "os" [];
            replaces "replaces" [""; 0];
            host "host" None;
            when "when" None;
            fix "fix" None;
            memory "memory" None;
        }

        // An `eval` block belongs to `kind: eval`, so a change to or from that kind needs both.
        if new.kind != CheckKind::Other && new.kind != old.kind {
            let with_eval = [new.kind, old.kind].contains(&CheckKind::Eval);
            let fields: &[&'static str] = if with_eval {
                &["kind", "eval"]
            } else {
                &["kind"]
            };
            if let Some(field) = fields.iter().find(|field| !open.contains(**field)) {
                refuse(&self.file, field, None);
            } else {
                old.kind = new.kind;
                old.eval.clone_from(&new.eval);
                for field in fields {
                    set(&mut self.changed_by, field);
                }
            }
        }

        if let (Some(old), Some(new)) = (&mut old.eval, &new.eval)
            && *old != *new
        {
            if open.contains("eval") {
                old.clone_from(new);
                set(&mut self.changed_by, "eval");
            } else {
                let before = old.clone();
                for change in tighten_eval(old, new) {
                    refuse(&self.file, "eval", Some(&change));
                }
                if *old != before {
                    self.changed_by.insert("eval", file.to_string());
                }
            }
        }

        // These two have a stricter direction, which is always allowed.
        if lower.required_set && new.required != old.required {
            if new.required || open.contains("required") {
                old.required = new.required;
                self.changed_by.insert("required", file.to_string());
            } else {
                refuse(&self.file, "required", None);
            }
        }
        if new.rerun_failed != old.rerun_failed {
            let default = u32::from(new.kind == CheckKind::Test);
            if new.rerun_failed < old.rerun_failed || open.contains("rerun_failed") {
                old.rerun_failed = new.rerun_failed;
                self.changed_by.insert("rerun_failed", file.to_string());
            } else if new.rerun_failed != default {
                refuse(&self.file, "rerun_failed", None);
            }
        }

        if !lower.overridable.is_empty() {
            if lower.overridable.is_subset(open) {
                self.check.overridable.clone_from(&lower.overridable);
            } else {
                let upper = &self.file;
                refusals.push(Refusal {
                    file: file.to_string(),
                    check: Some(name.to_string()),
                    what: format!(
                        "check `{name}` lists more fields under `overridable` than {upper} does"
                    ),
                    upper: upper.clone(),
                });
            }
        }
    }
}

/// Take over what `new` makes stricter: a lower budget and `on_inconclusive: fail`. Returns the
/// other changes, which stay out.
fn tighten_eval(old: &mut EvalSpec, new: &EvalSpec) -> Vec<String> {
    let EvalSpec {
        tool,
        output,
        trials,
        confidence,
        max_drop,
        min_score,
        on_inconclusive,
        budget: Budget { tokens, micro_usd },
        prices,
    } = new;
    let mut refused = Vec::new();
    let mut differs = |field: &str, was: String, is: String| {
        if was != is {
            refused.push(format!("`eval.{field}` from {was} to {is}"));
        }
    };
    // The file may not have written these itself.
    let or_default = |value: String| format!("{value} (its value when left out, too)");
    let number = |value: u8, default: u8| match value {
        v if v == default => or_default(v.to_string()),
        v => v.to_string(),
    };
    let optional = |value: Option<String>| value.unwrap_or_else(|| "none".to_string());

    differs("tool", word(&Some(old.tool)), word(&Some(*tool)));
    if let Some(output) = output {
        let was = old.output.as_ref().map(|path| path.display().to_string());
        differs("output", optional(was), output.display().to_string());
    }
    for (field, was, is, default) in [
        ("trials", old.trials, *trials, 3),
        ("confidence", old.confidence, *confidence, 95),
        ("max_drop", old.max_drop, *max_drop, 5),
    ] {
        if was != is {
            differs(field, was.to_string(), number(is, default));
        }
    }
    if let Some(score) = min_score {
        let was = old.min_score.map(|score| score.to_string());
        differs("min_score", optional(was), score.to_string());
    }
    match (old.on_inconclusive, *on_inconclusive) {
        (OnInconclusive::Fail, OnInconclusive::Warn) => {
            differs("on_inconclusive", "fail".into(), or_default("warn".into()));
        }
        (_, new) => old.on_inconclusive = new,
    }
    // Without prices there is no budget in dollars yet, so nothing depends on them.
    if old.prices.is_empty() {
        old.prices.clone_from(prices);
    } else if !prices.is_empty() && old.prices != *prices {
        refused.push("`eval.prices`".to_string());
    }
    let caps = [
        ("tokens", &mut old.budget.tokens, *tokens, 1),
        ("usd", &mut old.budget.micro_usd, *micro_usd, 1_000_000),
    ];
    for (field, old, new, unit) in caps {
        match (*old, new) {
            (Some(was), Some(is)) if is > was => refused.push(format!(
                "`eval.budget.{field}` from {} to {}",
                was as f64 / f64::from(unit),
                is as f64 / f64::from(unit)
            )),
            (_, Some(is)) => *old = Some(is),
            (_, None) => {}
        }
    }
    refused
}

fn team_file(name: &str) -> String {
    format!("teams/{name}.yml")
}

fn repo_file(name: &str) -> String {
    format!("repos/{name}.yml")
}

/// The repo of `repos/<name>.yml` or `repos/<host>/<owner path>/<name>.yml`, given what is between
/// `repos/` and `.yml`. On another host the owner can differ from the org's name, so it is written
/// out. A repo of the org on github.com has only the short form, so there is one place for its file.
fn repo_of_file(file: &str, owner: &str) -> Option<RepoName> {
    match file.split_once('/') {
        None => RepoName::parse(&format!("{owner}/{file}")),
        // Two parts would be read as an owner on github.com.
        Some(_) => RepoName::parse(file).filter(|repo| repo.host() != "github.com"),
    }
}

fn is_team(file: &str) -> bool {
    file.starts_with("teams/")
}

// ---- checking a whole set ---------------------------------------------------

impl PolicySet {
    /// The policy files that apply to `repo`, written `host/owner/name`, strongest first.
    fn layers_for(&self, repo: &str) -> Vec<(String, &PolicyLayer)> {
        let mut layers = vec![(ORG_FILE.to_string(), &self.org.layer)];
        for (name, team) in &self.teams {
            if team.repos.iter().any(|listed| listed == repo) {
                layers.push((team_file(name), &team.layer));
            }
        }
        for (name, layer) in &self.repos {
            if self.repo_of(name) == repo {
                layers.push((repo_file(name), layer));
            }
        }
        layers
    }

    /// The full name of the repo that a file under `repos/` is for.
    fn repo_of(&self, file: &str) -> String {
        repo_of_file(file, &self.org.name).map_or_else(String::new, |repo| repo.to_string())
    }

    /// Which repos each file is for, as `host/owner/name`. `org.yml` is for all and isn't listed.
    pub fn names(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (name, team) in &self.teams {
            names.insert(team_file(name), team.repos.iter().cloned().collect());
        }
        for name in self.repos.keys() {
            names.insert(repo_file(name), BTreeSet::from([self.repo_of(name)]));
        }
        for entry in &self.quarantine {
            let listed = names.entry(QUARANTINE_FILE.to_string()).or_default();
            listed.insert(entry.repo.clone());
        }
        names
    }

    /// One line for each file that names a repo with the path of `repo` on another host, when the
    /// files of its kind don't name `repo` itself. Nobody else would say that it doesn't apply.
    fn other_hosts(&self, repo: &RepoName) -> Vec<String> {
        let full_name = repo.to_string();
        let names = self.names();
        let is_layer = |file: &str| file != QUARANTINE_FILE;
        let named = |layers: bool| {
            let mut kind = names.iter().filter(|(file, _)| is_layer(file) == layers);
            kind.any(|(_, repos)| repos.contains(&full_name))
        };
        let (layered, excused) = (named(true), named(false));
        let mut notes = Vec::new();
        for (file, repos) in &names {
            let covered = if is_layer(file) { layered } else { excused };
            let same_path = |other: &&String| {
                let path = other.split_once('/').map(|(_, path)| path);
                path == Some(repo.slug())
            };
            if let Some(other) = repos.iter().find(same_path).filter(|_| !covered) {
                notes.push(format!(
                    "{file} in the org policy is for {other}, and this repo is {full_name}, so the file doesn't apply here. If it should, name this repo with its host in the policy repo, then run `preci propose`."
                ));
            }
        }
        notes
    }

    /// Everything that keeps this policy from being released, one message each. Every message
    /// names its file.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut add = |problem: String| {
            if !problems.contains(&problem) {
                problems.push(problem);
            }
        };

        self.not_allowed(&mut add);
        self.bad_globs(&mut add);

        for repo in &self.named_repos() {
            let mut merge = Merge::of(&self.org);
            for (file, layer) in self.layers_for(repo) {
                merge.apply(&file, layer);
            }
            for problem in std::mem::take(&mut merge.broken) {
                add(problem);
            }
            for refusal in &merge.refusals {
                add(refusal.problem());
            }
            for c in &merge.conflicts {
                add(format!(
                    "{} and {} both change `{}` of check `{}` for {repo}, to different values. Keep one of them, or set it in the repo's own file, then run `preci policy check`.",
                    c.first, c.second, c.field, c.check
                ));
            }
        }
        problems
    }

    /// [`problems`](Self::problems), and what is wrong with the quarantine at `now`, in Unix
    /// seconds. An entry that has ended is no problem: an old file must not block a release.
    pub fn problems_at(&self, now: i64) -> Vec<String> {
        let mut problems = self.problems();
        let current: Vec<&Quarantined> = self
            .quarantine
            .iter()
            .filter(|q| q.days_left(now).is_none_or(|days| days >= 0))
            .collect();
        for (i, entry) in current.iter().enumerate() {
            let Quarantined {
                repo,
                check,
                test,
                until,
                reason: _,
            } = entry;
            let mut add = |what: String| {
                problems.push(format!(
                    "{QUARANTINE_FILE}: {what}, then run `preci policy check`."
                ));
            };
            let days = entry.days_left(now).unwrap_or(i64::MAX);
            if days > MAX_QUARANTINE_DAYS {
                add(format!(
                    "`{test}` has `until: {until}`, which is {days} days away, and {MAX_QUARANTINE_DAYS} is the most. Choose an earlier day"
                ));
            }
            let known = |(_, layer): &(String, &PolicyLayer)| layer.checks.contains_key(check);
            if !self.layers_for(repo).iter().any(known) {
                add(format!(
                    "`{test}` is listed for the check `{check}` of {repo}, but no policy file gives that repo such a check. Correct the name, or add the check to the policy if only the repo's own {REPO_CONFIG} has it"
                ));
            }
            if current[..i].iter().any(|earlier| earlier.is_for(entry)) {
                add(format!(
                    "`{test}` is listed twice for the check `{check}` of {repo}. Keep one entry"
                ));
            }
        }
        problems
    }

    /// The `when` conditions that `error` finds a mistake in, one message each. `preci-core` can't
    /// read conditions itself.
    pub fn bad_conditions(&self, error: impl Fn(&str) -> Option<String>) -> Vec<String> {
        let mut problems = Vec::new();
        for (file, layer) in self.files() {
            for (name, check) in &layer.checks {
                if let Some(why) = check.def.when.as_deref().and_then(&error) {
                    problems.push(format!(
                        "{file}: the `when` of check `{name}` {why}. Fix it, then run `preci policy check`."
                    ));
                }
            }
        }
        problems
    }

    /// What doesn't keep the policy from being released, but deserves a look. One message each.
    pub fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        for repo in self.named_repos() {
            let mut merge = Merge::of(&self.org);
            for (file, layer) in self.layers_for(&repo) {
                merge.apply(&file, layer);
            }
            let listed: BTreeSet<&str> = merge.hosted.iter().map(|job| job.id.as_str()).collect();
            for (job, file) in &merge.job_owners {
                let note = format!(
                    "{file}: a check replaces `{job}`, but no policy file lists that job under `hosted`. Each repo's {REPO_CONFIG} then says which system the job needs, and a wrong one there can keep it from running. To settle it for every repo, list the job under `hosted` in {file}."
                );
                if !listed.contains(job.as_str()) && !notes.contains(&note) {
                    notes.push(note);
                }
            }
            for (name, file) in merge.idle_hosts() {
                let note = idle_host(name, file);
                if !notes.contains(&note) {
                    notes.push(note);
                }
            }
        }
        notes
    }

    /// Every repo that a policy file names, and the empty name. That matches no repo, which leaves
    /// `org.yml` by itself.
    fn named_repos(&self) -> BTreeSet<String> {
        let mut repos: BTreeSet<String> = self.repos.keys().map(|r| self.repo_of(r)).collect();
        repos.extend(self.teams.values().flat_map(|t| t.repos.iter().cloned()));
        repos.insert(String::new());
        repos
    }

    /// Every policy file with what it says.
    fn files(&self) -> impl Iterator<Item = (String, &PolicyLayer)> {
        let teams = self.teams.iter().map(|(n, t)| (team_file(n), &t.layer));
        let repos = self.repos.iter().map(|(n, l)| (repo_file(n), l));
        let org = (ORG_FILE.to_string(), &self.org.layer);
        std::iter::once(org).chain(teams).chain(repos)
    }

    fn bad_globs(&self, add: &mut impl FnMut(String)) {
        for (file, layer) in self.files() {
            let protected = layer.protected.iter().map(|pattern| {
                // `glob#section` protects one section of a TOML file.
                let glob = pattern.split_once('#').map_or(pattern.as_str(), |(g, _)| g);
                ("`protected`".to_string(), pattern, glob)
            });
            let paths = layer.checks.iter().flat_map(|(name, check)| {
                let what = format!("`paths` of check `{name}`");
                let paths = check.def.paths.iter();
                paths.map(move |path| (what.clone(), path, path.as_str()))
            });
            let inputs = layer.setup_inputs.iter();
            let inputs = inputs.map(|glob| ("`setup_inputs`".to_string(), glob, glob.as_str()));
            for (what, pattern, glob) in protected.chain(paths).chain(inputs) {
                let read = Glob::new(glob).and_then(|g| GlobSetBuilder::new().add(g).build());
                if let Err(e) = read {
                    add(format!(
                        "{file}: {what} has `{pattern}`, which is not a valid glob ({}), so it would match nothing. Fix it, then run `preci policy check`.",
                        e.kind()
                    ));
                }
            }
        }
    }

    fn not_allowed(&self, add: &mut impl FnMut(String)) {
        for (file, layer) in self.files() {
            let setup = layer
                .setup
                .iter()
                .map(|run| ("`setup`".to_string(), run, false));
            let checks = layer
                .checks
                .iter()
                .map(|(name, c)| (format!("check `{name}`"), &c.def.run, c.def.shell));
            let fixes = layer.checks.iter().filter_map(|(name, c)| {
                let fix = c.def.fix.as_ref()?;
                Some((format!("the `fix` of check `{name}`"), fix, c.def.shell))
            });
            for (what, run, shell) in setup.chain(checks).chain(fixes) {
                if !self.org.allows(run, shell) {
                    add(format!(
                        "{file}: {what} runs `{}`, which no `allow` entry in {ORG_FILE} covers. Add an entry there or change the command, then run `preci policy check`.",
                        run.join(" ")
                    ));
                }
            }
            for (name, check) in &layer.checks {
                let env = self.org.env_problem(name, &check.def);
                let paths = cwd_problem(name, &check.def)
                    .into_iter()
                    .chain(output_problem(name, &check.def));
                for (what, fix) in env.into_iter().chain(paths) {
                    add(format!(
                        "{file}: {what}. {fix}, then run `preci policy check`."
                    ));
                }
            }
        }
    }
}

impl OrgPolicy {
    /// Arguments are compared one by one, so `npm run` doesn't allow `npm run-evil`. Anything
    /// can follow the start of a shell command, so one of those has to match whole.
    fn allows(&self, run: &[String], shell: bool) -> bool {
        self.allow.iter().any(|entry| {
            if shell {
                run == entry
            } else {
                run.starts_with(entry)
            }
        })
    }

    /// What is wrong with the `env` of a check, and how to fix it. Variables such as `PATH` or
    /// `NODE_OPTIONS` can make an allowed command run something else. Names are compared exactly.
    /// Without `allow` no command is allowed, whatever it runs with.
    fn env_problem(&self, name: &str, def: &CheckDef) -> Option<(String, String)> {
        let unlisted = |var: &&str| !self.allow_env.iter().any(|allowed| allowed == var);
        let vars: Vec<&str> = def
            .env
            .keys()
            .map(String::as_str)
            .filter(unlisted)
            .collect();
        if vars.is_empty() || self.allow.is_empty() {
            return None;
        }
        let what = format!(
            "check `{name}` sets `{}` in `env`, which `allow_env` in {ORG_FILE} doesn't list, and a variable can change which program runs",
            vars.join("`, `")
        );
        let fix = format!(
            "Remove it, or add `allow_env: [{}]` to {ORG_FILE}, together with the names that are there already",
            vars.join(", ")
        );
        Some((what, fix))
    }
}

/// The same for `cwd`: the allow-list is about programs of the repo.
fn cwd_problem(name: &str, def: &CheckDef) -> Option<(String, String)> {
    let cwd = def.cwd.as_deref()?;
    leaves_repo(cwd).then(|| {
        let what = format!(
            "check `{name}` has `{}` as its `cwd`, which is not a folder inside the repo",
            cwd.display()
        );
        let fix = "Write a path from the top of the repo, such as `cwd: web`";
        (what, fix.to_string())
    })
}

/// The same for `eval.output`: a file from elsewhere could hold any scores.
fn output_problem(name: &str, def: &CheckDef) -> Option<(String, String)> {
    let output = def.eval.as_ref()?.output.as_deref()?;
    leaves_repo(output).then(|| {
        let what = format!(
            "check `{name}` has `{}` as its `eval.output`, which leaves the folder that the eval writes to",
            output.display()
        );
        let fix = "Write a relative path, such as `output: results.json`";
        (what, fix.to_string())
    })
}

/// Whether `path`, from the top of a repo, names a place that is not in it.
///
/// Read the same way on every system, because the server and the laptop have to agree: `/` and
/// `\` both separate folders, and `C:` is a drive.
pub fn leaves_repo(path: &Path) -> bool {
    let path = path.to_string_lossy();
    if path.starts_with(['/', '\\']) || path.chars().nth(1) == Some(':') {
        return true;
    }
    let mut depth = 0;
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." if depth == 0 => return true,
            ".." => depth -= 1,
            _ => depth += 1,
        }
    }
    false
}

/// Whether `path`, from the top of the policy repo, is a file that [`PolicySet::from_files`]
/// reads or refuses.
pub fn is_policy_file(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    !path.starts_with('.') && (path.ends_with(".yml") || path.ends_with(".yaml"))
}

// ---- reading files ----------------------------------------------------------

impl PolicySet {
    /// Read a policy repo's files, given as path and text. Files that aren't YAML, and those in
    /// dot folders such as `.github/`, are skipped. YAML anywhere else is an error, because a
    /// misplaced file would otherwise be dropped without anyone noticing.
    pub fn from_files(files: &BTreeMap<String, String>) -> Result<Self, PolicyError> {
        let mut errors = Vec::new();
        let org = match files.get(ORG_FILE) {
            Some(text) => read(ORG_FILE, text, RawOrg::resolve, &mut errors),
            None => {
                errors.push(format!(
                    "{ORG_FILE} is missing, and every policy needs one. Create it at the top of the policy repo, then run `preci policy check`."
                ));
                None
            }
        };
        // With no usable org.yml, the other files are still read, to list their errors too.
        let owner = org.as_ref().map_or("org", |o: &OrgPolicy| o.name.as_str());

        let mut teams = BTreeMap::new();
        let mut repos = BTreeMap::new();
        let mut quarantine = Vec::new();
        for (path, text) in files {
            if path == QUARANTINE_FILE {
                let resolve = |raw: RawQuarantineFile| raw.resolve(owner);
                quarantine = read(path, text, resolve, &mut errors).unwrap_or_default();
                continue;
            }
            if path == ORG_FILE || !is_policy_file(path) {
                continue;
            }
            let place = path
                .strip_suffix(".yml")
                .and_then(|p| p.split_once('/'))
                .filter(|(folder, name)| match *folder {
                    "repos" => repo_of_file(name, "org").is_some(),
                    _ => RepoName::parse(&format!("org/{name}")).is_some() && !name.contains('/'),
                });
            match place {
                Some(("teams", name)) => {
                    let resolve = |raw: RawTeam| raw.resolve(owner);
                    if let Some(team) = read(path, text, resolve, &mut errors) {
                        teams.insert(name.to_string(), team);
                    }
                }
                Some(("repos", name)) => {
                    let layer = read(path, text, RawLayer::resolve, &mut errors);
                    let before = repos.insert(name.to_ascii_lowercase(), layer.unwrap_or_default());
                    if before.is_some() {
                        errors.push(format!(
                            "{path}: another file differs from this one only in upper and lower case, and hosts such as GitHub treat both as one repo. Merge the two, then run `preci policy check`."
                        ));
                    }
                }
                _ => errors.push(format!(
                    "{path}: preci doesn't read this file. Policy goes in {ORG_FILE}, {QUARANTINE_FILE}, teams/<name>.yml and repos/<name>.yml, with `.yml` in lower case. For a repo on another host than github.com, it is repos/<host>/<owner>/<name>.yml. Move or rename it, then run `preci policy check`."
                )),
            }
        }
        match org {
            Some(org) if errors.is_empty() => Ok(Self {
                org,
                teams,
                repos,
                quarantine,
            }),
            _ => Err(PolicyError { problems: errors }),
        }
    }
}

/// Parse and resolve one file. An error goes to `errors`.
fn read<R: DeserializeOwned, T>(
    path: &str,
    text: &str,
    resolve: impl FnOnce(R) -> Result<T, ConfigError>,
    errors: &mut Vec<String>,
) -> Option<T> {
    // A file with only comments is `null` in YAML. It is a file that sets nothing.
    let empty = serde_norway::from_str::<Option<serde::de::IgnoredAny>>(text)
        .is_ok_and(|value| value.is_none());
    let raw: Result<R, _> = serde_norway::from_str(if empty { "{}" } else { text });
    let raw = match raw {
        Ok(raw) => raw,
        Err(e) => {
            let mut message = e.to_string();
            // Newer preci versions add fields, so this may be a good file and an old preci.
            message.push_str(if message.contains("unknown field `quarantine`") {
                ". Only quarantine.yml, at the top of the policy repo, can excuse a test. Move the entry there"
            } else if message.contains("unknown field `model_proxy`") {
                ". Only org.yml can set it, at its top level. Move it there"
            } else if message.contains("unknown field") {
                ". Fix the spelling. If the field is new, update preci"
            } else {
                ". Fix that"
            });
            errors.push(format!("{path}: {message}, then run `preci policy check`."));
            return None;
        }
    };
    resolve(raw)
        .map_err(|e| {
            let message = e.message;
            errors.push(format!(
                "{path}: {message}. Fix that, then run `preci policy check`."
            ));
        })
        .ok()
}

/// The JSON Schema of the policy files, as committed in `schemas/policy.schema.json`.
pub fn json_schema() -> serde_json::Value {
    let schema = schemars::schema_for!(PolicyFiles);
    serde_json::to_value(schema).expect("a JSON Schema always serializes")
}

/// The files of a preci policy repo, by path.
#[derive(JsonSchema)]
#[schemars(title = "preci policy files")]
#[allow(dead_code)] // Only its schema is used.
struct PolicyFiles {
    /// Applies to every repo of the org.
    #[schemars(rename = "org.yml")]
    org: RawOrg,
    /// Applies to the repos the team lists.
    #[schemars(rename = "teams/<name>.yml")]
    team: Option<RawTeam>,
    /// Applies to the org's repo with the file's name on github.com. For another host it is `repos/<host>/<owner>/<name>.yml`, such as `repos/gitlab.com/acme/app.yml`.
    #[schemars(rename = "repos/<name>.yml")]
    repo: Option<RawLayer>,
    /// Flaky tests that may fail for a while.
    #[schemars(rename = "quarantine.yml")]
    quarantine: Option<RawQuarantineFile>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawQuarantineFile {
    /// Tests that may fail without failing their check.
    #[serde(default)]
    quarantine: Vec<RawQuarantined>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawQuarantined {
    /// The one repo the test is in, as `name`, `owner/name` or `host/owner/name`. Without a host it is on github.com.
    repo: String,
    /// The check that runs the test.
    check: String,
    /// The test as the digest names it. It is compared exactly; there are no patterns.
    test: String,
    /// The last day the test may fail, in UTC, such as `2027-01-05`. At most 30 days ahead.
    until: String,
    /// Why, for the people who review it.
    reason: String,
}

impl RawQuarantineFile {
    fn resolve(self, owner: &str) -> Result<Vec<Quarantined>, ConfigError> {
        self.quarantine
            .into_iter()
            .map(|raw| raw.resolve(owner))
            .collect()
    }
}

impl RawQuarantined {
    fn resolve(self, owner: &str) -> Result<Quarantined, ConfigError> {
        let test = &self.test;
        let fail = |what: String| Err(ConfigError::plain(what));
        for (field, value) in [
            ("check", &self.check),
            ("test", test),
            ("reason", &self.reason),
        ] {
            if value.trim().is_empty() {
                return fail(format!("the entry for `{test}` has an empty `{field}`"));
            }
        }
        for (field, value) in [("check", &self.check), ("test", test)] {
            if value.starts_with('*') || value.ends_with('*') {
                return fail(format!(
                    "an entry has `{field}: {value}`, but names are compared exactly and `*` matches nothing; write one entry for each test"
                ));
            }
        }
        let Some(repo) = repo_in(&self.repo, owner) else {
            return fail(format!(
                "the entry for `{test}` has `repo: {}`, which is not one repo like `app` or `{owner}/app`",
                self.repo
            ));
        };
        if day_number(&self.until).is_none() {
            return fail(format!(
                "the entry for `{test}` has `until: {}`, which is not a day like `2027-01-05`",
                self.until
            ));
        }
        Ok(Quarantined {
            repo: repo.to_string(),
            check: self.check,
            test: self.test,
            until: self.until,
            reason: self.reason,
        })
    }
}

/// A repo as policy files write it: `name`, in the org, `owner/name`, or `host/owner/name`.
/// Without a host it is on github.com.
fn repo_in(repo: &str, owner: &str) -> Option<RepoName> {
    if repo.contains('/') {
        RepoName::parse(repo)
    } else {
        RepoName::parse(&format!("{owner}/{repo}"))
    }
}

/// `flatten` doesn't work with `deny_unknown_fields`, so the shared fields are written into each
/// file's struct by this macro.
macro_rules! policy_file {
    ($(#[$meta:meta])* $name:ident { $($own:tt)* }) => {
        $(#[$meta])*
        #[derive(Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        struct $name {
            $($own)*
            /// How far this policy is rolled out: `draft` is not used, `report` labels results and blocks nothing, `enforce` requires compliance. Lower files can only move it forward.
            #[serde(default)]
            stage: Option<Stage>,
            /// What a failing check does: `async`, `warn` or `block`. Lower files can only make it stricter.
            #[serde(default)]
            mode: Option<Mode>,
            /// What a test-guard flag does: `warn` or `block`. Without it the guard follows `mode`. Lower files can only make it stricter.
            #[serde(default)]
            guard: Option<GuardMode>,
            /// What a push does when a check can't run because the computer lacks memory or disk space: `push` or `block`. Lower files can only make it stricter.
            #[serde(default)]
            on_no_resources: Option<OnNoResources>,
            /// Checks to run, keyed by name. Lower files can add checks, and change only the fields that `overridable` lists.
            #[serde(default, deserialize_with = "unique_keys")]
            checks: IndexMap<String, RawPolicyCheck>,
            /// Commands that prepare a clean checkout, such as `npm ci`. Added to those of the files above.
            #[serde(default)]
            setup: Vec<StringOrList>,
            /// Globs of all files that `setup` reads, such as `package-lock.json`, for its own commands and those of the files above. `preci verify --no-submit` then skips `setup` while these files are the same. A signed run installs again for every change, because no list says for certain what `setup` reads. A `setup` command that only a lower file or `.preci.yml` has turns it off.
            #[serde(default)]
            setup_inputs: Vec<String>,
            /// The hosted CI jobs that checks can stand in for with `replaces`.
            #[serde(default)]
            hosted: Vec<HostedJob>,
            /// Globs of files whose changes the test guard flags.
            #[serde(default)]
            protected: Vec<String>,
            /// Checks that do not run, each with a reason. A check of that name stays off in every lower file, also when it is added later. A check of a higher file can only be turned off there.
            #[serde(default)]
            disabled: Vec<Disabled>,
        }

        impl $name {
            fn layer(&mut self) -> Result<PolicyLayer, ConfigError> {
                let checks = std::mem::take(&mut self.checks);
                Ok(PolicyLayer {
                    stage: self.stage,
                    mode: self.mode,
                    guard: self.guard,
                    on_no_resources: self.on_no_resources,
                    checks: checks
                        .into_iter()
                        .map(|(name, check)| Ok((name.clone(), check.resolve(&name)?)))
                        .collect::<Result<_, ConfigError>>()?,
                    setup: resolve_setup(std::mem::take(&mut self.setup))?,
                    setup_inputs: std::mem::take(&mut self.setup_inputs),
                    hosted: resolve_hosted(std::mem::take(&mut self.hosted))?,
                    protected: std::mem::take(&mut self.protected),
                    disabled: resolve_disabled(std::mem::take(&mut self.disabled))?,
                })
            }
        }
    };
}

policy_file!(RawOrg {
    /// The GitHub organization.
    name: String,
    /// Beginnings of the commands that policy files may use, as argument lists: `[npm, run]` allows `npm run lint`. A `shell: true` command must be listed whole.
    #[serde(default)]
    allow: Vec<Vec<String>>,
    /// Names of the environment variables that checks in policy files may set in `env`, compared exactly. A variable such as `PATH` can change which program an allowed command runs.
    #[serde(default)]
    allow_env: Vec<String>,
    /// The share of verified pull requests that hosted CI runs again, 0 to 100. Defaults to 10.
    #[serde(default = "default_spot_check_percent")]
    #[schemars(range(max = 100))]
    spot_check_percent: u8,
    /// How long to wait for a verified result before hosted CI runs. 0 means at once. Defaults to 15.
    #[serde(default = "default_fallback_after_minutes")]
    fallback_after_minutes: u32,
    /// Price of a runner minute in millionths of a US dollar, by the `runner` of a hosted job. `linux`, `windows` and `macos` default to GitHub's prices.
    #[serde(default, deserialize_with = "unique_keys")]
    runner_rates: BTreeMap<String, u32>,
    /// How evals reach their models through the org server, and what they may spend there. The server connects directly to the provider's public address: an HTTP proxy or an internal model gateway can't be used.
    #[serde(default)]
    model_proxy: Option<RawModelProxy>,
});

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawModelProxy {
    /// Count an eval only when its model calls went through the server.
    #[serde(default)]
    required: bool,
    /// The models that the server passes calls on to. Empty means any.
    #[serde(default)]
    models: Vec<String>,
    /// Input and output tokens that the whole org may use in a day.
    #[serde(default)]
    tokens_per_day: Option<u64>,
    /// US dollars that the whole org may spend in a day, in quotes, such as `"50.00"`. Needs `prices`. Long prompts, audio and images can cost more than preci counts, and so can a dearer default set in the provider account.
    #[serde(default)]
    usd_per_day: Option<Dollars>,
    /// How long the server keeps answers, to give them again to the same call. Defaults to 0, which keeps none.
    #[serde(default)]
    cache_hours: u32,
    /// What each model costs, by model name. These prices win over the `prices` of a check.
    #[serde(default, deserialize_with = "unique_keys")]
    prices: BTreeMap<String, RawPrice>,
}

impl RawModelProxy {
    fn resolve(self) -> Result<ModelProxy, ConfigError> {
        let proxy = ModelProxy {
            required: self.required,
            models: self.models,
            tokens_per_day: self.tokens_per_day,
            micro_usd_per_day: self.usd_per_day.map(|usd| usd.0),
            cache_hours: self.cache_hours,
            prices: self
                .prices
                .into_iter()
                .map(|(model, price)| (model, price.into()))
                .collect(),
        };
        let fail = |what: &str| Err(ConfigError::plain(format!("`model_proxy` has {what}")));
        if proxy.models.iter().any(|model| model.trim().is_empty()) {
            return fail("an empty name under `models`");
        }
        if proxy.tokens_per_day == Some(0) || proxy.micro_usd_per_day == Some(0) {
            return fail("a daily limit of 0, so no eval could finish; raise it");
        }
        if proxy.micro_usd_per_day.is_some() && proxy.prices.is_empty() {
            return fail(
                "`usd_per_day` but no `prices`, and preci has no price list; add `prices`, or use `tokens_per_day`",
            );
        }
        Ok(proxy)
    }
}

policy_file!(RawTeam {
    /// The team's repos, as `name`, `owner/name` or `host/owner/name`. Without a host they are on github.com.
    repos: Vec<String>,
});

policy_file!(RawLayer {});

fn default_spot_check_percent() -> u8 {
    10
}

fn default_fallback_after_minutes() -> u32 {
    15
}

/// GitHub's prices for its standard runners, in micro-USD per minute.
/// <https://docs.github.com/en/billing/reference/actions-runner-pricing>
const GITHUB_RATES: [(&str, u32); 3] = [("linux", 6_000), ("windows", 10_000), ("macos", 62_000)];

impl RawOrg {
    fn resolve(mut self) -> Result<OrgPolicy, ConfigError> {
        let layer = self.layer()?;
        if RepoName::parse(&format!("{}/repo", self.name)).is_none() || self.name.contains('/') {
            return Err(ConfigError::plain(format!(
                "`name` is `{}`, which is not a GitHub organization like `acme`",
                self.name
            )));
        }
        if self.spot_check_percent > 100 {
            return Err(ConfigError::plain(format!(
                "`spot_check_percent` is {}, and it can be at most 100",
                self.spot_check_percent
            )));
        }
        // An entry with no program would match every command.
        let blank = |entry: &Vec<String>| entry.first().is_none_or(|p| p.trim().is_empty());
        if self.allow.iter().any(blank) {
            return Err(ConfigError::plain(
                "`allow` has an entry that does not name a program; write each one like [\"npm\", \"run\"]",
            ));
        }
        let mut runner_rates: BTreeMap<String, u32> = GITHUB_RATES
            .iter()
            .map(|(runner, rate)| (runner.to_string(), *rate))
            .collect();
        runner_rates.extend(self.runner_rates);
        Ok(OrgPolicy {
            name: self.name,
            layer,
            allow: self.allow,
            allow_env: self.allow_env,
            spot_check_percent: self.spot_check_percent,
            fallback_after_minutes: self.fallback_after_minutes,
            runner_rates,
            model_proxy: self.model_proxy.map(RawModelProxy::resolve).transpose()?,
        })
    }
}

impl RawTeam {
    fn resolve(mut self, owner: &str) -> Result<TeamPolicy, ConfigError> {
        let layer = self.layer()?;
        if self.repos.is_empty() {
            return Err(ConfigError::plain(
                "`repos` is empty, so this file applies to nothing; list the team's repos",
            ));
        }
        let mut repos = Vec::new();
        for repo in &self.repos {
            let name = repo_in(repo, owner).ok_or_else(|| {
                ConfigError::plain(format!(
                    "`repos` has `{repo}`, which is not a repo like `app` or `{owner}/app`"
                ))
            })?;
            append(&mut repos, &[name.to_string()]);
        }
        Ok(TeamPolicy { repos, layer })
    }
}

impl RawLayer {
    fn resolve(mut self) -> Result<PolicyLayer, ConfigError> {
        self.layer()
    }
}

/// A check as in `.preci.yml`, plus `overridable`.
struct RawPolicyCheck {
    check: RawCheck,
    overridable: BTreeSet<String>,
}

const OVERRIDABLE: &str = "overridable";

impl RawPolicyCheck {
    fn resolve(self, name: &str) -> Result<PolicyCheck, ConfigError> {
        let known = |field: &&String| FIELDS.contains(&field.as_str());
        if let Some(field) = self.overridable.iter().find(|f| !known(f)) {
            return Err(ConfigError::plain(format!(
                "check `{name}` has `{field}` under `overridable`, which is not a field of a check (those are {})",
                FIELDS.join(", ")
            )));
        }
        Ok(PolicyCheck {
            required_set: self.check.required.is_some(),
            def: self.check.resolve(name)?,
            overridable: self.overridable,
        })
    }
}

impl JsonSchema for RawPolicyCheck {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "PolicyCheck".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = RawCheck::json_schema(generator);
        let overridable = serde_json::json!({
            "description": "The fields of this check that lower files may change.",
            "type": "array",
            "items": { "enum": FIELDS },
            "uniqueItems": true,
            "default": [],
        });
        if let Some(properties) = schema.pointer_mut("/properties") {
            properties[OVERRIDABLE] = overridable;
        }
        schema
    }
}

// Reads `overridable` out of the mapping and hands the rest to `RawCheck`. Going through the
// parser's own map, rather than a parsed copy, keeps line numbers in errors.
impl<'de> Deserialize<'de> for RawPolicyCheck {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CheckVisitor;
        impl<'de> Visitor<'de> for CheckVisitor {
            type Value = RawPolicyCheck;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a check")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let mut overridable = None;
                let rest = WithoutOverridable {
                    map,
                    overridable: &mut overridable,
                };
                let check = RawCheck::deserialize(MapAccessDeserializer::new(rest))?;
                Ok(RawPolicyCheck {
                    check,
                    overridable: overridable.unwrap_or_default(),
                })
            }
        }
        deserializer.deserialize_map(CheckVisitor)
    }
}

struct WithoutOverridable<'a, A> {
    map: A,
    overridable: &'a mut Option<BTreeSet<String>>,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for WithoutOverridable<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        mut seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        loop {
            match self.map.next_key_seed(KeySeed(seed, PhantomData))? {
                None => return Ok(None),
                Some(Key::Other(key)) => return Ok(Some(key)),
                Some(Key::Overridable(unused)) => {
                    seed = unused;
                    if self.overridable.is_some() {
                        return Err(A::Error::duplicate_field(OVERRIDABLE));
                    }
                    *self.overridable = Some(self.map.next_value()?);
                }
            }
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, A::Error> {
        self.map.next_value_seed(seed)
    }
}

/// A key: `overridable`, with the seed back for the next one, or what the seed made of it.
enum Key<K, V> {
    Overridable(K),
    Other(V),
}

struct KeySeed<'de, K>(K, PhantomData<&'de ()>);

impl<'de, K: DeserializeSeed<'de>> DeserializeSeed<'de> for KeySeed<'de, K> {
    type Value = Key<K, K::Value>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de, K: DeserializeSeed<'de>> Visitor<'de> for KeySeed<'de, K> {
    type Value = Key<K, K::Value>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a field name")
    }

    fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<Self::Value, E> {
        if key == OVERRIDABLE {
            return Ok(Key::Overridable(self.0));
        }
        let key: serde::de::value::StrDeserializer<'_, E> = key.into_deserializer();
        self.0.deserialize(key).map(Key::Other)
    }
}
