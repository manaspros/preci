//! The part registry: every piece of preci a person can wire in or out by name.
//!
//! `preci add <part>` and `preci remove <part>` dispatch through [`by_name`], and the guided
//! setup and `preci doctor` list parts from [`ALL`]. Whether a part is installed is for
//! `install_state` to say.

use preci_agents::FileDiff;

use crate::repo_parts;

/// How `add` was asked to run.
#[derive(Debug, Clone, Copy, Default)]
pub struct AddOpts {
    /// Show what would change and change nothing.
    pub dry_run: bool,
    /// Install into this repo instead of the user's home (Claude Code only).
    pub project: bool,
    /// Leave a file the user changed alone instead of replacing it: for adds that nobody asked
    /// for by name (`preci doctor --fix`, the guided setup).
    pub keep_changed: bool,
}

/// How an add or remove ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// The part is installed now.
    Installed,
    /// It was already on; nothing changed.
    AlreadyInstalled,
    /// The part was removed (or turned off).
    Removed,
    /// Nothing usable was installed, though nothing went wrong that is an error: a missing
    /// agent CLI, another hook manager that owns the hook. `fix` is the command to run once
    /// that is dealt with.
    NotInstalled { reason: String, fix: String },
    /// The add or remove hit an error.
    Failed { reason: String },
}

/// What an add or remove did, as data. `preci add` prints it (see `cmd::add::show`); the guided
/// setup builds its own screen from it, so no message is lost or doubled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartOutcome {
    pub status: Status,
    /// Lines `preci add` prints to stderr before anything else (a missing CLI, for example).
    pub notes: Vec<String>,
    /// What changed, one block per file or command.
    pub diffs: Vec<String>,
    /// The closing text `preci add` prints.
    pub message: String,
    /// Things the person must still do for the part to work (trust Codex's hooks, add the
    /// signoff snippet to CI), each one plain sentence.
    pub next_steps: Vec<String>,
    /// Longer text that goes with the status, such as the snippet for another hook manager.
    pub detail: String,
    /// The command that deals with a failure, when it is not simply running the same one again.
    pub fix: Option<String>,
}

impl PartOutcome {
    pub fn new(status: Status) -> PartOutcome {
        PartOutcome {
            status,
            notes: vec![],
            diffs: vec![],
            message: String::new(),
            next_steps: vec![],
            detail: String::new(),
            fix: None,
        }
    }

    /// A removal: what became of each file, and the whole change only when it is a dry run.
    pub fn removed<'a>(
        diffs: impl IntoIterator<Item = &'a FileDiff>,
        dry_run: bool,
    ) -> PartOutcome {
        let shown = |d: &FileDiff| if dry_run { d.to_string() } else { d.line() };
        let mut out = PartOutcome::new(Status::Removed);
        out.diffs = diffs.into_iter().map(shown).collect();
        out
    }

    pub fn failed(reason: String) -> PartOutcome {
        PartOutcome::new(Status::Failed { reason })
    }
}

/// One installable part.
#[derive(Debug, Clone, Copy)]
pub struct PartDef {
    /// The name used on the command line: `preci add <name>`.
    pub name: &'static str,
    /// The name shown in the guided setup.
    pub title: &'static str,
    /// One plain line saying what the part does for the person, as the guided setup shows it.
    pub description: &'static str,
    /// On without being installed; `preci remove` writes the "off" switch.
    pub on_by_default: bool,
    add: fn(AddOpts) -> PartOutcome,
    remove: fn(bool) -> PartOutcome,
}

impl PartDef {
    /// Install the part. Nothing is printed: the result says what happened, and
    /// [`crate::cmd::add::show`] prints it the way `preci add` does.
    pub fn add(&self, opts: AddOpts) -> PartOutcome {
        (self.add)(opts)
    }

    /// Remove the part. Nothing is printed (see [`PartDef::add`]).
    pub fn remove(&self, dry_run: bool) -> PartOutcome {
        (self.remove)(dry_run)
    }
}

