//! `preci approve <run>[:<rule>]`: a person accepts the guard flags of a run.
//! `preci approve policy`: a person accepts the commands of the org policy or of a changed base
//! `.preci.yml` (see [`crate::trust`]).
//!
//! Only a human at a terminal can do this. preci checks that both stdin and stdout are
//! terminals, then talks to the controlling terminal directly (`/dev/tty` on Unix, `CONOUT$` and
//! `CONIN$` on Windows): the random five-word code is written there and the answer is read from
//! there, so the code never goes through a pipe an agent could have captured. A match writes
//! `<state>/approvals/<input_hash>.json`, and the next run with the same inputs reports those
//! flags as `⚠ approved by human` instead of blocking.
//!
//! Threat model: the terminal plus the typed code is the whole barrier. It stops an agent that
//! runs commands through a tool channel (no terminal, nothing to read the code from). It does
//! not stop a local user, or an agent with its own pseudo-terminal, who can also write the
//! approval file by hand; the file is not tamper-proof (design spec §7.3, DECISIONS.md).
//!
//! The run is validated before the terminal check, so a typo in the run id gets its own
//! message instead of the "needs a human" one.
//!
//! Test hook (debug builds only, R7): when `PRECI_TEST_APPROVE_CODE` is set, the terminal check
//! is skipped, that value is used as the code, and it is also used as the typed answer. Release
//! builds do not read the variable at all.

use std::io::{BufRead, IsTerminal, Write};

use clap::Args;
use preci_core::report::{GuardFlag, GuardRule};

use super::store::{Store, fail};
use crate::approvals::{parse_rule, rule_name};

#[derive(Args, Debug)]
pub struct ApproveArgs {
    /// The run to approve, such as `r_1a2b3c4d`, or `r_1a2b3c4d:skip-marker-added` for one rule.
    /// `policy` approves the commands that came with shared checks, the org policy or a `git pull`.
    pub run: String,
}

/// Words the code is drawn from. 64 of them, [`CODE_WORDS`] per code: easy to read aloud and to type.
const CODE_WORDS: usize = 5;
const WORDS: [&str; 64] = [
    "amber", "anchor", "apple", "arrow", "badge", "basil", "beacon", "birch", "bridge", "cactus",
    "candle", "canyon", "cedar", "cloud", "clover", "comet", "coral", "daisy", "delta", "ember",
    "falcon", "fern", "flint", "forest", "garnet", "glacier", "harbor", "hazel", "indigo",
    "island", "jasper", "juniper", "kettle", "lantern", "lemon", "lotus", "maple", "meadow",
    "mango", "nectar", "oasis", "olive", "orchid", "pebble", "pepper", "quartz", "raven", "river",
    "saddle", "sage", "sierra", "spruce", "tulip", "umber", "valley", "velvet", "violet", "willow",
    "winter", "yarrow", "zephyr", "ripple", "ginger", "marble",
];

/// What `preci approve` is given to approve commands instead of a run.
const POLICY: &str = "policy";

pub fn approve(args: ApproveArgs) -> i32 {
    if args.run == POLICY {
        return approve_policy();
    }
    let (run, rule) = match split_spec(&args.run) {
        Ok(parts) => parts,
        Err(message) => return fail(message),
    };

    // Validate the run first, so each mistake gets its own message.
    let store = match Store::open(false) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let report = match store.report(Some(&run)) {
        Ok(r) => r,
        Err(code) => return code,
    };
    let flags: Vec<GuardFlag> = report
        .guard
        .iter()
        .filter(|f| rule.is_none_or(|r| f.rule == r))
        .cloned()
        .collect();
    if flags.is_empty() {
        return fail(match rule {
            Some(r) => format!(
                "run {run} has no `{}` guard flag, so there is nothing to approve. Run `preci explain {run}` to see what it flagged.",
                rule_name(r)
            ),
            None => format!(
                "run {run} has no guard flags, so there is nothing to approve. Run `preci digest {run}` to see how it went."
            ),
        });
    }
    let Some(input_hash) = store
        .meta(&run)
        .and_then(|m| m.get("input_hash")?.as_str().map(String::from))
    else {
        return fail(format!(
            "run {run} did not record its inputs, so an approval cannot be tied to it. Run `preci run` to make a fresh run, then approve that one."
        ));
    };

    if let Err(code) = person_agrees(&Asks::approve(&args.run), &|code| {
        prompt_text(&run, &flags, code)
    }) {
        return code;
    }
    match crate::approvals::save(&store.paths, &input_hash, &run, &flags) {
        Ok(_) => {
            println!(
                "approved {} flag{} for run {run}. Run `preci run` to check.",
                flags.len(),
                if flags.len() == 1 { "" } else { "s" }
            );
            0
        }
        Err(e) => fail(format!("{e:#}. Run `preci doctor`.")),
    }
}

