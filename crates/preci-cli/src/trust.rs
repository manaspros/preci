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
use preci_core::config::{CheckDef, Config, EvalSpec, Where};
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
    /// The file that preci reads after the check, with its format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<(String, String)>,
    /// What an eval may spend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval: Option<Spend>,
    /// A build host runs it, not this computer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host: bool,
    /// Which build hosts may take it, when the check narrows that down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_needs: Option<String>,
}

/// The `host.labels` and `os` of a `where: host` check, if it has any.
fn host_needs(def: &CheckDef) -> Option<String> {
    let mut labels = def
        .host
        .as_ref()
        .map_or_else(Vec::new, |h| h.labels.clone());
    labels.sort();
    let mut os: Vec<String> = def.os.iter().map(written).collect();
    os.sort();
    let mut needs = Vec::new();
    if !labels.is_empty() {
        needs.push(format!("labels {}", labels.join(" ")));
    }
    if !os.is_empty() {
        needs.push(format!("os {}", os.join(" ")));
    }
    (def.r#where == Where::Host && !needs.is_empty()).then(|| needs.join(", "))
}

/// What of an `eval` block decides what it costs and which files it touches. The rest only says how
/// the answer is judged.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Spend {
    pub tool: String,
    pub output: Option<String>,
    pub trials: u8,
    pub tokens: Option<u64>,
    /// Millionths of a US dollar.
    pub micro_usd: Option<u64>,
    /// By model: input, output and cache writes. They decide how far a dollar budget reaches.
    pub prices: BTreeMap<String, (u64, u64, Option<u64>)>,
    /// The preci server that the model calls go through, when the org has a `model_proxy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

impl Spend {
    fn of(spec: &EvalSpec) -> Spend {
        Spend {
            tool: written(&spec.tool),
            output: spec
                .output
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            trials: spec.trials,
            tokens: spec.budget.tokens,
            micro_usd: spec.budget.micro_usd,
            prices: spec
                .prices
                .iter()
                .filter(|_| spec.budget.micro_usd.is_some())
                .map(|(model, p)| (model.clone(), (p.input, p.output, p.cache_write)))
                .collect(),
            proxy: None,
        }
    }

    fn describe(&self) -> String {
        let mut cap = Vec::new();
        if let Some(tokens) = self.tokens {
            cap.push(format!("{tokens} tokens"));
        }
        if let Some(micro) = self.micro_usd {
            cap.push(dollars(micro));
        }
        let mut text = format!(
            "an eval with {}, {} trials, at most {}",
            self.tool,
            self.trials,
            cap.join(" and ")
        );
        if let Some(output) = &self.output {
            text.push_str(&format!(", results in {}", quoted(output)));
        }
        if let Some(server) = &self.proxy {
            text.push_str(&format!(", model calls through {}", quoted(server)));
        }
        for (model, (input, output, cache)) in &self.prices {
            let cache = cache.map_or_else(String::new, |c| {
                format!(" and {} for cache writes", dollars(c))
            });
            text.push_str(&format!(
                ", {} priced at {} in, {} out{cache} per million tokens",
                quoted(model),
                dollars(*input),
                dollars(*output)
            ));
        }
        text
    }
}

/// Millionths of a dollar, with every digit that says something.
fn dollars(micro: u64) -> String {
    let parts = format!("{:06}", micro % 1_000_000);
    let parts = parts.trim_end_matches('0');
    format!("${}.{parts:0<2}", micro / 1_000_000)
}

/// Whether the limit `seen` leaves room for `asked`. `None` is no limit.
fn within(asked: Option<u64>, seen: Option<u64>) -> bool {
    seen.is_none_or(|seen| asked.is_some_and(|asked| asked <= seen))
}

/// The word a file writes for a value of the config.
fn written(value: &impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(word)) => word,
        _ => String::new(),
    }
}

impl Command {
    /// Whether both start the same thing, whatever either reads or may spend.
    fn same_program(&self, other: &Command) -> bool {
        (&self.run, self.shell, &self.cwd, &self.env, self.fix)
            == (&other.run, other.shell, &other.cwd, &other.env, other.fix)
    }

