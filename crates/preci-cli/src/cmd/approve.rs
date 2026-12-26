//! `preci approve <run>[:<rule>]`: a person accepts the guard flags of a run.
//! `preci approve policy`: a person accepts the commands of the org policy or of a changed base
//! `.preci.yml` (see [`crate::trust`]).
//!
//! Only a person can do this, unless a person allowed agents to approve check commands on this
//! computer (`preci approve agents on`, see [`super::agent_approve`]). Without that there are two
//! ways. Inside Claude Code the MCP tool `preci_approve` asks
//! them ([`super::in_harness`]). This command asks at a terminal: preci checks that both stdin and
//! stdout are terminals, then talks to the controlling terminal directly (`/dev/tty` on Unix, `CONOUT$` and
//! `CONIN$` on Windows): the random five-word code is written there and the answer is read from
//! there, so the code never goes through a pipe an agent could have captured. A match writes
//! `<state>/approvals/<input_hash>.json`, and the next run with the same inputs reports those
//! flags as `⚠ approved by human` instead of blocking.
//!
//! Threat model of the terminal: the terminal plus the typed code is the whole barrier. It stops an
//! agent that runs commands through a tool channel (no terminal, nothing to read the code from). It
//! does not stop a local user, or an agent with its own pseudo-terminal, who can also write the
//! approval file by hand; the file is not tamper-proof (design spec §7.3, DECISIONS.md).
//!
//! Threat model of the harness: the answer comes over a pipe, so the barrier is who holds the other
//! end. It stops an agent that calls the tool and says yes in words, a script of the agent that talks
//! to `preci mcp` and answers itself, a second agent that the first one starts, another text than
//! preci's, and an `Elicitation` hook that the agent adds (named in the text, or not approved). It
//! does not stop a program that is called `claude`, was started so that nobody is above it, and lies
//! about itself. That is about as much work as a pseudo-terminal, and both ways leave the same trace:
//! how each approval was given is recorded, `preci status` lists it, and the next run names it.
//!
//! The run is validated before the terminal check, so a typo in the run id gets its own
//! message instead of the "needs a person" one.
//!
//! Test hook (debug builds only, R7): when `PRECI_TEST_APPROVE_CODE` is set, the terminal check
//! is skipped, that value is used as the code, and it is also used as the typed answer. Release
//! builds do not read the variable at all.

use std::io::{BufRead, IsTerminal, Write};

use clap::Args;
use preci_core::git::Repo;
use preci_core::report::GuardRule;

use super::question::{POLICY, Question, of_run};
use super::store::{Store, fail};
use crate::approvals::parse_rule;
use crate::given::Via;

