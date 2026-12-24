//! The skill for all agents but Claude Code (part `skill`): the same text as in `~/.claude/skills`,
//! in the folder that they share.
//!
//! # Who reads `~/.agents/skills` (checked 2026-12-24, in each one's own documentation)
//!
//! - Codex: <https://learn.chatgpt.com/docs/build-skills>
//! - Copilot CLI: <https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference>
//! - Grok Build, formerly Cursor, also in the terminal: <https://docs.grok.com/build/agents-window/skills.md>
//! - Gemini CLI: <https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/skills.md>
//! - OpenCode: <https://opencode.ai/docs/skills/>
//! - Amp: <https://ampcode.com/manual/agent-skills.md>
//! - Goose: <https://goose-docs.ai/docs/guides/context-engineering/using-skills.md>
//! - Zed: <https://zed.dev/docs/ai/skills>
//! - Factory Droid: <https://docs.factory.com/harness/skills.md>
//! - Devin: <https://docs.devin.ai/cli/extensibility/skills/overview>
//! - Qwen Code: <https://github.com/QwenLM/qwen-code/blob/main/docs/users/features/skills.md>
//!
//! OpenCode and the Grok Build app read `~/.claude/skills` as well. Both files are [`SKILL`], so
//! they never say two different things.

use std::path::Path;

use preci_core::paths::shown;

use crate::claude::{SKILL, on_path};
use crate::{Edit, EditKind, Error, InstallCtx, Part, Result};

/// The `preci_id` of the file.
pub(crate) const ID: &str = "agents.skill";

/// Agents that read the folder and have no part of their own: name, title, the command and the
/// config folder. No command where another well-known program has the same name.
const READERS: [(&str, &str, Option<&str>, &str); 5] = [
    ("gemini", "Gemini CLI", Some("gemini"), ".gemini"),
    ("opencode", "OpenCode", Some("opencode"), ".config/opencode"),
    ("amp", "Amp", Some("amp"), ".config/amp"),
    // `goose` also migrates databases, and `zed` watches ZFS pools.
    ("goose", "Goose", None, ".config/goose"),
    ("zed", "Zed", None, ".config/zed"),
];

/// The agents here that only the skill reaches, as (name, title).
pub fn readers() -> Vec<(&'static str, &'static str)> {
    let home = crate::home_dir();
    let there = |folder: &str| home.as_ref().is_some_and(|h| h.join(folder).is_dir());
    READERS
        .iter()
        .filter(|(_, _, command, folder)| command.is_some_and(on_path) || there(folder))
        .map(|(name, title, ..)| (*name, *title))
        .collect()
}

/// What to put into `AGENTS.md`, for agents that read no skills. preci does not edit that file.
pub const AGENTS_MD: &str = "\
## Before you push

Run `preci run --agent` and fix every failure marked `NEW`. If it says that the run goes on in
the background, use the `preci wait` command it prints. Don't bypass the hook with `--no-verify`.
";

/// Writes [`SKILL`] for the agents that share `~/.agents/skills`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SkillPart;

impl Part for SkillPart {
    fn name(&self) -> &'static str {
        "skill"
    }

    fn describe(&self) -> &'static str {
        "Adds preci's skill to the folder that Codex, Copilot CLI, Gemini CLI and others share."
    }

    fn detect(&self) -> bool {
        !readers().is_empty()
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        Ok(vec![Edit {
            file: ctx.home.join(".agents/skills/preci/SKILL.md"),
            kind: EditKind::WriteFile {
                contents: SKILL.into(),
            },
            preci_id: ID.into(),
        }])
    }
}

pub(crate) fn not_ours(file: &Path) -> Error {
    Error::Other(format!(
        "{} is there already and preci did not write it, so preci left it alone. Move it to another folder, then run `preci add skill`.",
        shown(file)
    ))
}
