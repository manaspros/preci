//! The Claude Code adapter: hooks, MCP server and skill.
//!
//! # Claude Code facts this adapter relies on (checked 2026-12-24)
//!
//! From <https://code.claude.com/docs/en/hooks>:
//! - `settings.json` shape: `"hooks": { "<Event>": [ { "matcher": "...", "hooks": [ { "type":
//!   "command", "command": "...", "timeout": N } ] } ] }`. Stop takes no matcher. The file must
//!   be strict JSON (comments or trailing commas make Claude Code skip it), so preci refuses to
//!   edit a settings file that is not valid JSON.
//! - `timeout` is in **seconds** (default 600 for command hooks). A hook that times out or exits
//!   with a code other than 0 or 2 does not block the tool call, unless the handler sets
//!   `"onFailure": "block"`, which preci never does.
//! - Handler flags: `async: true` runs in the background without blocking; `asyncRewake: true`
//!   runs in the background and wakes Claude on exit code 2, showing the hook's stderr (stdout if
//!   stderr is empty) as a system reminder.
//! - Exec form: a command handler with an `args` array runs `command` as an executable with
//!   those arguments and **no shell** (so no quoting issues, on Windows too, as long as
//!   `command` is a real executable such as `preci.exe`). Without `args`, the command goes to a
//!   shell: `sh -c` on macOS/Linux, Git Bash on Windows, PowerShell on Windows when Git Bash is
//!   missing. preci uses exec form.
//! - Matcher: letters, digits, `_`, `-`, spaces, `,` and `|` only means an exact tool name or a
//!   `|`/`,` separated list (`Bash|PowerShell`); anything else is an unanchored JavaScript regex.
//! - Shell tool names are `Bash` and `PowerShell`; the command is `tool_input.command`.
//! - PreToolUse stdin has an open set of fields (`session_id`, `cwd`, `tool_name`, `tool_input`,
//!   `prompt_id`, `model`, ...): never reject unknown fields.
//! - Exit 0 = success (stdout parsed as JSON if it is one object). Exit 2 = blocking error: on
//!   PreToolUse the call is blocked and stderr is shown to Claude. Other codes are non-blocking.
//! - `hookSpecificOutput` **requires** `hookEventName`
//!   (`{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"..."}}`). When
//!   only adding context, omit `permissionDecision`.
//! - `hookSpecificOutput.updatedInput` replaces the **whole** `tool_input`, so every other field has
//!   to be handed back. Without a `permissionDecision` the call goes through the normal permission
//!   flow, with the **new** input: a deny or ask rule for the old command is not looked at any more
//!   (tried with Claude Code 2.1.358). `preci hook claude memory` therefore leaves a command alone
//!   when a rule could be about it. In auto mode a changed call can be denied.
//! - When several hooks return `updatedInput` they are not merged, and any of them can win.
//! - Stop stdin adds `stop_hook_active` (true when Claude is already continuing because of a
//!   stop hook). Block = exit 2 (stderr is the reason) or `{"decision":"block","reason":...}`.
//!   After eight consecutive continues Claude Code overrides the block
//!   (`CLAUDE_CODE_STOP_HOOK_BLOCK_CAP`); the count resets on a tool call. `systemMessage` is
//!   shown to the user, not to Claude. `hookSpecificOutput` with `hookEventName: "Stop"` and
//!   `additionalContext` reaches Claude but starts another turn; preci uses it outside block
//!   mode, once (`stop_hook_active` then ends the loop).
//! - `CLAUDE_CONFIG_DIR` relocates `settings.json`, `skills/` and `.claude.json`.
//!
//! From <https://code.claude.com/docs/en/mcp> and `claude mcp add --help` (checked live):
//! - `claude mcp add --transport stdio --scope user <name> -- <command> [args...]`; options go
//!   before the name, and `--` separates them from the server command. Scopes: `local`
//!   (default), `project` (writes `<cwd>/.mcp.json`), `user`.
//! - `claude mcp remove <name> --scope user`.
//!
//! From <https://code.claude.com/docs/en/skills>:
//! - Personal skills live at `~/.claude/skills/<name>/SKILL.md`, project skills at
//!   `.claude/skills/<name>/SKILL.md`. `SKILL.md` starts with `---` on line 1, then YAML
//!   frontmatter with `name` and `description`.