#[derive(Args, Debug)]
pub struct ApproveArgs {
    /// The run to approve, such as `r_1a2b3c4d`, or `r_1a2b3c4d:skip-marker-added` for one rule.
    /// `policy` approves the commands that came with shared checks, the org policy or a `git pull`.
    /// `agents` lets agents approve check commands, and `undo` takes back what an agent approved.
    #[arg(value_name = "WHAT")]
    pub run: String,
    /// After `agents`: `on` or `off`. After `undo`: the id of one approval, or nothing for all that
    /// agents gave in this repo.
    pub value: Option<String>,
    /// For an agent, after `policy`: the code that stands below the commands.
    #[arg(long)]
    pub code: Option<String>,
    /// For an agent, after `policy`: why, in one line. The user reads it.
    #[arg(long)]
    pub reason: Option<String>,
    /// With `agents`: in all repos on this computer, not only in this one.
    #[arg(long)]
    pub all_repos: bool,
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

const AGENTS: &str = "agents";
const UNDO: &str = "undo";

pub fn approve(args: ApproveArgs) -> i32 {
    let by_agent = args.code.is_some() || args.reason.is_some();
    let takes_value = matches!(args.run.as_str(), AGENTS | UNDO);
    if (args.all_repos && args.run != AGENTS) || (args.value.is_some() && !takes_value) {
        return fail(
            "that does not go with what you named, so nothing was done. --all-repos goes with `preci approve agents on`, and a second word with `preci approve agents` or `preci approve undo`",
        );
    }
    if by_agent && args.run != POLICY {
        return fail(
            "an agent can approve check commands only, with `preci approve policy`. Guard findings stay with a person, and so does everything else. Nothing was approved.",
        );
    }
    match args.run.as_str() {
        AGENTS => return super::agent_approve::switch(args.value.as_deref(), args.all_repos),
        UNDO => return super::agent_approve::undo(args.value.as_deref()),
        POLICY => return policy(args.code.as_deref(), args.reason.as_deref()),
        _ => {}
    }
    // Look for the run first, so each mistake gets its own message.
    if let Err(message) = split_spec(&args.run) {
        return fail(message);
    }
    let repo = match repo_here() {
        Ok(repo) => repo,
        Err(code) => return code,
    };
    let store = match Store::of(&repo) {
        Ok(store) => store,
        Err(message) => return fail(message),
    };
    match of_run(&args.run, &store) {
        Ok(question) => agree(&repo, question, &args.run),
        Err(message) => fail(message),
    }
}

/// `preci approve policy`: of a person at a terminal, or of an agent where a person allowed that.
fn policy(code: Option<&str>, reason: Option<&str>) -> i32 {
    let repo = super::open_repo().ok().flatten();
    let allowed = repo.filter(crate::agent_yes::is_on);
    let named = code.is_some() || reason.is_some();
    match allowed {
        Some(repo) if named || agent_started_this() || !at_a_terminal() => {
            super::agent_approve::policy(&repo, code, reason)
        }
        None if named => fail(
            "agents may not approve here, so nothing was approved. A person can turn that on with `preci approve agents on`",
        ),
        _ => approve_policy(),
    }
}

/// Whether a person could type a code. Debug builds let the test hook stand in for that.
fn at_a_terminal() -> bool {
    test_code().is_some() || (std::io::stdin().is_terminal() && std::io::stdout().is_terminal())
}

/// Approve what waits in this repo.
fn approve_policy() -> i32 {
    // An agent that got itself a terminal still says who it is.
    if agent_started_this() {
        return Asks::approve(POLICY).refuse();
    }
    let repo = match repo_here() {
        Ok(repo) => repo,
        Err(code) => return code,
    };
    let mut asked = false;
    loop {
        match Question::of_policy(&repo) {
            Ok(Some(question)) => {
                // An address or another history of the shared checks comes first. Commands can wait too.
                let more = !matches!(question, Question::Commands(..));
                let code = agree(&repo, question, POLICY);
                if code != 0 || !more {
                    return code;
                }
                asked = true;
            }
            Ok(None) => {
                println!(
                    "{} commands are waiting for approval{}. Run `preci run` to check.",
                    if asked { "No other" } else { "no" },
                    if asked { "" } else { " in this repo" }
                );
                return 0;
            }
            Err(e) => return fail(format!("{e:#}")),
        }
    }
}

pub(super) fn repo_here() -> Result<Repo, i32> {
    match super::open_repo() {
        Ok(Some(repo)) => Ok(repo),
        Ok(None) => Err(fail(super::NOT_A_REPO.trim_start_matches("preci: "))),
        Err(e) => Err(fail(super::with_doctor(&e))),
    }
}

/// Ask at the terminal. What was shown is what is recorded, even if it changed meanwhile.
fn agree(repo: &Repo, question: Question, spec: &str) -> i32 {
    let body = question.body(repo);
    let text = [
        vec![question.title()],
        body.into_iter().flat_map(|piece| piece.lines).collect(),
        question.covers(),
    ];
    let text = text.concat().join("\n");
    let prompt = |code: &str| format!("{text}\nTo approve, type this code: {code}");
    if let Err(code) = person_agrees(&Asks::approve(spec), &prompt) {
        return code;
    }
    match question.agree(repo, Via::default()) {
        Ok(said) => {
            println!("{said}");
            0
        }
        Err(e) => fail(format!("{e:#}")),
    }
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

const APPROVE: &str = "preci approve";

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
    pub(super) fn approve(spec: &'a str) -> Self {
        Asks {
            command: APPROVE,
            spec,
        }
    }

    /// How an agent gets the person asked without sending them to a terminal.
    fn for_agents(&self) -> String {
        // Only a person turns the switch, so there is nothing to ask them through the agent.
        if self.command != APPROVE || self.spec.starts_with(AGENTS) {
            return " An agent can't give it: ask the user to run it.".into();
        }
        let what = match self.spec {
            POLICY => String::new(),
            spec => format!(" with what=\"{spec}\""),
        };
        format!(
            " In Claude Code, call the MCP tool preci_waiting{what}, then preci_approve: the person is asked there. If those tools are missing, `preci add claude` connects them, after the person agreed to that."
        )
    }

    pub fn refuse(&self) -> i32 {
        match preci_core::agent::variable_now() {
            // It can also be a person who has the variable set for another reason.
            Some(name) => eprintln!(
                "{} needs a person's yes, and {name} is set, so a coding agent may have started this.{} If you are the person, open a terminal that no agent started, or unset {name} in yours, and run there: {self}",
                self.command,
                self.for_agents()
            ),
            None => eprintln!(
                "{} needs a person's yes.{} Everywhere else, a person runs this in a terminal of their own: {self}",
                self.command,
                self.for_agents()
            ),
        }
        1
    }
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
pub(super) fn split_spec(spec: &str) -> Result<(String, Option<GuardRule>), String> {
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
