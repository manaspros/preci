//! Which commands a person still has to approve before they may run (spec §7.3).
//!
//! Commands reach a computer in three ways that nobody on it has looked at: in an org's policy
//! bundle, in a central repo with shared checks, and in a base-branch `.preci.yml` that changed
//! with a pull. None of them runs before a person approved that set of commands with
//! `preci approve policy`. A set that only lost commands needs no new approval. So while new ones
//! wait, those of the earlier set can go on: see [`admit`].
//!
//! In a repo without an org, the first base `.preci.yml` seen is the baseline: it is recorded
//! without a question, and only later changes ask. Commands in the working copy, detected ones and
//! those in a repo without any remote are the developer's own and need no approval.
//!
//! What a person approved for a central repo holds in every repo on this computer that shares its
//! checks, and for no other central repo.
//!
//! `<config dir>/preci/trusted-commands.json` holds every approved set under the hash of its
//! content. An entry whose content does not match its hash counts for nothing. The file is not
//! tamper-proof: whoever can write it can also recompute a hash. What it keeps out is an agent
//! that goes through preci, because approving needs a person at a terminal.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use preci_client::state::{Saved, lock, read_json, state_dir};
use preci_core::config::{CheckDef, Config, Where};
use preci_core::git::Repo;
use preci_core::hash::canonical_hash;
use preci_core::repo_name::RepoName;
use preci_core::report::NotStarted;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::resolve::Resolved;

/// Commands of the approved config that need a person's consent.
#[derive(Debug, Clone)]
pub struct Source {
    pub commands: Vec<Command>,
    /// Where it comes from, as shown to the person.
    pub from: String,
    /// Record the first set seen in this repo without asking.
    pub baseline: bool,
    /// The central repo they are from. An approval then counts for all repos that share it.
    pub shared: Option<RepoName>,
}

/// One command with everything that decides what it does.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Command {
    pub run: Vec<String>,
    pub shell: bool,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    /// Only `preci fix` starts it. An approval for that is none for a check, which runs on every
    /// push. Approvals from before this was told apart count for checks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fix: bool,
}

impl Command {
    /// The command on one line. Anything unusual is quoted and escaped, so that no text in it can
    /// pass for something else on a terminal.
    pub fn describe(&self) -> String {
        let run: Vec<String> = self.run.iter().map(|a| quoted(a)).collect();
        let mut extra = Vec::new();
        if self.fix {
            extra.push("only for `preci fix`".to_string());
        }
        if self.shell {
            extra.push("in a shell".to_string());
        }
        if let Some(cwd) = &self.cwd {
            extra.push(format!("in the folder {}", quoted(cwd)));
        }
        if !self.env.is_empty() {
            let vars: Vec<String> = self
                .env
                .iter()
                .map(|(k, v)| format!("{}={}", quoted(k), quoted(v)))
                .collect();
            extra.push(format!("with {}", vars.join(" ")));
        }
        match extra.is_empty() {
            true => run.join(" "),
            false => format!("{}  ({})", run.join(" "), extra.join(", ")),
        }
    }
}

fn quoted(text: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "-_./:=@%+,*".contains(c);
    if !text.is_empty() && text.chars().all(safe) {
        text.to_string()
    } else {
        format!("{text:?}")
    }
}

