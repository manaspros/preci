//! Which commands a person still has to approve before they may run (spec §7.3).
//!
//! Commands reach a computer in three ways that nobody on it has looked at: in an org's policy
//! bundle, in a central repo with shared checks, and in a base-branch `.preci.yml` that changed
//! with a pull. None of them runs before a person approved that set of commands with
//! `preci approve policy`. A set that only lost commands needs no new approval.
//!
//! In a repo without an org, the `.preci.yml` that the checkout already has when preci first sees the
//! repo is the baseline: it is recorded without a question, and only later changes ask. Commands in
//! the working copy, those detected in it and those in a repo without any remote are the developer's
//! own and need no approval.
//!
//! What only the remote's default branch has is in no checkout yet, so it always asks, the first time
//! too. That holds for its `.preci.yml` and for its workflows.
//!
//! What a person approved for a central repo holds in every repo on this computer that shares its
//! checks, and for no other central repo.
//!
//! `<config dir>/preci/trusted-commands.json` holds every approved set under the hash of its
//! content. An entry whose content does not match its hash counts for nothing. The file is not
//! tamper-proof: whoever can write it can also recompute a hash. What it keeps out is an agent
//! that goes through preci, because approving needs a person (see [`crate::cmd::approve`]).
//!
//! A person can let agents approve commands too (see [`crate::agent_yes`]). What an agent approved
//! is in a file of its own and counts beside these sets. It never counts where an org has a say, and
//! never for a command that is not named in [`agent_may`] and that no person approved.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use preci_client::state::{Saved, lock, read_json, state_dir};
use preci_core::config::{CheckDef, Config, EvalSpec, Trigger, Where};
use preci_core::git::Repo;
use preci_core::hash::canonical_hash;
use preci_core::repo_name::RepoName;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::given::Via;
use crate::resolve::Resolved;

/// Commands of the approved config that need a person's consent.
#[derive(Debug, Clone)]
pub struct Source {
    pub commands: Vec<Command>,
    /// Where it comes from, as shown to the person.
    pub from: String,
    pub own: Own,
    /// The central repo they are from. An approval then counts for all repos that share it.
    pub shared: Option<RepoName>,
}

/// Which commands of a [`Source`] the person already has in the own checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Own {
    /// None that would matter: all of them ask.
    Nothing,
    /// These need no question as long as nothing was recorded for this repo. They are recorded then.
    AtFirst(Vec<Command>),
    /// These never need one.
    Always(Vec<Command>),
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
    /// This is no command, but the name of a variable that all of them get on a clean copy: an entry
    /// of `pass_env`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passes: Option<String>,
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
        if let Some(name) = &self.passes {
            let name = quoted(name);
            return format!(
                "your variable {name}, for `setup` and every check that runs on a clean copy"
            );
        }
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
        // Some that only look blank are still in there.
        crate::given::harmless(&format!("{text:?}"))
    }
}