/// Approve the commands that wait in this repo.
fn approve_policy() -> i32 {
    // An agent that got itself a terminal still says who it is.
    if agent_started_this() {
        return Asks::approve(POLICY).refuse();
    }
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => return fail(super::NOT_A_REPO.trim_start_matches("preci: ")),
        Err(e) => return fail(format!("{e:#}. Run `preci doctor`.")),
    };
    let allowed = match approve_addresses(&repo) {
        Ok(allowed) => allowed,
        Err(code) => return code,
    };
    let replaced = match approve_replaced(&repo) {
        Ok(replaced) => replaced,
        Err(code) => return code,
    };
    let waiting = crate::resolve::resolve(&repo).and_then(|r| crate::trust::pending(&repo, &r));
    let waiting = match waiting {
        Ok(Some(waiting)) => waiting,
        Ok(None) if replaced || allowed => {
            println!("No other commands are waiting for approval. Run `preci run` to check.");
            return 0;
        }
        Ok(None) => {
            println!(
                "no commands are waiting for approval in this repo. Run `preci run` to check."
            );
            return 0;
        }
        Err(e) => return fail(format!("{e:#}")),
    };
    // Of what is shown now, also when the default branch moves while the person reads.
    let commit = crate::resolve::main_commits(&repo).0;
    let prompt = |code: &str| {
        let mut text = String::new();
        for set in &waiting.sets {
            text.push_str(&format!(
                "These commands come from {} and would run on this computer:\n",
                set.from
            ));
            for line in set.list() {
                text.push_str(&format!("  - {line}\n"));
            }
            text.push_str(&match &set.shared {
                None => "Approving covers exactly these, in this repo. If they change, preci asks again.\n".to_string(),
                Some(name) => format!(
                    "Approving covers exactly these, in every repo on this computer that shares the checks of {}. If they change, preci asks again.\n",
                    crate::shared::shown(name)
                ),
            });
        }
        text.push_str(&format!("To approve, type this code: {code}"));
        text
    };
    if let Err(code) = person_agrees(&Asks::approve(POLICY), &prompt) {
        return code;
    }
    // What was shown is what is recorded, even if the policy changed meanwhile.
    let n = waiting.count();
    for set in waiting.sets {
        let how = crate::trust::How::Person;
        let commit = commit.clone().filter(|_| set.shared.is_none());
        let shared = set.shared.as_ref();
        if let Err(e) = crate::trust::record(&repo, shared, set.commands, how, commit) {
            return fail(format!("{e:#}."));
        }
    }
    println!(
        "approved {} for this repo. Run `preci run` to check.",
        preci_core::report::count_of(n, "command")
    );
    0
}

/// Ask before preci contacts shared checks or a server that only the default branch names.
fn approve_addresses(repo: &preci_core::git::Repo) -> Result<bool, i32> {
    let held = crate::resolve::held_addresses(repo).map_err(|e| fail(format!("{e:#}.")))?;
    if held.is_empty() {
        return Ok(false);
    }
    let lines: String = held
        .iter()
        .map(|held| format!("  {}\n", held.asks()))
        .collect();
    person_agrees(&Asks::approve(POLICY), &|code| {
        format!(
            "The default branch names addresses that preci has not contacted from here:\n{lines}preci would fetch their checks and, for a server, send it results. To allow that, type this code: {code}"
        )
    })?;
    for held in held {
        let (shared, server) = match &held {
            crate::contacts::Held::Shared { new, .. } => (Some(new), None),
            crate::contacts::Held::Server { new, .. } => (None, Some(new.as_str())),
        };
        crate::contacts::record(repo, shared, server).map_err(|e| fail(format!("{e:#}.")))?;
    }
    Ok(true)
}