    /// Without the server that an eval's model calls go through, which the config of a check
    /// doesn't say.
    fn without_proxy(&self) -> Command {
        let mut plain = self.clone();
        if let Some(eval) = plain.eval.as_mut() {
            eval.proxy = None;
        }
        plain
    }

    /// Whether an approval of `self` is one for `asked`.
    /// An eval that may spend no more than one that a person saw is covered by it, when nothing
    /// else differs. A changed price asks again, because it changes what a dollar limit means.
    fn covers(&self, asked: &Command) -> bool {
        let (Some(seen), Some(new)) = (&self.eval, &asked.eval) else {
            return self == asked;
        };
        let priced = seen.micro_usd.is_some() && new.micro_usd.is_some();
        let as_seen = Spend {
            trials: seen.trials,
            tokens: seen.tokens,
            micro_usd: seen.micro_usd,
            prices: match priced {
                true => new.prices.clone(),
                false => seen.prices.clone(),
            },
            ..new.clone()
        };
        let same = Command {
            eval: Some(as_seen.clone()),
            ..asked.clone()
        };
        same == *self
            && (!priced || seen.prices == new.prices)
            && new.trials <= seen.trials
            && within(new.tokens, seen.tokens)
            && within(new.micro_usd, seen.micro_usd)
    }

    /// The command on one line. Anything unusual is quoted and escaped, so that no text in it can
    /// pass for something else on a terminal.
    pub fn describe(&self) -> String {
        self.describe_within(usize::MAX)
    }

    /// [`Command::describe`] in at most `most` characters. A long command is cut before what it
    /// writes and costs.
    fn describe_within(&self, most: usize) -> String {
        let run: Vec<String> = self.run.iter().map(|a| quoted(a)).collect();
        let mut extra = Vec::new();
        if let Some((format, path)) = &self.report {
            extra.push(format!("reads the {format} report {}", quoted(path)));
        }
        if let Some(eval) = &self.eval {
            extra.push(eval.describe());
        }
        if self.fix {
            extra.push("only for `preci fix`".to_string());
        }
        if self.shell {
            extra.push("in a shell".to_string());
        }
        if self.host {
            let needs = self.host_needs.as_ref();
            let needs = needs.map_or_else(String::new, |n| format!(" with {}", quoted(n)));
            extra.push(format!("on a build host{needs}"));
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
        let run = run.join(" ");
        let tail = match extra.is_empty() {
            true => String::new(),
            false => format!("  ({})", extra.join(", ")),
        };
        let whole = format!("{run}{tail}");
        if whole.chars().count() <= most {
            return whole;
        }
        let room = most.saturating_sub(tail.chars().count() + 1).max(60);
        let run: String = run.chars().take(room).collect();
        format!("{run}…{tail}").chars().take(most).collect()
    }
}

pub(crate) fn quoted(text: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "-_./:=@%+,*".contains(c);
    if !text.is_empty() && text.chars().all(safe) {
        text.to_string()
    } else {
        format!("{text:?}")
    }
}

/// Which of `asked` the `approved` cover.
fn matched(approved: &[Command], asked: &[&Command]) -> Vec<bool> {
    // Who holds each approval of an eval. One that is taken moves to another if it can.
    fn place(
        i: usize,
        approved: &[Command],
        asked: &[&Command],
        taken: &mut [Option<usize>],
        tried: &mut [bool],
    ) -> bool {
        for (j, seen) in approved.iter().enumerate() {
            if tried[j] || !seen.covers(asked[i]) {
                continue;
            }
            tried[j] = true;
            if taken[j].is_none_or(|k| place(k, approved, asked, taken, tried)) {
                taken[j] = Some(i);
                return true;
            }
        }
        false
    }
    let mut taken = vec![None; approved.len()];
    let one = |(i, command): (usize, &&Command)| match command.eval {
        None => approved.iter().any(|seen| seen.covers(command)),
        Some(_) => place(
            i,
            approved,
            asked,
            &mut taken,
            &mut vec![false; approved.len()],
        ),
    };
    asked.iter().enumerate().map(one).collect()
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
    // Each eval costs money of its own, so equal ones stay apart.
    all.dedup_by(|a, b| a == b && a.eval.is_none());
    all
}

fn setup_command(run: &[String]) -> Command {
    Command {
        run: run.to_vec(),
        shell: false,
        cwd: None,
        env: BTreeMap::new(),
        fix: false,
        report: None,
        eval: None,
        host: false,
        host_needs: None,
    }
}

pub(crate) fn check_command(def: &CheckDef, run: &[String], fix: bool) -> Command {
    Command {
        fix,
        // `preci fix` runs here.
        host: def.r#where == Where::Host && !fix,
        host_needs: host_needs(def).filter(|_| !fix),
        // `preci fix` reads and writes no report, and runs no eval.
        report: def
            .report
            .as_ref()
            .filter(|_| !fix)
            .map(|r| (written(&r.format), r.path.to_string_lossy().into_owned())),
        eval: def.eval.as_ref().filter(|_| !fix).map(Spend::of),
        run: run.to_vec(),
        shell: def.shell,
        cwd: def
            .cwd
            .as_ref()
            .map(|dir| dir.to_string_lossy().into_owned()),
        env: def.env.clone(),
    }
}

/// `commands` with where their evals send the model calls: the server of an org with a
/// `model_proxy`.
pub(crate) fn through_proxy(mut commands: Vec<Command>, server: Option<&String>) -> Vec<Command> {
    for eval in commands.iter_mut().filter_map(|c| c.eval.as_mut()) {
        eval.proxy = server.cloned();
    }
    commands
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
        self.list_within(usize::MAX)
    }

