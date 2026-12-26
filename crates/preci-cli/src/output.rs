//! How a run is shown: agent digest or human view, and which one to use.

use std::io::IsTerminal;

use preci_core::config::{GuardMode, Mode};
use preci_core::report::{Compliance, RunReport, STOP_REWRITING, name_some};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// At most 400 tokens, no colour, no progress.
    Agent,
    /// Grouped by check, with a progress line per check on a terminal.
    Human,
}

/// Pick the output mode: agent when `--agent` is passed, when an agent environment variable is
/// set, or when stdout is not a terminal and `PRECI_HUMAN` is unset.
pub fn detect_mode(
    agent_flag: bool,
    env: &dyn Fn(&str) -> Option<String>,
    stdout_is_tty: bool,
) -> OutputMode {
    let set = |name: &str| env(name).is_some_and(|v| !v.is_empty());
    if agent_flag || preci_core::agent::reads_output(env) {
        return OutputMode::Agent;
    }
    if !stdout_is_tty && !set("PRECI_HUMAN") {
        return OutputMode::Agent;
    }
    OutputMode::Human
}

/// [`detect_mode`] for the real process environment and stdout.
pub fn current_mode(agent_flag: bool) -> OutputMode {
    detect_mode(
        agent_flag,
        &|n| std::env::var(n).ok(),
        std::io::stdout().is_terminal(),
    )
}

/// Colour only on a terminal, and never when `NO_COLOR` is set.
pub fn use_color() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// The note shown when the config that ran is not the base-branch config.
pub const MODIFIED_NOTE: &str = "checks modified locally — results won't count for merging";
/// The note shown when no `.preci.yml` exists and the checks were guessed.
pub const DETECTED_NOTE: &str = "checks were detected automatically — a failing check blocks the push, a guard finding only warns; run preci init to save them";
/// The note shown when no base commit could be found.
pub const NO_BASE_NOTE: &str = "no base branch found; new/base-failing labels unavailable";

/// What `mode` and `guard` mean for a push, in one phrase.
pub fn describe_settings(mode: Mode, guard: GuardMode) -> &'static str {
    match (mode, guard) {
        (Mode::Block, GuardMode::Warn) => {
            "a failing check blocks the push, a guard finding only warns"
        }
        (Mode::Block, GuardMode::Block) => {
            "a failing check blocks the push, and so does a guard finding"
        }
        (Mode::Warn, GuardMode::Warn) => {
            "nothing blocks the push: failing checks and guard findings only warn"
        }
        (Mode::Warn, GuardMode::Block) => {
            "a guard finding blocks the push, a failing check only warns"
        }
        (Mode::Async, _) => "the checks run in the background and never hold the push",
    }
}

/// Notes that belong to a report regardless of how it is shown.
pub fn report_notes(report: &RunReport) -> Vec<String> {
    let mut notes = Vec::new();
    if report.compliance == Compliance::Modified {
        notes.push(MODIFIED_NOTE.to_string());
    }
    if report.base.is_none() {
        notes.push(NO_BASE_NOTE.to_string());
    }
    let untracked = &report.changed_during_run.untracked;
    if !untracked.is_empty() {
        notes.push(format!(
            "not in the commit, and written during the run: {}. If a check writes that, add it to .gitignore so that a pass can be reused",
            name_some(untracked)
        ));
    }
    let rewritten = &report.changed_during_run.rewritten;
    if !rewritten.is_empty() {
        let changes = &report.changed_during_run;
        let fix = changes
            .only_executable(rewritten)
            .then(|| preci_digest::command::make_executable(rewritten))
            .flatten();
        let (what, advice) = match fix {
            Some(fix) => (
                "made executable",
                format!("To stop that for good, run `{fix}` and commit that."),
            ),
            None => ("written", STOP_REWRITING.to_string()),
        };
        notes.push(format!(
            "in the commit, and {what} by a check on every run: {}. The result counts, but no pass that depends on it can be reused. {advice}",
            name_some(rewritten)
        ));
    }
    notes
}

/// Render `report` for `mode`. Notes appear in the human view only: the agent digest has a
/// fixed budget and its own shape.
pub fn render(report: &RunReport, mode: OutputMode, notes: &[String], color: bool) -> String {
    match mode {
        OutputMode::Agent => {
            let mut text = preci_digest::render_agent_with_logs(report);
            text.push('\n');
            text
        }
        OutputMode::Human => {
            let text = preci_digest::render_human(report, color);
            if notes.is_empty() {
                return text;
            }
            let (head, rest) = text.split_once('\n').unwrap_or((text.as_str(), ""));
            let mut out = String::from(head);
            for n in notes {
                out.push_str("\n  note: ");
                out.push_str(n);
            }
            out.push('\n');
            out.push_str(rest);
            out
        }
    }
}

/// Write both, and return the exit code: `code`, but never 0 when the result is lost. `next` is the way
/// to it. Whoever closed the pipe, such as `preci run | head -1`, wants no more, so that is no loss.
pub(crate) fn say(out: &str, err: &str, code: i32, next: &str) -> i32 {
    let written = write(out);
    tell(err);
    match written {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => {
            tell(&format!("preci: could not write the result: {e}. {next}\n"));
            code.max(1)
        }
        _ => code,
    }
}

/// All of `out` on stdout.
pub(crate) fn write(out: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut stdout = std::io::stdout();
    stdout.write_all(out.as_bytes())?;
    stdout.flush()
}

/// On stderr. When that fails too, only the exit code is left.
pub(crate) fn tell(err: &str) {
    use std::io::Write;
    let _ = std::io::stderr().write_all(err.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn flag_forces_agent_even_on_a_terminal() {
        assert_eq!(detect_mode(true, &env_with(&[]), true), OutputMode::Agent);
    }

    #[test]
    fn each_agent_variable_selects_agent() {
        for name in preci_core::agent::variables() {
            let env = move |n: &str| (n == name).then(|| "1".to_string());
            assert_eq!(detect_mode(false, &env, true), OutputMode::Agent, "{name}");
        }
    }

    #[test]
    fn a_terminal_gets_human_output() {
        assert_eq!(detect_mode(false, &env_with(&[]), true), OutputMode::Human);
    }

    #[test]
    fn a_pipe_gets_agent_output_unless_preci_human_is_set() {
        assert_eq!(detect_mode(false, &env_with(&[]), false), OutputMode::Agent);
        assert_eq!(
            detect_mode(false, &env_with(&[("PRECI_HUMAN", "1")]), false),
            OutputMode::Human
        );
    }

    #[test]
    fn an_empty_variable_does_not_count() {
        assert_eq!(
            detect_mode(false, &env_with(&[("CLAUDECODE", "")]), true),
            OutputMode::Human
        );
    }
}