/// Every part, in the order the guided setup shows them.
pub static ALL: [PartDef; 22] = [
    PartDef {
        name: "claude",
        title: "Claude Code",
        description: "run checks when Claude pushes or opens a PR",
        on_by_default: false,
        add: crate::cmd::add::add_claude,
        remove: crate::cmd::add::remove_claude,
    },
    PartDef {
        name: "mcp",
        title: "Search tools",
        description: "let agents search full logs instead of reading them",
        on_by_default: false,
        add: crate::cmd::add::add_mcp,
        remove: crate::cmd::add::remove_mcp,
    },
    PartDef {
        name: "guard",
        title: "Test guard",
        description: "warn when tests are skipped or deleted",
        on_by_default: true,
        add: crate::cmd::add::add_guard,
        remove: crate::cmd::add::remove_guard,
    },
    PartDef {
        name: "codex",
        title: "Codex",
        description: "same, for Codex",
        on_by_default: false,
        add: crate::cmd::add::add_codex,
        remove: crate::cmd::add::remove_codex,
    },
    PartDef {
        name: "git-hook",
        title: "Git hook",
        description: "run checks on every git push (humans too)",
        on_by_default: false,
        add: crate::cmd::add::add_git_hook,
        remove: crate::cmd::add::remove_git_hook,
    },
    PartDef {
        name: "signoff",
        title: "Signoff",
        description: "mark commits that passed locally so CI can skip them",
        on_by_default: false,
        add: crate::cmd::add::add_signoff,
        remove: crate::cmd::add::remove_signoff,
    },
    PartDef {
        name: "flaky",
        title: "Flaky tests",
        description: "label flaky tests and remember how each test did",
        on_by_default: true,
        add: crate::cmd::add::add_flaky,
        remove: crate::cmd::add::remove_flaky,
    },
    PartDef {
        name: "copilot",
        title: "Copilot CLI",
        description: "same, for Copilot CLI (beta)",
        on_by_default: false,
        add: crate::cmd::add::add_copilot,
        remove: crate::cmd::add::remove_copilot,
    },
    PartDef {
        name: "cursor",
        title: "Cursor",
        description: "same, for Cursor (beta)",
        on_by_default: false,
        add: crate::cmd::add::add_cursor,
        remove: crate::cmd::add::remove_cursor,
    },
    PartDef {
        name: "grok",
        title: "Grok terminal",
        description: "same, for Grok Build in the terminal (beta)",
        on_by_default: false,
        add: |opts| crate::cmd::add::add_like("grok", opts),
        remove: |dry_run| crate::cmd::add::remove_like("grok", dry_run),
    },
    PartDef {
        name: "droid",
        title: "Factory Droid",
        description: "same, for Factory Droid (beta)",
        on_by_default: false,
        add: |opts| crate::cmd::add::add_like("droid", opts),
        remove: |dry_run| crate::cmd::add::remove_like("droid", dry_run),
    },
    PartDef {
        name: "devin",
        title: "Devin",
        description: "same, for Devin, formerly Windsurf (beta)",
        on_by_default: false,
        add: |opts| crate::cmd::add::add_like("devin", opts),
        remove: |dry_run| crate::cmd::add::remove_like("devin", dry_run),
    },
    PartDef {
        name: "qwen",
        title: "Qwen Code",
        description: "same, for Qwen Code (beta)",
        on_by_default: false,
        add: |opts| crate::cmd::add::add_like("qwen", opts),
        remove: |dry_run| crate::cmd::add::remove_like("qwen", dry_run),
    },
    PartDef {
        name: "skill",
        title: "Skill",
        description: "tell Codex, Gemini CLI, OpenCode and others how to use preci",
        on_by_default: false,
        add: crate::cmd::add::add_skill,
        remove: crate::cmd::add::remove_skill,
    },
    PartDef {
        name: "ci",
        title: "CI failures",
        description: "a short digest of a failed GitHub Actions run, through gh",
        on_by_default: false,
        add: crate::cmd::optional::add_ci,
        remove: crate::cmd::optional::remove_ci,
    },
    PartDef {
        name: "stats",
        title: "Savings",
        description: "count what preci stopped and skipped, on this computer only",
        on_by_default: false,
        add: crate::cmd::optional::add_stats,
        remove: crate::cmd::optional::remove_stats,
    },
    PartDef {
        name: "fix",
        title: "Fixes",
        description: "repair what a formatter or linter found, with a way back",
        on_by_default: false,
        add: crate::cmd::optional::add_fix,
        remove: crate::cmd::optional::remove_fix,
    },
    PartDef {
        name: "memory",
        title: "Safe builds",
        description: "keep Claude's own builds and tests from filling the memory",
        on_by_default: false,
        add: crate::cmd::add::add_memory,
        remove: crate::cmd::add::remove_memory,
    },
    PartDef {
        name: "shared",
        title: "Shared checks",
        description: "use the checks of a central git repo, too",
        on_by_default: false,
        add: |opts| repo_parts::add_shared(None, opts.dry_run),
        remove: repo_parts::remove_shared,
    },
    PartDef {
        name: "evals",
        title: "Evals",
        description: "measure prompts and agents within a budget",
        on_by_default: false,
        add: |_| repo_parts::add_evals(),
        remove: repo_parts::remove_evals,
    },
    PartDef {
        name: "hosts",
        title: "Build hosts",
        description: "let this computer run checks for others (needs a server)",
        on_by_default: false,
        add: |_| repo_parts::add_hosts(),
        remove: repo_parts::remove_hosts,
    },
    PartDef {
        name: "server",
        title: "Org server",
        description: "signed results that nobody can make up, for orgs",
        on_by_default: false,
        add: |_| repo_parts::add_server(),
        remove: repo_parts::remove_server,
    },
];

/// The parts that no agent needs, and that the setup screen only mentions. See
/// [`crate::repo_parts`].
pub const OF_THE_REPO: [&str; 4] = ["shared", "evals", "hosts", "server"];

/// The part called `name`.
pub fn by_name(name: &str) -> Option<&'static PartDef> {
    ALL.iter().find(|p| p.name == name)
}

/// The valid part names, comma separated, for messages.
pub fn names() -> String {
    ALL.iter().map(|p| p.name).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_registry_covers_every_part_with_the_setup_screen_wording() {
        let line = |name: &str| {
            let p = by_name(name).unwrap_or_else(|| panic!("no part {name}"));
            (p.title, p.description)
        };
        assert_eq!(
            line("claude"),
            ("Claude Code", "run checks when Claude pushes or opens a PR")
        );
        assert_eq!(
            line("mcp"),
            (
                "Search tools",
                "let agents search full logs instead of reading them"
            )
        );
        assert_eq!(
            line("guard"),
            ("Test guard", "warn when tests are skipped or deleted")
        );
        assert_eq!(line("codex"), ("Codex", "same, for Codex"));
        assert_eq!(
            line("git-hook"),
            ("Git hook", "run checks on every git push (humans too)")
        );
        assert_eq!(
            line("signoff"),
            (
                "Signoff",
                "mark commits that passed locally so CI can skip them"
            )
        );
        assert!(by_name("flaky").is_some());
        assert!(by_name("nope").is_none());
        assert_eq!(ALL.len(), 22);
        let mut seen = std::collections::HashSet::new();
        assert!(ALL.iter().all(|p| seen.insert(p.name)), "names are unique");
    }

    #[test]
    fn names_lists_every_part() {
        let n = names();
        for p in &ALL {
            assert!(n.contains(p.name));
        }
    }
}