/// Every command of `config` that could run on this computer: `setup`, and each check that isn't
/// left to hosted CI. Sorted, so that only their content counts.
pub(crate) fn commands_of(config: &Config) -> Vec<Command> {
    let setup = config.setup.iter().map(|run| setup_command(run));
    let checks = config
        .checks
        .values()
        .filter(|def| def.r#where != Where::Remote)
        .flat_map(|def| {
            let run = std::iter::once((def, &def.run, false));
            run.chain(def.fix.iter().map(move |run| (def, run, true)))
        })
        .map(|(def, run, fix)| check_command(def, run, fix));
    let mut all: Vec<Command> = setup.chain(checks).collect();
    all.sort();
    all.dedup();
    all
}

fn setup_command(run: &[String]) -> Command {
    Command {
        run: run.to_vec(),
        shell: false,
        cwd: None,
        env: BTreeMap::new(),
        fix: false,
    }
}

pub(crate) fn check_command(def: &CheckDef, run: &[String], fix: bool) -> Command {
    Command {
        fix,
        run: run.to_vec(),
        shell: def.shell,
        cwd: def
            .cwd
            .as_ref()
            .map(|dir| dir.to_string_lossy().into_owned()),
        env: def.env.clone(),
    }
}

/// Commands that wait for a person.
#[derive(Debug, Clone, Default)]
pub struct Pending {
    /// One for each place they come from.
    pub sets: Vec<PendingSet>,
}

#[derive(Debug, Clone)]
pub struct PendingSet {
    pub commands: Vec<Command>,
    pub from: String,
    /// See [`Source::shared`].
    pub shared: Option<RepoName>,
    /// For each command, whether an earlier approval already had it.
    known: Vec<bool>,
    /// For each command, whether it may run now: the one approval that covers most of them has it.
    /// Commands from two approvals don't add up, because a person saw each set as a whole.
    allowed: Vec<bool>,
}

impl PendingSet {
    /// One line per command. The ones never approved here are marked when others were.
    pub fn list(&self) -> Vec<String> {
        let mark = self.known.contains(&true);
        self.commands
            .iter()
            .zip(&self.known)
            .map(|(c, known)| match mark && !known {
                true => format!("(new) {}", c.describe()),
                false => c.describe(),
            })
            .collect()
    }
}

impl Pending {
    pub fn count(&self) -> usize {
        self.sets.iter().map(|set| set.commands.len()).sum()
    }

    /// Where they come from.
    pub fn from(&self) -> String {
        let from: Vec<&str> = self.sets.iter().map(|set| set.from.as_str()).collect();
        from.join(", and from ")
    }

    /// Why nothing ran, for a person or an agent. Ends with the command to run.
    pub fn message(&self) -> String {
        // Agents have a budget of 1600 characters for all of it. New commands come first.
        const ROOM: usize = 1000;
        let mut text = "nothing ran, because a person has not approved these commands on this computer yet. They come from ".to_string();
        let room = ROOM / self.sets.len().max(1);
        for (i, set) in self.sets.iter().enumerate() {
            if i > 0 {
                text.push_str("and from ");
            }
            text.push_str(&format!("{}:\n", set.from));
            let mut lines = set.list();
            lines.sort_by_key(|l| !l.starts_with("(new) "));
            let total = lines.len();
            let (mut shown, mut used) = (0, 0);
            for line in lines {
                if shown > 0 && used + line.len() > room {
                    break;
                }
                let line: String = line.chars().take(room / 2).collect();
                used += line.len() + 3;
                text.push_str(&format!("  {line}\n"));
                shown += 1;
            }
            if shown < total {
                text.push_str(&format!("  … and {} more\n", total - shown));
            }
        }
        text.push_str(
            "Agents can't approve them. A person has to run this in a terminal: preci approve policy",
        );
        text
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    /// Set after a damaged file was replaced: what it held is unknown, so a repo without an entry
    /// is asked about instead of getting a new baseline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    lost_entries: bool,
    /// What [`key_of`] gives, then the hash of a set, then an [`Entry`].
    repos: BTreeMap<String, BTreeMap<String, Value>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    commands: Vec<Command>,
    how: How,
    at: String,
    /// The checks of these commands, by name, with their `run`. `None`: from before preci noted
    /// it, so nobody can say which names were approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checks: Option<BTreeMap<String, Command>>,
}

/// The checks of `config` whose command is among `commands`.
fn checks_of(config: &Config, commands: &[Command]) -> BTreeMap<String, Command> {
    let checks = config.checks.iter();
    checks
        .map(|(name, def)| (name.clone(), check_command(def, &def.run, false)))
        .filter(|(_, command)| commands.contains(command))
        .collect()
}

/// The sets of an approval file that have the content that their hash says.
fn valid(file: &TrustFile, key: &str) -> Vec<Entry> {
    let sets = file.repos.get(key).into_iter().flatten();
    sets.filter_map(|(hash, value)| {
        let entry: Entry = serde_json::from_value(value.clone()).ok()?;
        (canonical_hash(&entry.commands) == *hash).then_some(entry)
    })
    .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// A person typed the code.
    Person,
    /// The first set seen in a repo without an org.
    Baseline,
}

fn trust_file() -> Result<PathBuf> {
    let dir = state_dir().ok_or_else(|| {
        anyhow!("this account has no config folder, so approvals can't be saved. Set HOME (APPDATA on Windows), then run `preci doctor`")
    })?;
    Ok(dir.join("trusted-commands.json"))
}

/// A repo is its `.git` folder, which all its worktrees share.
fn repo_key(repo: &Repo) -> String {
    let dir: &Path = &repo.common_dir;
    let real = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    real.to_string_lossy().into_owned()
}

/// Whose approvals count for commands: this repo's, or those for a central repo.
fn key_of(repo: &Repo, shared: Option<&RepoName>) -> String {
    match shared {
        // No folder is called that: a folder's path is absolute.
        Some(name) => format!("shared checks of {name}"),
        None => repo_key(repo),
    }
}

enum Standing {
    Approved,
    /// Nothing was ever recorded for this repo, and its source allows a baseline.
    FirstSight,
    Pending(PendingSet),
}

fn standing(repo: &Repo, source: &Source) -> Result<Standing> {
    let commands = &source.commands;
    if commands.is_empty() {
        return Ok(Standing::Approved);
    }
    let (file, damaged) = match read_json::<TrustFile>(&trust_file()?) {
        Saved::Found(file) => (file, false),
        Saved::Missing => (TrustFile::default(), false),
        Saved::Damaged => (TrustFile::default(), true),
    };
    let key = key_of(repo, source.shared.as_ref());
    let entries = file.repos.get(&key);
    if entries.is_none() && source.baseline && !damaged && !file.lost_entries {
        return Ok(Standing::FirstSight);
    }
    let valid = valid(&file, &key);
    // One set has to have them all: a person saw those together.
    if valid
        .iter()
        .any(|set| commands.iter().all(|c| set.commands.contains(c)))
    {
        return Ok(Standing::Approved);
    }
    let known = commands
        .iter()
        .map(|c| valid.iter().any(|set| set.commands.contains(c)))
        .collect();
    let covered = |set: &&Entry| {
        let has = commands.iter().filter(|c| set.commands.contains(c));
        (has.count(), set.at.clone())
    };
    let best = valid.iter().max_by_key(covered);
    let allowed = commands
        .iter()
        .map(|c| best.is_some_and(|set| set.commands.contains(c)))
        .collect();
    Ok(Standing::Pending(PendingSet {
        commands: commands.clone(),
        from: source.from.clone(),
        shared: source.shared.clone(),
        known,
        allowed,
    }))
}

/// The commands that wait for a person. Reads only.
pub fn pending(repo: &Repo, r: &Resolved) -> Result<Option<Pending>> {
    look(repo, r, false)
}

/// [`pending`] for a caller that is about to run the commands: records the baseline.
pub fn gate(repo: &Repo, r: &Resolved) -> Result<Option<Pending>> {
    look(repo, r, true)
}

fn look(repo: &Repo, r: &Resolved, about_to_run: bool) -> Result<Option<Pending>> {
    let mut waiting = Pending::default();
    for source in &r.sources {
        match standing(repo, source)? {
            Standing::Pending(set) => waiting.sets.push(set),
            Standing::FirstSight if about_to_run => {
                // Without a place to write, the next run sees this repo for the first time again.
                let commands = source.commands.clone();
                let _ = record(repo, None, commands, &r.config, How::Baseline);
            }
            Standing::Approved | Standing::FirstSight => {}
        }
    }
    if about_to_run {
        // Without a place to write, the names are noted by the next run.
        let _ = note_names(repo, r);
    }
    Ok((!waiting.sets.is_empty()).then_some(waiting))
}

/// Every place whose approvals count in this run.
fn keys(repo: &Repo, r: &Resolved) -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = r
        .sources
        .iter()
        .map(|source| key_of(repo, source.shared.as_ref()))
        .collect();
    keys.insert(repo_key(repo));
    keys
}

/// A check can come with a command that is approved already. Its name is approved with it.
fn note_names(repo: &Repo, r: &Resolved) -> Result<()> {
    let path = trust_file()?;
    let missing = |file: &mut TrustFile, write: bool| {
        let mut found = false;
        for key in keys(repo, r) {
            let Some(sets) = file.repos.get_mut(&key) else {
                continue;
            };
            for value in sets.values_mut() {
                let Ok(mut entry) = serde_json::from_value::<Entry>(value.clone()) else {
                    continue;
                };
                let new = checks_of(&r.config, &entry.commands);
                // One without any names stays so: it can't be completed.
                let Some(checks) = entry.checks.as_mut() else {
                    continue;
                };
                let before = checks.len();
                for (name, command) in new {
                    checks.entry(name).or_insert(command);
                }
                if checks.len() != before {
                    found = true;
                    if write && let Ok(changed) = serde_json::to_value(entry) {
                        *value = changed;
                    }
                }
            }
        }
        found
    };
    // Almost always there is nothing to add, and then nothing is locked or written.
    let Saved::Found(mut file) = read_json::<TrustFile>(&path) else {
        return Ok(());
    };
    if !missing(&mut file, false) {
        return Ok(());
    }
    let _lock = lock(&path)?;
    let Saved::Found(mut file) = read_json::<TrustFile>(&path) else {
        return Ok(());
    };
    missing(&mut file, true);
    preci_core::atomic::write(&path, serde_json::to_vec_pretty(&file)?)?;
    Ok(())
}

/// What was approved before, for telling a new check from a changed one.
struct Before {
    /// Nobody can say: the approvals are damaged, or one of them has no names.
    unsure: bool,
    names: BTreeSet<String>,
    commands: Vec<Command>,
    /// A command of the last approval is nowhere any more: a new check may be that one, renamed
    /// and reworded.
    gone: bool,
}

fn before(repo: &Repo, r: &Resolved) -> Before {
    let mut seen = Before {
        unsure: false,
        names: BTreeSet::new(),
        commands: Vec::new(),
        gone: false,
    };
    let file = match trust_file().map(|path| read_json::<TrustFile>(&path)) {
        Ok(Saved::Found(file)) if !file.lost_entries => file,
        Ok(Saved::Missing) => return seen,
        _ => {
            seen.unsure = true;
            return seen;
        }
    };
    let now: Vec<&Command> = r.sources.iter().flat_map(|s| &s.commands).collect();
    // A check that is turned off has not been renamed.
    let off: Vec<String> = r.off_checks().into_iter().map(|off| off.name).collect();
    for key in keys(repo, r) {
        let sets = valid(&file, &key);
        for set in &sets {
            seen.commands.extend(set.commands.iter().cloned());
            match &set.checks {
                Some(checks) => seen.names.extend(checks.keys().cloned()),
                None => seen.unsure = true,
            }
        }
        let at = |set: &&Entry| {
            let format = &time::format_description::well_known::Rfc3339;
            time::OffsetDateTime::parse(&set.at, format).ok()
        };
        let Some(last) = sets.iter().max_by_key(at) else {
            continue;
        };
        let turned_off = |command: &Command| {
            let checks = last.checks.iter().flatten();
            let mut names = checks.filter(|(_, c)| *c == command).map(|(name, _)| name);
            names.any(|name| off.contains(name))
        };
        seen.gone |= last
            .commands
            .iter()
            .any(|c| !c.fix && !now.contains(&c) && !turned_off(c));
    }
    seen
}

impl Before {
    /// True only when it is proven that neither the name nor the command was approved here.
    fn is_new(&self, name: &str, command: &Command) -> bool {
        !self.unsure && !self.gone && !self.names.contains(name) && !self.commands.contains(command)
    }
}

/// What may run while something waits for a person.
pub enum Admission {
    /// Nothing waits.
    All,
    /// These checks don't run, the others do.
    Without(Waiting),
    /// Nothing can run.
    Nothing(Pending),
}

/// The checks that wait.
#[derive(Debug, Clone, Default)]
pub struct Waiting {
    /// By name, each with the command that a person has to approve.
    pub checks: BTreeMap<String, NotStarted>,
    /// The checks whose `fix` waits. They run themselves, unless they are in `checks` too.
    pub fixes: Vec<String>,
    /// Where those come from.
    fixes_from: String,
}

impl Waiting {
    /// Whether `preci fix` may repair what `check` finds. It runs the check as well.
    pub fn allows_fix(&self, check: &str) -> bool {
        !self.checks.contains_key(check) && !self.fixes.iter().any(|name| name == check)
    }

    /// For the result of a run, which names the waiting checks itself.
    pub fn note(&self) -> Option<String> {
        let only_fix = |name: &&String| !self.checks.contains_key(*name);
        let names: Vec<&str> = self
            .fixes
            .iter()
            .filter(only_fix)
            .map(String::as_str)
            .collect();
        let names = names.join(", ");
        (!names.is_empty()).then(|| {
            let from = &self.fixes_from;
            format!(
                "the `fix` of {names}, from {from}, waits for a person, who runs in a terminal: {APPROVE}"
            )
        })
    }
}

/// The command that approves what waits.
pub const APPROVE: &str = "preci approve policy";

/// [`gate`] for a caller that can leave checks out. A check runs only if its command was approved,
/// together with all the others that run. As long as something waits, that also goes for a command
/// that only the working copy has.
pub fn admit(repo: &Repo, r: &Resolved) -> Result<Admission> {
    match gate(repo, r)? {
        Some(pending) => Ok(sort_out(repo, r, pending)),
        None => Ok(Admission::All),
    }
}

/// [`admit`] for a caller that only tells. Reads only.
pub fn admission(repo: &Repo, r: &Resolved) -> Result<Admission> {
    match pending(repo, r)? {
        Some(pending) => Ok(sort_out(repo, r, pending)),
        None => Ok(Admission::All),
    }
}

/// What doesn't run before the approval: these checks, or everything (`None`).
pub fn until_then(checks: Option<&[String]>) -> String {
    match checks {
        None => "Until then nothing runs.".to_string(),
        Some([]) => "The checks run without it.".to_string(),
        Some([one]) => format!("Until then `{one}` does not run. The other checks do."),
        Some(some) => {
            let names: Vec<String> = some.iter().map(|n| format!("`{n}`")).collect();
            format!(
                "Until then these do not run: {}. The other checks do.",
                names.join(", ")
            )
        }
    }
}

impl Admission {
    /// See [`until_then`].
    pub fn until_then(&self) -> String {
        match self {
            Admission::All => until_then(Some(&[])),
            Admission::Nothing(_) => until_then(None),
            Admission::Without(w) => {
                let names: Vec<String> = w.checks.keys().cloned().collect();
                until_then(Some(&names))
            }
        }
    }
}

fn sort_out(repo: &Repo, r: &Resolved, pending: Pending) -> Admission {
    let refused: Vec<&Command> = pending
        .sets
        .iter()
        .flat_map(|set| set.commands.iter().zip(&set.allowed))
        .filter_map(|(c, allowed)| (!allowed).then_some(c))
        .collect();
    let new = |command: &Command| {
        pending.sets.iter().any(|set| {
            let mut all = set.commands.iter().zip(&set.known);
            all.any(|(c, known)| c == command && !known)
        })
    };
    let approved = |command: &Command| {
        let from_sources = r.sources.iter().any(|s| s.commands.contains(command));
        from_sources && !refused.contains(&command)
    };
    // Each source that has one of them, for the person who is asked.
    let from = |commands: &[Command]| {
        let has = |set: &&PendingSet| set.commands.iter().any(|c| commands.contains(c));
        let all: Vec<&str> = pending
            .sets
            .iter()
            .filter(has)
            .map(|s| s.from.as_str())
            .collect();
        all.join(" and ")
    };
    // The checks may need what it does, so without it their results say nothing.
    if !r
        .config
        .setup
        .iter()
        .map(|run| setup_command(run))
        .all(|c| approved(&c))
    {
        return Admission::Nothing(pending);
    }
    let here = || {
        let checks = r.config.checks.iter();
        checks.filter(|(_, def)| def.r#where != Where::Remote)
    };
    let seen = before(repo, r);
    let mut checks: BTreeMap<String, NotStarted> = BTreeMap::new();
    for (name, def) in here() {
        let command = check_command(def, &def.run, false);
        if !approved(&command) {
            let mark = if new(&command) { "(new) " } else { "" };
            checks.insert(
                name.clone(),
                NotStarted {
                    program: format!("{mark}{}", command.describe()),
                    reason: NotStarted::waiting(&from(std::slice::from_ref(&command))),
                    fix: format!("Ask the user to run in a terminal: {APPROVE}"),
                    new_check: seen.is_new(name, &command),
                },
            );
        }
    }
    // One that needs a check that doesn't run would fail for no reason of the change.
    loop {
        let more = here().find_map(|(name, def)| {
            let needs = def.depends_on.iter().find(|n| checks.contains_key(*n))?;
            (!checks.contains_key(name)).then(|| (name.clone(), needs.clone()))
        });
        let Some((name, needs)) = more else { break };
        let why = NotStarted {
            program: format!("needs {needs}"),
            // Its own command is approved: it is not new.
            new_check: false,
            ..checks[&needs].clone()
        };
        checks.insert(name, why);
    }
    if here().all(|(name, _)| checks.contains_key(name)) {
        return Admission::Nothing(pending);
    }
    let waiting_fix = |def: &CheckDef| {
        let fix = check_command(def, def.fix.as_ref()?, true);
        (!approved(&fix)).then_some(fix)
    };
    let waiting_fixes: Vec<(&String, Command)> = here()
        .filter_map(|(name, def)| Some((name, waiting_fix(def)?)))
        .collect();
    let (fixes, commands): (Vec<String>, Vec<Command>) = waiting_fixes
        .into_iter()
        .map(|(name, command)| (name.clone(), command))
        .unzip();
    let fixes_from = from(&commands);
    Admission::Without(Waiting {
        checks,
        fixes,
        fixes_from,
    })
}

/// Commands of the checks and of `setup` that nobody has approved in this repo yet, all of them
/// when the set changed. Empty means they may run. [`Pending`] also tells their shell, folder and
/// variables.
pub fn unapproved(repo: &Repo, r: &Resolved) -> Result<Vec<Vec<String>>> {
    let pending = gate(repo, r)?;
    Ok(pending
        .into_iter()
        .flat_map(|p| p.sets)
        .flat_map(|set| set.commands)
        .map(|c| c.run)
        .collect())
}

/// Remember `commands` as approved in this repo, or for a central repo. Only `preci approve policy` may pass
/// [`How::Person`], after the person typed the code.
pub(crate) fn record(
    repo: &Repo,
    shared: Option<&RepoName>,
    commands: Vec<Command>,
    config: &Config,
    how: How,
) -> Result<()> {
    let path = trust_file()?;
    let failed = |e: std::io::Error| {
        anyhow!(
            "could not write {}: {e}. Check that the folder is writable, then run `preci approve policy`",
            path.display()
        )
    };
    let _lock = lock(&path).map_err(failed)?;
    let mut file = match read_json::<TrustFile>(&path) {
        Saved::Found(file) => file,
        Saved::Missing => TrustFile::default(),
        Saved::Damaged => {
            let _ = std::fs::copy(&path, path.with_extension("json.bak"));
            TrustFile {
                lost_entries: true,
                ..TrustFile::default()
            }
        }
    };
    let sets = file.repos.entry(key_of(repo, shared)).or_default();
    // Another run recorded something since: a baseline is only ever the first entry.
    if how == How::Baseline && !sets.is_empty() {
        return Ok(());
    }
    let at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let hash = canonical_hash(&commands);
    let checks = Some(checks_of(config, &commands));
    let entry = Entry {
        commands,
        how,
        at,
        checks,
    };
    sets.insert(hash, serde_json::to_value(entry)?);
    preci_core::atomic::write(&path, serde_json::to_vec_pretty(&file)?).map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_core::config::parse_config;

    fn commands(yaml: &str) -> Vec<Command> {
        commands_of(&parse_config(yaml).unwrap())
    }

    #[test]
    fn everything_that_changes_a_command_changes_its_set() {
        let base = "setup: [npm ci]\nchecks: { a: { run: [x, y] } }";
        let same = [
            "setup: [npm ci]\nchecks: { b: { run: [x, y], timeout: 5m, required: false } }",
            "setup: [npm ci]\nchecks: { a: { run: [x, y] }, h: { run: [z], where: remote } }",
        ];
        let different = [
            "setup: [npm i]\nchecks: { a: { run: [x, y] } }",
            "checks: { a: { run: [x, y] } }",
            "setup: [npm ci]\nchecks: { a: { run: [x, z] } }",
            "setup: [npm ci]\nchecks: { a: { run: [\"x y\"] } }",
            "setup: [npm ci]\nchecks: { a: { run: [x, y], shell: true } }",
            "setup: [npm ci]\nchecks: { a: { run: [x, y], cwd: web } }",
            "setup: [npm ci]\nchecks: { a: { run: [x, y], env: { A: \"1\" } } }",
            "setup: [npm ci]\nchecks: { a: { run: [x, y] }, b: { run: [z] } }",
        ];
        let hash = |yaml: &str| canonical_hash(&commands(yaml));
        for yaml in same {
            assert_eq!(hash(yaml), hash(base), "{yaml}");
        }
        for yaml in different {
            assert_ne!(hash(yaml), hash(base), "{yaml}");
        }
    }

    #[test]
    fn a_command_for_a_fix_is_another_one_than_the_same_for_a_check() {
        let check = commands("checks: { a: { run: [x, y] } }");
        let fix = commands("checks: { a: { run: [z], fix: [x, y] } }");
        assert!(!fix.contains(&check[0]), "{fix:?}");
        let shown: Vec<String> = fix.iter().map(Command::describe).collect();
        assert!(shown.contains(&"x y  (only for `preci fix`)".to_string()));
        // An approval from before the two were told apart is one for checks, with the same hash.
        let old = r#"{"run":["x","y"],"shell":false,"cwd":null,"env":{}}"#;
        assert_eq!(serde_json::to_string(&check[0]).unwrap(), old);
        let old: Command = serde_json::from_str(old).unwrap();
        assert_eq!(old, check[0]);
    }

    #[test]
    fn a_command_cannot_draw_on_the_terminal() {
        let c = Command {
            run: vec![
                "sh".into(),
                "a\u{1b}[2K\rnpm test".into(),
                "\u{202e}x".into(),
            ],
            shell: true,
            cwd: Some("a b".into()),
            env: BTreeMap::from([("A".into(), "1 2".into())]),
            fix: false,
        };
        let text = c.describe();
        assert!(
            text.chars().all(|c| c.is_ascii() && !c.is_control()),
            "{text}"
        );
        assert!(
            text.contains("in a shell, in the folder \"a b\", with A=\"1 2\""),
            "{text}"
        );
    }

    #[test]
    fn a_long_list_is_cut_and_still_ends_with_the_command() {
        let commands: Vec<Command> = (0..200)
            .map(|i| Command {
                run: vec!["tool".into(), format!("argument-{i}")],
                shell: false,
                cwd: None,
                env: BTreeMap::new(),
                fix: false,
            })
            .collect();
        let mut known = vec![true; 200];
        known[199] = false;
        let p = Pending {
            sets: vec![PendingSet {
                commands,
                from: "x".into(),
                shared: None,
                allowed: known.clone(),
                known,
            }],
        };
        let text = p.message();
        assert!(text.len() < 1600, "{}", text.len());
        assert!(text.contains("(new) tool argument-199"), "{text}");
        assert!(text.contains("more\n"), "{text}");
        assert!(text.ends_with("preci approve policy"), "{text}");
    }
}
