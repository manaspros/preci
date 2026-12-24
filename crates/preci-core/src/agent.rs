//! Which coding agent started this process, by the variables that agents set for the commands
//! they run. The one table for all of preci: what is shown, how long a command may take, who may
//! approve, and what a signed result says.

use std::time::Duration;

/// A coding agent, as its commands see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Agent {
    /// The name in signed results.
    pub name: &'static str,
    /// Any of these says that this agent runs the command.
    vars: &'static [&'static str],
    /// How long a command may take when the model asks for no other limit.
    limit: Duration,
    /// Where the person can set that limit, in milliseconds.
    limit_var: Option<&'static str>,
}

const TWO_MINUTES: Duration = Duration::from_secs(120);

const fn agent(name: &'static str, vars: &'static [&'static str]) -> Agent {
    Agent {
        name,
        vars,
        limit: TWO_MINUTES,
        limit_var: None,
    }
}

/// The agents whose own variables are known (checked 2026-12-24). Two minutes stands for "the
/// documentation gives no fixed limit", except for Claude Code and OpenCode, where it is the limit.
const KNOWN: [Agent; 6] = [
    Agent {
        limit_var: Some("BASH_DEFAULT_TIMEOUT_MS"),
        ..agent("claude", &["CLAUDECODE"])
    },
    // CODEX_THREAD_ID is in every command (codex-rs/protocol/src/shell_environment.rs),
    // CODEX_SANDBOX only in those that run in the macOS sandbox.
    Agent {
        limit: Duration::from_secs(10),
        ..agent("codex", &["CODEX_THREAD_ID", "CODEX_SANDBOX"])
    },
    // <https://docs.grok.com/build/agents-window/agent/tools/terminal.md>
    agent("cursor", &["CURSOR_AGENT"]),
    // The first two are in Copilot CLI's own changelog. For COPILOT_AGENT there is no source of
    // GitHub's; it stays because preci has always known it.
    agent(
        "copilot",
        &["COPILOT_CLI", "COPILOT_AGENT_SESSION_ID", "COPILOT_AGENT"],
    ),
    // <https://github.com/google-gemini/gemini-cli/blob/main/docs/tools/shell.md>
    agent("gemini", &["GEMINI_CLI"]),
    // packages/core/src/tool/plugin/shell.ts in <https://github.com/anomalyco/opencode>
    agent("opencode", &["OPENCODE"]),
];

/// An agent that only says that it is one. `AI_AGENT` means nothing else.
const SOME_AGENT: Agent = agent("other", &["AI_AGENT"]);

/// The same, but this name is short enough to have another meaning on a build server. So where `CI`
/// is set it doesn't count for the output and the time limit.
const MAYBE_AGENT: Agent = agent("other", &["AGENT"]);

/// Every variable that selects an agent. A test that must not look like one removes them all.
pub fn variables() -> impl Iterator<Item = &'static str> {
    let all = KNOWN.into_iter().chain([SOME_AGENT, MAYBE_AGENT]);
    all.flat_map(|agent| agent.vars.iter().copied())
}

type Get<'a> = &'a dyn Fn(&str) -> Option<String>;

fn set(get: Get, name: &str) -> bool {
    get(name).is_some_and(|value| !value.is_empty())
}

fn in_ci(get: Get) -> bool {
    get("CI").is_some_and(|value| {
        let value = value.trim().to_ascii_lowercase();
        !matches!(value.as_str(), "" | "0" | "false")
    })
}

/// All agents that `get` shows: an agent can start another one.
fn found(get: Get) -> Vec<Agent> {
    let here = |agent: &Agent| agent.vars.iter().any(|name| set(get, name));
    let known: Vec<Agent> = KNOWN.into_iter().filter(here).collect();
    if !known.is_empty() {
        return known;
    }
    if here(&SOME_AGENT) || here(&MAYBE_AGENT) {
        return vec![SOME_AGENT];
    }
    Vec::new()
}

/// The agent that started this process. An empty variable counts as not set.
///
/// An agent that sets none of the variables can't be told apart from a person's script, a git
/// program with a window, or a build server: none of them has a terminal. preci does not guess
/// then, because a script would take the early end of a run for a failure.
pub fn detect(get: Get) -> Option<Agent> {
    found(get).first().copied()
}

/// The variable that makes [`detect`] find an agent.
pub fn variable(get: Get) -> Option<&'static str> {
    variables().find(|name| set(get, name))
}

/// [`variable`] in the real environment.
pub fn variable_now() -> Option<&'static str> {
    variable(&|name| std::env::var(name).ok())
}

/// [`detect`] for the real environment.
pub fn detect_now() -> Option<Agent> {
    detect(&|name| std::env::var(name).ok())
}