/// Ask about a central repo whose history is another one than before. Its new version counts only
/// after a person said so, also when its commands are the same: it can turn checks off.
fn approve_replaced(repo: &preci_core::git::Repo) -> Result<bool, i32> {
    let Ok(Some(name)) = crate::resolve::shared_of(repo) else {
        return Ok(false);
    };
    crate::shared::current_now(&name, repo);
    let Some(change) = crate::shared::replaced(&name) else {
        return Ok(false);
    };
    let shown = crate::shared::shown(&name);
    person_agrees(&Asks::approve(POLICY), &|code| {
        format!(
            "The history of {shown} is not the one this computer knows. Someone rewrote it, or another owner now has that name. Look at the repo before you go on.\n  in use: {}\n  now:    {}\nTo use the new version, type this code: {code}",
            change.from, change.to
        )
    })?;
    crate::shared::accept(&name, &change.to).map_err(|e| fail(format!("{e:#}")))?;
    println!(
        "the shared checks of {shown} are now those of {}.",
        change.to
    );
    Ok(true)
}

/// An environment variable of a coding agent is set, also where `CI` is.
pub(super) fn agent_started_this() -> bool {
    preci_core::agent::detect_now().is_some()
}

/// Show `prompt` and have a person type the code in it. `Err` is the exit code, after a message.
pub(super) fn person_agrees(asks: &Asks, prompt: &dyn Fn(&str) -> String) -> Result<(), i32> {
    if agent_started_this() {
        return Err(asks.refuse());
    }
    let agreed = match test_code() {
        Some(code) => {
            println!("{}", prompt(&code));
            code_matches(&code, &code)
        }
        None => ask_human(asks, prompt)?,
    };
    if agreed {
        return Ok(());
    }
    Err(fail(format!(
        "that was not the code, so nothing was approved. Run `{asks}` to try again."
    )))
}

/// The command that needs a person, for the messages that say so.
pub(super) struct Asks<'a> {
    pub command: &'a str,
    pub spec: &'a str,
}

impl std::fmt::Display for Asks<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.command, self.spec)
    }
}

impl<'a> Asks<'a> {
    fn approve(spec: &'a str) -> Self {
        Asks {
            command: "preci approve",
            spec,
        }
    }

    pub fn refuse(&self) -> i32 {
        match preci_core::agent::variable_now() {
            // It can also be a person who has the variable set for another reason.
            Some(name) => eprintln!(
                "{} needs a human at a terminal, and {name} is set, so a coding agent may have started this. An agent has to ask the user. If you are the user, open a terminal that no agent started, or unset {name} in yours, and run there: {self}",
                self.command
            ),
            None => eprintln!(
                "{} needs a human at a terminal — ask the user to run: {self}",
                self.command
            ),
        }
        1
    }
}

fn prompt_text(run: &str, flags: &[GuardFlag], code: &str) -> String {
    let mut text = format!("Guard flags in run {run}:\n");
    for f in flags {
        text.push_str(&format!("  - {} {}\n", rule_name(f.rule), f.message));
    }
    text.push_str("Approving lets these through for exactly this state of the repo; any further change cancels it.\n");
    text.push_str(&format!("To approve, type this code: {code}"));
    text
}

/// Show the code on the controlling terminal and read the answer from it. `Ok` says whether the
/// answer was right, `Err` is an exit code after a message was printed.
fn ask_human(asks: &Asks, prompt: &dyn Fn(&str) -> String) -> Result<bool, i32> {
    // Both ends must be terminals: with stdout piped, an agent could be reading this process.
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return Err(asks.refuse());
    }
    let Ok((mut out, mut input)) = open_tty() else {
        return Err(asks.refuse());
    };
    let code = generate_code().map_err(|e| {
        fail(format!(
            "could not get random numbers from the system ({e}), so no code can be made. Run `preci doctor`."
        ))
    })?;
    let asked = writeln!(out, "{}", prompt(&code))
        .and_then(|()| write!(out, "> "))
        .and_then(|()| out.flush());
    let mut line = String::new();
    let read = asked.and_then(|()| input.read_line(&mut line));
    if read.is_err() {
        return Err(fail(format!(
            "could not talk to the terminal. Run `{asks}` again from a normal terminal window."
        )));
    }
    Ok(code_matches(&code, &line))
}