mod command_match;
pub mod hook;
pub mod registration;

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::{Edit, EditKind, Error, InstallCtx, Part, Result};

pub use command_match::{Sends, Shell, TriggerMatch, find_in_either, find_trigger, is_trigger};

/// The skill text installed at `skills/preci/SKILL.md`.
pub const SKILL: &str = include_str!("skill.md");

/// Hook timeout in seconds: 30 minutes, above preci's own 25 minute fail-open limit.
const HOOK_TIMEOUT_SECS: u64 = 1800;
const STOP_TIMEOUT_SECS: u64 = 60;
/// How a file that is shared calls preci.
const BY_NAME: &str = "preci";

/// It takes a few milliseconds. After this Claude Code goes on without it.
const MEMORY_TIMEOUT_SECS: u64 = 10;
const MATCHER: &str = "Bash|PowerShell";

/// Installs preci into Claude Code.
#[derive(Debug, Clone)]
pub struct ClaudePart {
    /// Write to `<repo>/.claude` instead of `~/.claude`.
    pub project: bool,
    /// Also register the MCP server through the `claude` CLI.
    pub mcp: bool,
    claude: String,
    config_dir: Option<PathBuf>,
}

impl Default for ClaudePart {
    fn default() -> Self {
        ClaudePart::new(false)
    }
}

impl ClaudePart {
    pub fn new(project: bool) -> ClaudePart {
        ClaudePart {
            project,
            mcp: true,
            claude: "claude".into(),
            config_dir: None,
        }
    }

    /// Use another program than `claude` for the MCP commands (tests).
    pub fn with_cli(program: impl Into<String>) -> ClaudePart {
        ClaudePart {
            project: false,
            mcp: true,
            claude: program.into(),
            config_dir: None,
        }
    }

    /// The user's `CLAUDE_CONFIG_DIR`: Claude Code then reads `settings.json` and `skills/`
    /// from there instead of `~/.claude`. `None` or an empty value keeps `~/.claude`.
    pub fn config_dir(mut self, dir: Option<std::ffi::OsString>) -> ClaudePart {
        self.config_dir = dir
            .filter(|d| !d.is_empty())
            .map(|d| registration::absolute(Path::new(&d)));
        self
    }

    pub fn project(mut self, project: bool) -> ClaudePart {
        self.project = project;
        self
    }

    /// Leave the MCP registration out (when the `claude` CLI is not installed).
    pub fn mcp(mut self, mcp: bool) -> ClaudePart {
        self.mcp = mcp;
        self
    }

    /// Whether what a project install writes can start preci on this computer.
    pub fn name_on_path() -> bool {
        on_path(BY_NAME)
    }

    /// True when a `claude` program can be found on PATH.
    pub fn cli_found(&self) -> bool {
        on_path(&self.claude)
    }

    fn dot_claude(&self, ctx: &InstallCtx) -> Result<PathBuf> {
        if !self.project {
            return Ok(match &self.config_dir {
                Some(dir) => dir.clone(),
                None => ctx.home.join(".claude"),
            });
        }
        match &ctx.repo {
            Some(repo) => Ok(repo.root.join(".claude")),
            None => Err(Error::Other(
                "preci cannot install into a project because this folder is not a git repository. Run `git init`, or run `preci add claude` without --project.".into(),
            )),
        }
    }
}

/// The hook that starts builds and tests through `preci --`. A part of its own, because it
/// changes commands, which the checks before a push never do.
#[derive(Debug, Clone, Default)]
pub struct MemoryPart {
    claude: ClaudePart,
}

impl MemoryPart {
    /// See [`ClaudePart::config_dir`].
    pub fn config_dir(mut self, dir: Option<std::ffi::OsString>) -> MemoryPart {
        self.claude = self.claude.config_dir(dir);
        self
    }
}