    fn list_within(&self, most: usize) -> Vec<String> {
        let mark = self.known.contains(&true);
        self.commands
            .iter()
            .zip(&self.known)
            .map(|(c, known)| match mark && !known {
                true => format!("(new) {}", c.describe_within(most.saturating_sub(6))),
                false => c.describe_within(most),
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
            let mut lines = set.list_within(room / 2);
            lines.sort_by_key(|l| !l.starts_with("(new) "));
            let total = lines.len();
            let (mut shown, mut used) = (0, 0);
            for line in lines {
                if shown > 0 && used + line.len() > room {
                    break;
                }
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
        .filter(|(_, command)| commands.iter().any(|c| c.same_program(command)))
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
    let asked: Vec<&Command> = commands.iter().collect();
    if valid
        .iter()
        .any(|set| matched(&set.commands, &asked).iter().all(|m| *m))
    {
        return Ok(Standing::Approved);
    }
    // For the mark on new ones only. The same command from two approvals counts once.
    let mut seen: Vec<Command> = Vec::new();
    for set in &valid {
        let mut spare = seen.clone();
        for command in &set.commands {
            match spare.iter().position(|c| c == command) {
                Some(i) => drop(spare.remove(i)),
                None => seen.push(command.clone()),
            }
        }
    }
    let known = matched(&seen, &asked);
    let covered = |set: &&Entry| {
        let has = matched(&set.commands, &asked);
        (has.into_iter().filter(|m| *m).count(), set.at.clone())
    };
    // Without an approval for all of them, only those of one approval run.
    let allowed = match valid.iter().max_by_key(covered) {
        Some(best) => matched(&best.commands, &asked),
        None => vec![false; asked.len()],
    };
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
            let same = checks.filter(|(_, c)| c.same_program(command));
            let mut names = same.map(|(name, _)| name);
            names.any(|name| off.contains(name))
        };
        seen.gone |= last
            .commands
            .iter()
            .any(|c| !c.fix && !now.iter().any(|n| n.same_program(c)) && !turned_off(c));
    }
    seen
}

impl Before {
    /// True only when it is proven that neither the name nor the command was approved here.
    fn is_new(&self, name: &str, command: &Command) -> bool {
        !self.unsure
            && !self.gone
            && !self.names.contains(name)
            && !self.commands.iter().any(|c| c.same_program(command))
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
            all.any(|(c, known)| c.without_proxy() == *command && !known)
        })
    };
    let approved = |command: &Command| {
        let is_it = |c: &Command| c.without_proxy() == *command;
        let from_sources = r.sources.iter().any(|s| s.commands.iter().any(is_it));
        from_sources && !refused.iter().any(|c| is_it(c))
    };
    // Each source that has one of them, for the person who is asked.
    let from = |commands: &[Command]| {
        let has = |set: &&PendingSet| {
            let mut all = set.commands.iter();
            all.any(|c| commands.contains(&c.without_proxy()))
        };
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
    fn what_writes_a_file_or_costs_money_is_part_of_a_command() {
        let eval = |more: &str| {
            format!("checks: {{ a: {{ run: [x, y], kind: eval, eval: {{ tool: cases{more} }} }} }}")
        };
        let base = eval(", budget: { tokens: 5 }");
        let hash = |yaml: &str| canonical_hash(&commands(yaml));
        for yaml in [
            eval(", budget: { tokens: 6 }"),
            eval(", budget: { usd: \"5.00\" }, prices: { m: { input: \"1\", output: \"1\" } }"),
            eval(", budget: { tokens: 5 }, trials: 20"),
            eval(", budget: { tokens: 5 }, output: other.json"),
            "checks: { a: { run: [x, y] } }".to_string(),
        ] {
            assert_ne!(hash(&yaml), hash(&base), "{yaml}");
        }
        // These only say how the answer is judged.
        let judged = eval(", budget: { tokens: 5 }, max_drop: 9, min_score: 1");
        assert_eq!(hash(&judged), hash(&base));

        let report = |path: &str| {
            commands(&format!(
                "checks: {{ a: {{ run: [x, y], report: {{ format: junit, path: {path} }} }} }}"
            ))
        };
        assert_ne!(
            canonical_hash(&report("a.xml")),
            canonical_hash(&report("b.xml"))
        );
        assert_ne!(
            canonical_hash(&report("a.xml")),
            canonical_hash(&commands("checks: { a: { run: [x, y] } }"))
        );
        let shown = report("a.xml")[0].describe();
        assert!(shown.contains("reads the junit report a.xml"), "{shown}");
        let shown = commands(&base)[0].describe();
        assert!(
            shown.contains("eval") && shown.contains("tokens"),
            "{shown}"
        );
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
            report: None,
            eval: None,
            host: false,
            host_needs: None,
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

    fn eval(trials: u8, budget: &str, rest: &str) -> Command {
        commands(&format!(
            "checks: {{ e: {{ run: [x], kind: eval, eval: {{ tool: cases, output: r.json, trials: {trials}, budget: {{ {budget} }}{rest} }} }} }}"
        ))
        .remove(0)
    }

    fn priced(input: u64) -> String {
        format!(", prices: {{ m: {{ input: {input}, output: 2 }} }}")
    }

    #[test]
    fn an_approval_of_an_eval_covers_one_that_may_spend_no_more() {
        let (one, two) = (priced(1), priced(9));
        let seen = eval(3, "tokens: 100", "");
        for asked in [
            eval(3, "tokens: 100", ""),
            eval(2, "tokens: 100", ""),
            eval(3, "tokens: 99", ""),
            // A dollar limit where there was none.
            eval(3, "tokens: 100, usd: 1.0", &one),
        ] {
            assert!(seen.covers(&asked), "{asked:?}");
        }
        let changed = |change: &dyn Fn(&mut Command)| {
            let mut c = seen.clone();
            change(&mut c);
            c
        };
        for asked in [
            eval(4, "tokens: 100", ""),
            eval(3, "tokens: 101", ""),
            // One lower and one higher.
            eval(2, "tokens: 101", ""),
            eval(4, "tokens: 99", ""),
            // No limit on tokens any more.
            eval(3, "usd: 1.0", &one),
            changed(&|c| c.run = vec!["y".into()]),
            changed(&|c| c.eval.as_mut().unwrap().tool = "promptfoo".into()),
            changed(&|c| c.eval.as_mut().unwrap().output = None),
            changed(&|c| c.cwd = Some("web".into())),
        ] {
            assert!(!seen.covers(&asked), "{asked:?}");
        }
        let dollars = eval(3, "usd: 2.0", &one);
        assert!(dollars.covers(&eval(3, "usd: 1.0", &one)));
        assert!(dollars.covers(&eval(3, "usd: 2.0, tokens: 5", &one)));
        assert!(!dollars.covers(&eval(3, "usd: 2.01", &one)));
        assert!(!dollars.covers(&eval(3, "usd: 1.0", &two)));
        assert!(!dollars.covers(&eval(3, "tokens: 5", "")));
    }

    #[test]
    fn one_approval_of_an_eval_never_covers_two() {
        let three = commands(
            "checks: { a: &e { run: [x], kind: eval, eval: { tool: cases, budget: { tokens: 9 } } }, b: *e, c: *e }",
        );
        assert_eq!(three.len(), 3);
        let asked: Vec<&Command> = three.iter().collect();
        let count = |set: &[Command]| matched(set, &asked).iter().filter(|m| **m).count();
        assert_eq!(count(&three[..1]), 1);
        assert_eq!(count(&three), 3);
        // The large approval goes to the one that needs it.
        let (large, small) = (eval(3, "tokens: 100", ""), eval(3, "tokens: 10", ""));
        let approved = [large.clone(), small.clone()];
        assert_eq!(matched(&approved, &[&small, &large]), [true, true]);
        // An ordinary command costs nothing, so two checks may share it.
        let plain = commands("checks: { a: { run: [x] } }");
        assert_eq!(matched(&plain, &[&plain[0], &plain[0]]), [true, true]);
    }

    #[test]
    fn the_server_that_model_calls_go_through_is_part_of_an_eval() {
        let plain = vec![eval(3, "tokens: 9", "")];
        let server = "https://preci.example".to_string();
        let through = through_proxy(plain.clone(), Some(&server));
        assert_ne!(canonical_hash(&through), canonical_hash(&plain));
        assert!(!plain[0].covers(&through[0]));
        assert!(through[0].describe().contains(&server));
    }

    #[test]
    fn the_kind_of_build_host_is_part_of_a_command_and_a_repair_is_not_on_one() {
        let hash = |check: &str| {
            let org = "org: { server: 'https://preci.example', bundle_keys: ['ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA='] }";
            canonical_hash(&commands(&format!("{org}\nchecks: {{ a: {check} }}")))
        };
        let any = hash("{ run: [x], where: host }");
        assert_ne!(
            hash("{ run: [x], where: host, host: { labels: [gpu] } }"),
            any
        );
        assert_ne!(hash("{ run: [x], where: host, os: [linux] }"), any);
        // Without a build host these choose nothing about where it runs.
        assert_eq!(hash("{ run: [x], os: [linux] }"), hash("{ run: [x] }"));
        let org = "org: { server: 'https://preci.example', bundle_keys: ['ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA='] }";
        let all = commands(&format!(
            "{org}\nchecks: {{ a: {{ run: [x], fix: [y], where: host }} }}"
        ));
        let fix = all.iter().find(|c| c.fix).unwrap();
        assert!(!fix.describe().contains("build host"), "{}", fix.describe());
    }

    #[test]
    fn a_build_host_is_part_of_a_command_and_the_list_shows_all_of_it() {
        let hash = |check: &str| {
            let org = "org: { server: 'https://preci.example', bundle_keys: ['ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA='] }";
            canonical_hash(&commands(&format!("{org}\nchecks: {{ a: {check} }}")))
        };
        let here = hash("{ run: [x] }");
        assert_ne!(hash("{ run: [x], where: host }"), here);
        assert_eq!(hash("{ run: [x], where: local }"), here);
        let c = eval(
            3,
            "usd: 0.009",
            ", prices: { m: { input: 1, output: 2, cache_write: 7 } }",
        );
        let shown = c.describe();
        assert!(shown.contains("$0.009"), "{shown}");
        assert!(shown.contains("$7.00 for cache writes"), "{shown}");
        let go =
            commands("checks: { a: { run: [x], report: { format: go-test-json, path: o.json } } }");
        assert!(
            go[0].describe().contains("go-test-json"),
            "{}",
            go[0].describe()
        );
        // A long command is cut before what it costs and writes.
        let mut long = c;
        long.run = vec!["y".repeat(2000)];
        let set = PendingSet {
            commands: vec![long],
            from: "x".into(),
            shared: None,
            known: vec![false],
            allowed: vec![false],
        };
        let text = Pending { sets: vec![set] }.message();
        assert!(text.contains("$0.009") && text.contains("r.json"), "{text}");
        assert!(text.len() < 1600, "{}", text.len());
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
                report: None,
                eval: None,
                host: false,
                host_needs: None,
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