type TtyIo = (Box<dyn Write>, Box<dyn BufRead>);

/// The controlling terminal, opened by name rather than through stdin/stdout.
fn open_tty() -> std::io::Result<TtyIo> {
    #[cfg(windows)]
    let (out_name, in_name) = ("CONOUT$", "CONIN$");
    #[cfg(not(windows))]
    let (out_name, in_name) = ("/dev/tty", "/dev/tty");
    let out = std::fs::OpenOptions::new().write(true).open(out_name)?;
    let input = std::fs::OpenOptions::new().read(true).open(in_name)?;
    Ok((Box::new(out), Box::new(std::io::BufReader::new(input))))
}

/// `r_1a2b3c4d` or `r_1a2b3c4d:skip-marker-added`.
fn split_spec(spec: &str) -> Result<(String, Option<GuardRule>), String> {
    let (run, rule) = match spec.split_once(':') {
        Some((run, rule)) => (run, Some(rule)),
        None => (spec, None),
    };
    if run.is_empty() {
        return Err("no run was named. Run `preci digest` to see the latest run's id.".into());
    }
    let rule = match rule {
        None => None,
        Some(name) => Some(parse_rule(name).ok_or_else(|| {
            format!(
                "`{name}` is not a guard rule preci knows. Run `preci explain {run}` to see the rules this run tripped."
            )
        })?),
    };
    Ok((run.to_string(), rule))
}

/// The code to use instead of a random one, from the test hook. Always `None` in release builds.
#[cfg(debug_assertions)]
fn test_code() -> Option<String> {
    std::env::var("PRECI_TEST_APPROVE_CODE")
        .ok()
        .filter(|v| !v.trim().is_empty())
}

#[cfg(not(debug_assertions))]
fn test_code() -> Option<String> {
    None
}

/// Five words from [`WORDS`], joined with `-`, chosen with the operating system's random
/// numbers. 64 words, so each byte of randomness maps to a word without bias.
fn generate_code() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; CODE_WORDS];
    getrandom::fill(&mut bytes)?;
    let words: Vec<&str> = bytes
        .iter()
        .map(|b| WORDS[usize::from(*b) % WORDS.len()])
        .collect();
    Ok(words.join("-"))
}

/// The typed answer matches the code, ignoring case, surrounding space, and `-` vs space.
fn code_matches(code: &str, answer: &str) -> bool {
    normalize(code) == normalize(answer) && !normalize(code).is_empty()
}

fn normalize(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c == '-')
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_five_listed_words() {
        for _ in 0..20 {
            let code = generate_code().unwrap();
            let words: Vec<&str> = code.split('-').collect();
            assert_eq!(words.len(), 5, "{code}");
            assert!(words.iter().all(|w| WORDS.contains(w)), "{code}");
        }
    }

    #[test]
    fn codes_differ_between_calls() {
        let codes: std::collections::HashSet<String> =
            (0..10).map(|_| generate_code().unwrap()).collect();
        assert!(codes.len() > 1);
    }

    #[test]
    fn the_word_list_has_no_duplicates() {
        let set: std::collections::HashSet<&str> = WORDS.iter().copied().collect();
        assert_eq!(set.len(), WORDS.len());
    }

    #[test]
    fn typed_answers_are_forgiving_but_exact() {
        assert!(code_matches(
            "amber-fern-delta-oasis",
            "amber-fern-delta-oasis\n"
        ));
        assert!(code_matches(
            "amber-fern-delta-oasis",
            "  Amber Fern  DELTA oasis \r\n"
        ));
        assert!(!code_matches("amber-fern-delta-oasis", "amber-fern-delta"));
        assert!(!code_matches("amber-fern-delta-oasis", ""));
        assert!(!code_matches("", ""));
    }

    #[test]
    fn specs_split_into_run_and_rule() {
        assert_eq!(split_spec("r_1").unwrap(), ("r_1".to_string(), None));
        assert_eq!(
            split_spec("r_1:skip-marker-added").unwrap(),
            ("r_1".to_string(), Some(GuardRule::SkipMarkerAdded))
        );
        assert!(
            split_spec("r_1:bogus")
                .unwrap_err()
                .contains("preci explain")
        );
        assert!(split_spec(":skip-marker-added").is_err());
    }
}