/// Add what `more` has beyond `all`, so that two equal ones in one list stay two.
pub(crate) fn add_missing(all: &mut Vec<Command>, more: &[Command]) {
    let mut spare = all.clone();
    for command in more {
        match spare.iter().position(|c| c == command) {
            Some(i) => drop(spare.remove(i)),
            None => all.push(command.clone()),
        }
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
/// left to hosted CI. With them the variables of the shell that they get. Sorted, so that only their content counts.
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
    let passed = config.pass_env.iter().map(|name| Command {
        passes: Some(name.clone()),
        ..setup_command(&[])
    });
    let mut all: Vec<Command> = setup.chain(checks).chain(passed).collect();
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
        passes: None,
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
        passes: None,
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
    pub(crate) known: Vec<bool>,
    /// What the newest approval had and nothing asked now is.
    pub(crate) gone: Vec<Command>,
    /// Those of `commands` and of `gone` that only an agent approved.
    pub(crate) agents_only: Vec<Command>,
    /// A person said no to one of them, so no agent's yes counts.
    pub(crate) said_no: bool,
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

    /// Whether a person said no to one of them when preci asked.
    pub(crate) fn said_no(&self) -> bool {
        self.sets.iter().any(|set| set.said_no)
    }

    /// Why nothing ran, for a person or an agent. Ends with the command to run.
    pub fn message(&self) -> String {
        self.message_for(false)
    }

    /// [`Pending::message`] where `agents_may` approve the commands themselves.
    pub fn message_for(&self, agents_may: bool) -> String {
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
        text.push_str(match (self.said_no(), agents_may) {
            (true, _) => {
                "A person said no to one of them when preci asked, so no agent can approve them, and what an agent approved of them does not count. In Claude Code, call the MCP tool preci_waiting: they are asked there. Everywhere else, they run this in a terminal: preci approve policy"
            }
            (false, false) => {
                "An agent can't approve them, a person has to say yes. A person can change that with `preci approve agents on`. In Claude Code, call the MCP tool preci_waiting: they are asked there. Everywhere else, they run this in a terminal: preci approve policy"
            }
            (false, true) => {
                "A person lets agents approve check commands here. Call the MCP tool preci_approve_commands, or see all of them and how to approve with: preci approve policy"
            }
        });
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
    /// By repo, when this computer first saw its checks wait for a person, in seconds since 1970.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    waiting_since: BTreeMap<String, i64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    commands: Vec<Command>,
    how: How,
    at: String,
    /// The commit of the default branch whose checks these are. Without one the set can't be run
    /// again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    /// How the person said yes. Older approvals don't have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    via: Option<Via>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// A person said yes.
    Person,
    /// What the checkout had when preci first saw a repo without an org.
    Baseline,
}

fn trust_file() -> Result<PathBuf> {
    let dir = state_dir().ok_or_else(|| {
        anyhow!("this account has no config folder, so approvals can't be saved. Set HOME (APPDATA on Windows), then run `preci doctor`")
    })?;
    Ok(dir.join("trusted-commands.json"))
}

/// A repo is its `.git` folder, which all its worktrees share.
pub(crate) fn repo_key(repo: &Repo) -> String {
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
    /// Only what an agent approved makes it so.
    ApprovedByAgent,
    /// Nothing was ever recorded for this repo, and the checkout has all of them.
    FirstSight,
    /// The commands to record as the baseline, if this is the first time, so that what waits now
    /// still asks once it is in the checkout.
    Pending(PendingSet, Option<Vec<Command>>),
}

/// The entries whose content fits their hash.
fn valid(entries: Option<&BTreeMap<String, Value>>) -> Vec<Entry> {
    let entries = entries.into_iter().flatten();
    entries
        .filter_map(|(hash, value)| {
            let entry: Entry = serde_json::from_value(value.clone()).ok()?;
            (canonical_hash(&entry.commands) == *hash).then_some(entry)
        })
        .collect()
}

/// When, how many commands and how, for each approval that counts in `repo`.
pub(crate) fn given(repo: &Repo, shared: Option<&RepoName>) -> Vec<(String, usize, Via)> {
    let Ok(Saved::Found(file)) = trust_file().map(|path| read_json::<TrustFile>(&path)) else {
        return Vec::new();
    };
    let keys = [
        Some(key_of(repo, None)),
        shared.map(|s| key_of(repo, Some(s))),
    ];
    keys.into_iter()
        .flatten()
        .flat_map(|key| valid(file.repos.get(&key)))
        .filter_map(|entry| Some((entry.at, entry.commands.len(), entry.via?)))
        .collect()
}

/// Whether an agent may approve `command`, where a person lets agents approve. Every field is named
/// here, so that a new one does not compile until somebody has decided about it. An eval spends
/// money, a build host is another computer, and a name of `pass_env` hands out a variable of the
/// person.
fn agent_may(command: &Command) -> bool {
    let Command {
        run: _,
        shell: _,
        cwd: _,
        env: _,
        fix: _,
        report: _,
        eval,
        host,
        host_needs,
        passes,
    } = command;
    eval.is_none() && !host && host_needs.is_none() && passes.is_none()
}

/// Whether one set that a person approved has all of `asked` that no agent may approve.
fn person_saw_the_rest(person: &[Vec<Command>], asked: &[&Command]) -> bool {
    let theirs: Vec<&Command> = asked.iter().copied().filter(|c| !agent_may(c)).collect();
    theirs.is_empty()
        || person
            .iter()
            .any(|set| matched(set, &theirs).iter().all(|m| *m))
}

/// The sets that a person approved for what comes from `shared`, a first baseline among them.
fn person_sets(repo: &Repo, shared: Option<&RepoName>) -> Vec<Vec<Command>> {
    let file = trust_file().ok().map(|path| read_json::<TrustFile>(&path));
    let file = match file {
        Some(Saved::Found(file)) => file,
        _ => TrustFile::default(),
    };
    let sets = file.repos.get(&key_of(repo, shared));
    valid(sets).into_iter().map(|e| e.commands).collect()
}

/// Whether a no to `refused` is also one to `asked`: the same words in the same folder. An added
/// `--`, variable or report makes no other command of it. This is narrower than what marks a
/// command as changed in the question, by which `cargo test` would be `cargo clippy` too.
fn a_no_binds(refused: &Command, asked: &Command) -> bool {
    let words = |c: &Command| -> Vec<String> {
        let all = c.run.iter().flat_map(|w| w.split_whitespace());
        all.filter(|w| *w != "--").map(String::from).collect()
    };
    // By the text, as `web/`, `./web` and `Web` for `web`: the folder need not exist here.
    let folder = |c: &Command| -> Vec<String> {
        let mut parts: Vec<String> = Vec::new();
        for part in c.cwd.as_deref().unwrap_or_default().split(['/', '\\']) {
            match part {
                "" | "." => {}
                ".." if parts.last().is_some_and(|last| last != "..") => {
                    parts.pop();
                }
                _ => parts.push(part.to_lowercase()),
            }
        }
        parts
    };
    refused == asked || (words(refused) == words(asked) && folder(refused) == folder(asked))
}

/// Whether one of `asked` from `shared` is bound by a no to `refused`. What a person approved is
/// not.
pub(crate) fn said_no(
    repo: &Repo,
    shared: Option<&RepoName>,
    refused: &[Command],
    asked: &[&Command],
) -> bool {
    let bound: Vec<&Command> = asked
        .iter()
        .copied()
        .filter(|c| refused.iter().any(|no| a_no_binds(no, c)))
        .collect();
    if bound.is_empty() {
        return false;
    }
    let person = person_sets(repo, shared);
    let approved = |c: &&Command| person.iter().any(|set| matched(set, &[*c])[0]);
    !bound.iter().all(approved)
}

/// Why only a person may approve `set`, or `None` when an agent may too, where a person allowed it.
pub(crate) fn person_only(repo: &Repo, r: &Resolved, set: &PendingSet) -> Option<&'static str> {
    if crate::resolve::org_may_have_a_say(repo, r) {
        return Some("an org has a say in this repo, or may have");
    }
    let PendingSet {
        commands,
        from: _,
        shared,
        known: _,
        gone: _,
        agents_only: _,
        said_no,
    } = set;
    if *said_no {
        return Some("the person said no to one of them when preci asked");
    }
    let person = person_sets(repo, shared.as_ref());
    let asked: Vec<&Command> = commands.iter().collect();
    (!person_saw_the_rest(&person, &asked)).then_some(
        "an eval, which spends money, a command for a build host or a name in `pass_env` is new among them",
    )
}

fn standing(repo: &Repo, source: &Source, r: &Resolved) -> Result<Standing> {
    let commands = &source.commands;
    // Nothing to ask about, as with shared checks that only switch one off.
    if commands.is_empty() {
        return Ok(Standing::Approved);
    }
    let own: &[Command] = match &source.own {
        Own::Nothing => &[],
        Own::AtFirst(own) | Own::Always(own) => own,
    };
    let always = matches!(source.own, Own::Always(_));
    let in_own = |set: &[Command]| {
        let asked: Vec<&Command> = set.iter().collect();
        matched(own, &asked).iter().all(|m| *m)
    };
    if always && in_own(commands) {
        return Ok(Standing::Approved);
    }
    let (file, damaged) = match read_json::<TrustFile>(&trust_file()?) {
        Saved::Found(file) => (file, false),
        Saved::Missing => (TrustFile::default(), false),
        Saved::Damaged => (TrustFile::default(), true),
    };
    let entries = file.repos.get(&key_of(repo, source.shared.as_ref()));
    let first = entries.is_none()
        && matches!(source.own, Own::AtFirst(_))
        && !damaged
        && !file.lost_entries;
    if first && in_own(commands) {
        return Ok(Standing::FirstSight);
    }
    let valid = valid(entries);
    let agents = crate::agent_yes::sets(repo, source.shared.as_ref());
    let by_person = valid.iter().map(|e| (&e.at, &e.commands));
    let by_agent = agents.iter().map(|(at, commands)| (at, commands));
    let newest = by_person
        .chain(by_agent)
        .max_by_key(|(at, _)| (*at).clone());
    let newest = newest.map_or_else(Vec::new, |(_, commands)| commands.clone());
    let valid: Vec<Vec<Command>> = valid.into_iter().map(|e| e.commands).collect();
    // One set has to have them all: a person saw those together.
    let asked: Vec<&Command> = commands.iter().collect();
    let own_has = match always || first {
        true => matched(own, &asked),
        false => vec![false; asked.len()],
    };
    // What the checkout doesn't cover has to come from one set: a person saw those together.
    let rest: Vec<&Command> = asked
        .iter()
        .zip(&own_has)
        .filter_map(|(c, own)| (!own).then_some(*c))
        .collect();
    let with = |set: &[Command]| -> Vec<bool> {
        let mut found = matched(set, &rest).into_iter();
        let one = |own: &bool| *own || found.next() == Some(true);
        own_has.iter().map(one).collect()
    };
    let has_all = |set: &Vec<Command>| with(set).iter().all(|m| *m);
    if valid.iter().any(has_all) {
        return Ok(Standing::Approved);
    }
    let agents: Vec<Vec<Command>> = agents.into_iter().map(|(_, commands)| commands).collect();
    // A no of a person beats what an agent approved, also what it approved before or meanwhile.
    let refused = crate::agent_yes::refused(repo);
    let said_no = said_no(repo, source.shared.as_ref(), &refused, &rest);
    if !said_no
        && agents.iter().any(has_all)
        && person_saw_the_rest(&valid, &rest)
        && !crate::resolve::org_may_have_a_say(repo, r)
    {
        return Ok(Standing::ApprovedByAgent);
    }
    // For the mark on new ones only. The same command from two approvals counts once.
    let mut seen: Vec<Command> = Vec::new();
    for set in valid.iter().chain(&agents) {
        add_missing(&mut seen, set);
    }
    let known = with(&seen);
    let still = |old: &Command| asked.iter().any(|new| old.covers(new));
    let gone: Vec<Command> = newest.into_iter().filter(|old| !still(old)).collect();
    let in_any = |sets: &[Vec<Command>], c: &Command| sets.iter().any(|set| matched(set, &[c])[0]);
    let by_an_agent_only = |c: &&Command| in_any(&agents, c) && !in_any(&valid, c);
    let agents_only = commands.iter().chain(&gone).filter(by_an_agent_only);
    let agents_only = agents_only.cloned().collect();
    let set = PendingSet {
        commands: commands.clone(),
        from: source.from.clone(),
        shared: source.shared.clone(),
        known,
        gone,
        agents_only,
        said_no,
    };
    Ok(Standing::Pending(set, first.then(|| own.to_vec())))
}

/// The commands that wait for a person. Reads only.
pub fn pending(repo: &Repo, r: &Resolved) -> Result<Option<Pending>> {
    look(repo, r, false, false)
}

/// [`pending`] for a caller that is about to run the commands: records the baseline.
pub fn gate(repo: &Repo, r: &Resolved) -> Result<Option<Pending>> {
    look(repo, r, true, true)
}

fn look(repo: &Repo, r: &Resolved, about_to_run: bool, note: bool) -> Result<Option<Pending>> {
    let mut waiting = Pending::default();
    let mut by_agent = false;
    for source in &r.sources {
        match standing(repo, source, r)? {
            Standing::Pending(set, baseline) => {
                waiting.sets.push(set);
                if let Some(own) = baseline.filter(|_| about_to_run) {
                    let commit = crate::resolve::main_commits(repo)?.1;
                    let _ = record(repo, None, own, How::Baseline, commit, None);
                }
            }
            Standing::FirstSight if about_to_run => {
                // Without a place to write, the next run sees this repo for the first time again.
                let commit = crate::resolve::main_commits(repo)?.0;
                let _ = record(
                    repo,
                    None,
                    source.commands.clone(),
                    How::Baseline,
                    commit,
                    None,
                );
            }
            Standing::ApprovedByAgent => by_agent = true,
            Standing::Approved | Standing::FirstSight => {}
        }
    }
    if waiting.sets.is_empty() && note && r.org.is_none() {
        // Without a place to write, the set stays the one from before.
        // For a test: an `undo` that comes while a run is on its way.
        if cfg!(debug_assertions) && std::env::var_os("PRECI_TEST_UNDO_BEFORE_NOTE").is_some() {
            let _ = crate::agent_yes::take_back(repo, None);
        }
        // What only an agent approved must not become a set of this file. By what was read above:
        // the agent's yes may be gone by now.
        let _ = note_approved(repo, r, !by_agent);
    }
    Ok((!waiting.sets.is_empty()).then_some(waiting))
}

/// Nothing waits. So what the default branch has now counts, and is the set that stands in for
/// later changes, which needs no yes; a set only moves forward. The seven days of the next change
/// that waits start over.
fn note_approved(repo: &Repo, r: &Resolved, a_persons: bool) -> Result<()> {
    let path = trust_file()?;
    let key = repo_key(repo);
    // A file that isn't the one of the newest commit says nothing about that commit.
    let own = r
        .sources
        .iter()
        .find(|s| s.shared.is_none() && matches!(s.own, Own::AtFirst(_)))
        .filter(|_| r.broken.is_none());
    let note = own.zip(crate::resolve::main_commits(repo)?.0);
    let noted = |file: &TrustFile| {
        let Some((source, commit)) = &note else {
            return true;
        };
        let sets = file.repos.get(&key);
        sets.is_none_or(|sets| {
            let set = sets.get(&canonical_hash(&source.commands));
            set.is_some_and(|set| set["commit"].as_str() == Some(commit))
        })
    };
    match read_json::<TrustFile>(&path) {
        Saved::Found(file) if file.waiting_since.contains_key(&key) || !noted(&file) => {}
        _ => return Ok(()),
    }
    let _lock = lock(&path)?;
    let Saved::Found(mut file) = read_json::<TrustFile>(&path) else {
        return Ok(());
    };
    file.waiting_since.remove(&key);
    if a_persons
        && !noted(&file)
        && let Some((source, commit)) = &note
        // With a mistake in its file, the checks here are another one's, not that commit's.
        && crate::resolve::reads_whole(repo, commit)
        && let Some(sets) = file.repos.get_mut(&key)
        && let Some(last) = newest(repo, sets)?
        && crate::resolve::contains(repo, commit, &last)?
    {
        let hash = canonical_hash(&source.commands);
        let before = sets.get(&hash).cloned();
        let before = before.and_then(|set| serde_json::from_value::<Entry>(set).ok());
        let entry = Entry {
            commands: source.commands.clone(),
            how: before.as_ref().map_or(How::Baseline, |set| set.how),
            at: now_text(),
            commit: Some(commit.clone()),
            via: before.and_then(|set| set.via),
        };
        sets.insert(hash, serde_json::to_value(entry)?);
    }
    Ok(preci_core::atomic::write(
        &path,
        serde_json::to_vec_pretty(&file)?,
    )?)
}

pub(crate) fn now_text() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// What may run while something waits for a person.
pub enum Admission {
    /// Nothing waits.
    All,
    /// The checks that were approved earlier run instead, all of them as they were: this.
    Earlier(Box<Resolved>),
    /// Nothing can run.
    Nothing(Pending),
}

/// The command that approves what waits.
pub const APPROVE: &str = "preci approve policy";

/// How long the earlier checks stand in for the newer ones.
const EARLIER_FOR: i64 = 7 * 24 * 60 * 60;

/// [`gate`] for a caller that can run the checks approved earlier, for a push or a pull request.
pub fn admit(repo: &Repo, r: &Resolved, trigger: Trigger) -> Result<Admission> {
    decide(repo, r, gate(repo, r)?, trigger, true)
}

/// [`admit`] for the Stop hook, which runs at the end of each turn: it leaves the note about the
/// set approved last to whoever runs or pushes, because asking for the newest commit takes gits.
pub fn admit_at_stop(repo: &Repo, r: &Resolved) -> Result<Admission> {
    decide(repo, r, look(repo, r, true, false)?, Trigger::Push, true)
}

/// [`admit`] for a caller that only tells. Reads only.
pub fn admission(repo: &Repo, r: &Resolved) -> Result<Admission> {
    decide(repo, r, pending(repo, r)?, Trigger::Push, false)
}

fn decide(
    repo: &Repo,
    r: &Resolved,
    waiting: Option<Pending>,
    trigger: Trigger,
    about_to_run: bool,
) -> Result<Admission> {
    let Some(waiting) = waiting else {
        return Ok(Admission::All);
    };
    Ok(match earlier(repo, r, &waiting, trigger, about_to_run)? {
        Some(earlier) => Admission::Earlier(Box::new(earlier)),
        None => Admission::Nothing(waiting),
    })
}

/// The last set that may run while `waiting` waits, resolved as a whole. `None` holds everything:
/// for an org's or shared checks, after [`EARLIER_FOR`], and when there is no such set.
fn earlier(
    repo: &Repo,
    r: &Resolved,
    waiting: &Pending,
    trigger: Trigger,
    about_to_run: bool,
) -> Result<Option<Resolved>> {
    if r.org.is_some() || waiting.sets.iter().any(|set| set.shared.is_some()) {
        return Ok(None);
    }
    // An address that nobody agreed to: nothing goes on without what it names.
    if !crate::resolve::held_addresses(repo)?.is_empty() {
        return Ok(None);
    }
    let path = trust_file()?;
    let Saved::Found(file) = read_json::<TrustFile>(&path) else {
        return Ok(None);
    };
    let key = repo_key(repo);
    let commit = match file.repos.get(&key) {
        Some(sets) => newest(repo, sets)?,
        None => None,
    };
    let Some(commit) = commit else {
        return Ok(None);
    };
    let now = crate::shared::now();
    match file.waiting_since.get(&key) {
        // Also a time that is still to come: nobody knows how long this has waited.
        Some(&since) if since > now || now - since >= EARLIER_FOR => return Ok(None),
        Some(_) => {}
        // Without a place to write, the seven days start again the next time.
        None if about_to_run => {
            let _ = note_waiting(&path, key, now);
        }
        None => {}
    }
    let Some(mut earlier) = crate::resolve::resolve_at(repo, &commit)? else {
        return Ok(None);
    };
    // A set without checks would let everything through, and one that lacks its shared checks some.
    if earlier.config.checks.is_empty() || earlier.shared_missing.is_some() {
        return Ok(None);
    }
    // A set that doesn't run for this would let it go unchecked, while the checks that count now ask
    // for it.
    let runs = |c: &Config| c.triggers.contains(&trigger);
    if runs(&r.config) && !r.config.checks.is_empty() && !runs(&earlier.config) {
        return Ok(None);
    }
    // Shared checks count as they are now, and they may wait themselves.
    if pending(repo, &earlier)?.is_some() {
        return Ok(None);
    }
    earlier.held_back(repo, &r.config, waiting.said_no());
    // What the newer file says about addresses is still true.
    for line in &r.addresses {
        if !earlier.addresses.contains(line) {
            earlier.addresses.push(line.clone());
        }
    }
    Ok(Some(earlier))
}

/// The commit of the set whose commit comes last on the default branch. `None` when a set can't be
/// read, or when their commits don't all lie on one line of its history.
fn newest(repo: &Repo, sets: &BTreeMap<String, Value>) -> Result<Option<String>> {
    let entries = sets.iter().map(|(hash, value)| {
        let entry: Entry = serde_json::from_value(value.clone()).ok()?;
        (canonical_hash(&entry.commands) == *hash).then_some(entry)
    });
    let Some(entries) = entries.collect::<Option<Vec<Entry>>>() else {
        return Ok(None);
    };
    // A set from before commits were noted: it holds, until a person has approved since.
    let approved = |e: &&Entry| e.how == How::Person && e.commit.is_some();
    let since = entries.iter().filter(approved).map(|e| &e.at).max();
    let lost = |e: &Entry| e.commit.is_none() && since.is_none_or(|since| e.at >= *since);
    if entries.iter().any(lost) {
        return Ok(None);
    }
    let mut newest: Option<&String> = None;
    for commit in entries.iter().filter_map(|e| e.commit.as_ref()) {
        if !crate::resolve::is_on_main(repo, commit) {
            return Ok(None);
        }
        newest = match newest {
            Some(last) if crate::resolve::contains(repo, commit, last)? => Some(commit),
            Some(last) if !crate::resolve::contains(repo, last, commit)? => return Ok(None),
            Some(last) => Some(last),
            None => Some(commit),
        };
    }
    // Comparable in pairs, in any order.
    let Some(newest) = newest else {
        return Ok(None);
    };
    for commit in entries.iter().filter_map(|e| e.commit.as_ref()) {
        if !crate::resolve::contains(repo, newest, commit)? {
            return Ok(None);
        }
    }
    Ok(Some(newest.clone()))
}

fn note_waiting(path: &Path, key: String, now: i64) -> Result<()> {
    let _lock = lock(path)?;
    let Saved::Found(mut file) = read_json::<TrustFile>(path) else {
        return Ok(());
    };
    file.waiting_since.entry(key).or_insert(now);
    Ok(preci_core::atomic::write(
        path,
        serde_json::to_vec_pretty(&file)?,
    )?)
}

impl Admission {
    /// What runs before the approval.
    pub fn until_then(&self) -> String {
        until_then(matches!(self, Admission::Nothing(_)))
    }
}

/// See [`Admission::until_then`].
pub fn until_then(nothing_runs: bool) -> String {
    match nothing_runs {
        true => "Until then nothing runs.".to_string(),
        false => "Until then the checks that were approved earlier run.".to_string(),
    }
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
/// [`How::Person`], after the person said yes.
pub(crate) fn record(
    repo: &Repo,
    shared: Option<&RepoName>,
    commands: Vec<Command>,
    how: How,
    commit: Option<String>,
    via: Option<Via>,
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
    // A person on the newest commit decides which line of history counts.
    if how == How::Person
        && let Some(new) = &commit
        && shared.is_none()
        && crate::resolve::main_commits(repo)?.0.as_ref() == Some(new)
    {
        sets.retain(|_, set| {
            set["commit"].as_str().is_none_or(|c| {
                // Unknown keeps the set, which holds more, not less.
                crate::resolve::contains(repo, new, c).unwrap_or(true)
                    || crate::resolve::contains(repo, c, new).unwrap_or(true)
            })
        });
    }
    let at = now_text();
    let hash = canonical_hash(&commands);
    // Approving the same commands while an older commit is what is known doesn't move the set back.
    let before = sets.get(&hash).and_then(|v| v["commit"].as_str());
    let commit = match (before, commit) {
        (Some(before), Some(new)) if crate::resolve::contains(repo, before, &new)? => {
            Some(before.to_string())
        }
        (_, new) => new,
    };
    let entry = Entry {
        commands,
        how,
        at,
        commit,
        via,
    };
    sets.insert(hash, serde_json::to_value(entry)?);
    if how == How::Person && shared.is_none() {
        file.waiting_since.remove(&repo_key(repo));
    }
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

    /// Each name is asked about by itself. The commands stay approved, and so does a set without it.
    #[test]
    fn a_name_in_pass_env_is_approved_like_a_command() {
        let checks = "setup: [npm ci]\nchecks: { a: { run: [x, y] } }";
        let without = commands(checks);
        let with = commands(&format!("pass_env: [NPM_TOKEN, B]\n{checks}"));
        assert!(without.iter().all(|c| with.contains(c)));
        let new: Vec<&Command> = with.iter().filter(|c| !without.contains(c)).collect();
        let names: Vec<&str> = new.iter().filter_map(|c| c.passes.as_deref()).collect();
        assert_eq!(names, ["B", "NPM_TOKEN"]);
        assert_eq!(new.len(), 2);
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
    fn a_no_binds_the_same_folder_however_it_is_written() {
        let at = |cwd: Option<&str>| {
            let mut command = commands("checks: { a: { run: [x, y] } }").remove(0);
            command.cwd = cwd.map(String::from);
            command
        };
        for same in [Some("."), Some("./"), Some(""), Some("web/..")] {
            assert!(a_no_binds(&at(None), &at(same)), "{same:?}");
        }
        for same in ["web/", "./web", "web/.", ".\\web", "Web", "a/../web"] {
            assert!(a_no_binds(&at(Some("web")), &at(Some(same))), "{same}");
        }
        for other in [None, Some("web2"), Some("web/a"), Some("../web")] {
            assert!(!a_no_binds(&at(Some("web")), &at(other)), "{other:?}");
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
            report: None,
            eval: None,
            host: false,
            host_needs: None,
            passes: None,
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
            gone: Vec::new(),
            agents_only: Vec::new(),
            said_no: false,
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
                passes: None,
            })
            .collect();
        let mut known = vec![true; 200];
        known[199] = false;
        let p = Pending {
            sets: vec![PendingSet {
                commands,
                from: "x".into(),
                shared: None,
                known,
                gone: Vec::new(),
                agents_only: Vec::new(),
                said_no: false,
            }],
        };
        let text = p.message();
        assert!(text.len() < 1600, "{}", text.len());
        assert!(text.contains("(new) tool argument-199"), "{text}");
        assert!(text.contains("more\n"), "{text}");
        assert!(text.ends_with("preci approve policy"), "{text}");
    }
}