/// Whether an agent reads the output and has a time limit. Unlike [`detect`], which decides about
/// what only a person may do, this can take a build server for one.
pub fn reads_output(get: Get) -> bool {
    detect(&|name| match name {
        "AGENT" if in_ci(get) => None,
        _ => get(name),
    })
    .is_some()
}

/// How long the agent waits for a command. With one agent inside another, the shorter time.
pub fn command_limit(get: Get) -> Option<Duration> {
    if !reads_output(get) {
        return None;
    }
    let limit = |agent: Agent| {
        let ms = agent.limit_var.and_then(get).and_then(|v| v.parse().ok());
        ms.map_or(agent.limit, Duration::from_millis)
    };
    found(get).into_iter().map(limit).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            let pair = pairs.iter().find(|(n, _)| *n == name)?;
            Some(pair.1.to_string())
        }
    }

    fn name(pairs: &[(&str, &str)]) -> Option<&'static str> {
        detect(&env(pairs)).map(|agent| agent.name)
    }

    fn secs(pairs: &[(&str, &str)]) -> Option<u64> {
        command_limit(&env(pairs)).map(|limit| limit.as_secs())
    }

    #[test]
    fn each_agent_is_known_by_its_own_variables() {
        for (var, expected) in [
            ("CLAUDECODE", "claude"),
            ("CODEX_THREAD_ID", "codex"),
            ("CODEX_SANDBOX", "codex"),
            ("CURSOR_AGENT", "cursor"),
            ("COPILOT_CLI", "copilot"),
            ("COPILOT_AGENT_SESSION_ID", "copilot"),
            ("COPILOT_AGENT", "copilot"),
            ("GEMINI_CLI", "gemini"),
            ("OPENCODE", "opencode"),
            ("AI_AGENT", "other"),
            ("AGENT", "other"),
        ] {
            assert_eq!(name(&[(var, "1")]), Some(expected), "{var}");
            assert_eq!(name(&[(var, "")]), None, "an empty {var} is not set");
            assert!(variables().any(|v| v == var), "{var}");
        }
        assert_eq!(name(&[]), None);
    }

    #[test]
    fn an_agent_with_a_name_of_its_own_goes_before_the_general_variables() {
        let open_code = [("AGENT", "1"), ("AI_AGENT", "opencode"), ("OPENCODE", "1")];
        assert_eq!(name(&open_code), Some("opencode"));
        let claude = [("CLAUDECODE", "1"), ("AI_AGENT", "claude-code")];
        assert_eq!(name(&claude), Some("claude"));
    }

    #[test]
    fn a_build_server_with_a_variable_called_agent_gets_the_view_of_a_person() {
        let seen = |pairs: &[(&str, &str)]| {
            let env = env(pairs);
            let limited = command_limit(&env).is_some();
            assert_eq!(limited, reads_output(&env), "{pairs:?}");
            limited
        };
        for ci in ["true", "1", "woodpecker"] {
            assert!(!seen(&[("AGENT", "linux-3"), ("CI", ci)]), "{ci}");
            assert!(seen(&[("AI_AGENT", "x"), ("CI", ci)]), "{ci}");
            assert!(seen(&[("CODEX_THREAD_ID", "t"), ("CI", ci)]), "{ci}");
        }
        for no_ci in ["", "0", "false", "False"] {
            assert!(seen(&[("AGENT", "1"), ("CI", no_ci)]), "{no_ci:?}");
        }
    }

    /// What only a person may do is refused when in doubt.
    #[test]
    fn ci_hides_no_agent_from_what_asks_who_it_is() {
        for var in variables() {
            let pairs = [(var, "1"), ("CI", "true")];
            assert!(name(&pairs).is_some(), "{var}");
            assert_eq!(variable(&env(&pairs)), Some(var));
        }
    }

    #[test]
    fn the_limit_is_the_one_of_the_agent() {
        assert_eq!(secs(&[]), None);
        assert_eq!(secs(&[("CLAUDECODE", "1")]), Some(120));
        let longer = ("BASH_DEFAULT_TIMEOUT_MS", "300000");
        assert_eq!(secs(&[("CLAUDECODE", "1"), longer]), Some(300));
        // Claude Code sets the general one too, which must not shorten its own limit.
        let both = [("CLAUDECODE", "1"), ("AI_AGENT", "claude-code"), longer];
        assert_eq!(secs(&both), Some(300));
        assert_eq!(secs(&[("GEMINI_CLI", "1"), longer]), Some(120));
        assert_eq!(secs(&[("CODEX_THREAD_ID", "t")]), Some(10));
        assert_eq!(secs(&[("AI_AGENT", "new-one")]), Some(120));
    }

    #[test]
    fn an_agent_inside_another_gets_the_shorter_limit() {
        assert_eq!(
            secs(&[("CLAUDECODE", "1"), ("CODEX_THREAD_ID", "t")]),
            Some(10)
        );
    }
}