impl Part for MemoryPart {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn describe(&self) -> &'static str {
        "Adds a hook to Claude Code that starts builds and tests through `preci --`."
    }

    fn detect(&self) -> bool {
        self.claude.detect() || self.claude.config_dir.is_some()
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        let handler = hook_handler(&ctx.preci_exe, "memory", MEMORY_TIMEOUT_SECS);
        Ok(vec![Edit {
            file: self.claude.dot_claude(ctx)?.join("settings.json"),
            kind: EditKind::JsonInsert {
                pointer: "/hooks/PreToolUse/-".into(),
                value: json!({"matcher": MATCHER, "hooks": [handler]}),
            },
            preci_id: "claude.memory".into(),
        }])
    }
}

/// A command handler in exec form: preci is started directly, with no shell in between.
fn hook_handler(exe: &Path, sub: &str, timeout: u64) -> serde_json::Value {
    json!({
        "type": "command",
        "command": exe.to_string_lossy(),
        "args": ["hook", "claude", sub],
        "timeout": timeout,
    })
}

pub(crate) fn on_path(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .map(str::to_string)
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path).any(|dir| {
        exts.iter()
            .any(|ext| dir.join(format!("{program}{ext}")).is_file())
    })
}

impl Part for ClaudePart {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn describe(&self) -> &'static str {
        "Adds preci's push hooks and MCP server to Claude Code, and a skill that explains them."
    }

    fn detect(&self) -> bool {
        on_path("claude") || dirs_home_claude_exists()
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        let dir = self.dot_claude(ctx)?;
        let settings = dir.join("settings.json");
        // A project's files are for everybody who clones the repo, so they can't hold a path of this
        // computer. Claude Code finds a bare name on PATH. Where there is none, the hook doesn't
        // start, and that blocks nothing (see the top of this file).
        let exe = match self.project {
            true => Path::new(BY_NAME),
            false => &ctx.preci_exe,
        };
        let group = |sub: &str, timeout: u64, extra: serde_json::Value| {
            let mut handler = hook_handler(exe, sub, timeout);
            if let (Some(h), Some(e)) = (handler.as_object_mut(), extra.as_object()) {
                h.extend(e.clone());
            }
            handler
        };
        let insert = |pointer: &str, id: &str, value: serde_json::Value| Edit {
            file: settings.clone(),
            kind: EditKind::JsonInsert {
                pointer: pointer.into(),
                value,
            },
            preci_id: id.into(),
        };
        let scope = if self.project { "project" } else { "user" };
        let abs = exe.to_string_lossy().into_owned();
        let mut edits = vec![
            insert(
                "/hooks/PreToolUse/-",
                "claude.pretooluse",
                json!({
                    "matcher": MATCHER,
                    "hooks": [group("pre-tool-use", HOOK_TIMEOUT_SECS, json!({}))],
                }),
            ),
            // In `async` mode the blocking hook above only starts a run. This one waits for it
            // in the background and wakes Claude (exit 2) if it fails.
            insert(
                "/hooks/PreToolUse/-",
                "claude.pretooluse.rewake",
                json!({
                    "matcher": MATCHER,
                    "hooks": [group("rewake", HOOK_TIMEOUT_SECS, json!({"asyncRewake": true}))],
                }),
            ),
            insert(
                "/hooks/Stop/-",
                "claude.stop",
                json!({"hooks": [group("stop", STOP_TIMEOUT_SECS, json!({}))]}),
            ),
            Edit {
                file: dir.join("skills").join("preci").join("SKILL.md"),
                kind: EditKind::WriteFile {
                    contents: SKILL.to_string(),
                },
                preci_id: "claude.skill".into(),
            },
        ];
        if self.mcp {
            let argv = |parts: &[&str]| -> Vec<String> {
                std::iter::once(self.claude.clone())
                    .chain(parts.iter().map(|p| (*p).to_string()))
                    .collect()
            };
            let mut add = argv(&[
                "mcp",
                "add",
                "--transport",
                "stdio",
                "--scope",
                scope,
                "preci",
                "--",
            ]);
            add.push(abs);
            add.push("mcp".into());
            edits.push(Edit {
                file: settings.clone(),
                kind: EditKind::Command {
                    argv: add,
                    undo: argv(&["mcp", "remove", "preci", "--scope", scope]),
                },
                preci_id: "claude.mcp".into(),
            });
        }
        Ok(edits)
    }
}

fn dirs_home_claude_exists() -> bool {
    crate::home_dir().is_some_and(|h| h.join(".claude").is_dir())
}
