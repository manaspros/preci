//! The Codex adapter: hooks and MCP server.
//!
//! # Codex facts this adapter relies on (checked 2026-12-21)
//!
//! From <https://developers.openai.com/codex/hooks> (redirects to
//! <https://learn.chatgpt.com/docs/hooks>, read directly):
//! - Codex has command hooks, close to Claude Code's. Events: `PreToolUse`, `PostToolUse`,
//!   `PermissionRequest`, `UserPromptSubmit`, `Stop`, `SessionStart`, `SessionEnd`, and more.
//!   preci uses `PreToolUse` and `Stop`.
//! - Hook files: `$CODEX_HOME/hooks.json` for the user (`~/.codex/hooks.json`, or
//!   `%USERPROFILE%\.codex\hooks.json` on Windows when `CODEX_HOME` is unset),
//!   `.codex/hooks.json` for a trusted project, `/etc/codex/hooks.json` for the system. Hooks may
//!   also be declared inline under `[hooks]` in `config.toml`; declaring them in both files of
//!   one layer loads both and warns, so preci writes `hooks.json` only.
//! - Shape: `{"hooks": {"<Event>": [{"matcher": "Bash", "hooks": [{"type": "command",
//!   "command": "...", "timeout": 30, "statusMessage": "..."}]}]}}`. `timeout` is in seconds
//!   (600 when omitted). Unlike Claude Code there is no documented `args` exec form: `command`
//!   is one string that Codex starts through a shell. `commandWindows` (TOML:
//!   `command_windows`) is an optional Windows-only override.
//! - Tried on Windows with Codex 0.180.0 and a local stand-in for the model (2026-12-24): commands
//!   run in PowerShell and are still reported as `Bash`, with their backslashes. The model can also
//!   ask for bash there: `exec_command` has a parameter `shell`, and the hook gets only the command
//!   (`codex-rs/core/src/tools/handlers/shell_spec.rs` and `unified_exec/exec_command.rs`). So on
//!   Windows preci reads a command both ways, see [`claude_payload`].
//! - **Not documented: which shell runs `command`.** So preci does not guess: on Unix `command` is POSIX-quoted (every Unix shell Codex could use reads it the
//!   same way), and on Windows `commandWindows` is the bare forward-slash absolute path with no
//!   quotes, which cmd, PowerShell and sh all run unchanged. A preci path with whitespace or a
//!   shell metacharacter cannot be written that way, so `preci add codex` refuses on Windows
//!   and says to install preci to a plain path. (The matcher stays `Bash`, the documented name.)
//! - `matcher` is applied to `tool_name`. Shell commands arrive as `tool_name: "Bash"` with the
//!   command in `tool_input.command`; edits through `apply_patch` report `apply_patch`. `Stop`
//!   ignores its matcher.
//! - `additionalContext` is valid only for SessionStart, SubagentStart, PreToolUse, PostToolUse
//!   and UserPromptSubmit, **not Stop**. preci never emits it for Stop: a Stop message to the
//!   agent is `{"decision":"block","reason":...}` (see `preci hook codex stop`).
//! - stdin is one JSON object: `session_id`, `transcript_path`, `cwd`, `hook_event_name`,
//!   `model`; PreToolUse adds `turn_id`, `tool_name`, `tool_use_id`, `tool_input`; Stop adds
//!   `turn_id`, `stop_hook_active`, `last_assistant_message`. preci ignores unknown fields.
//! - Exit 0 with no output is success; exit 2 blocks and stderr is the reason (PreToolUse,
//!   Stop, UserPromptSubmit, PostToolUse). PreToolUse stdout that is plain text is ignored; JSON
//!   `hookSpecificOutput.additionalContext` adds model-visible context. **Stop expects JSON on
//!   stdout when it exits 0** (plain text is invalid), so preci prints `{}` for a quiet Stop.
//! - Trust by hash: "Before a non-managed hook can run, Codex requires you to review and trust
//!   the exact hook definition. Codex records trust against the hook's current hash, so new or
//!   changed hooks are marked for review and skipped until trusted." Review happens with
//!   `/hooks` in the Codex CLI; preci cannot do it for the user and says so after installing.
//!   A hook that preci rewrites later (for example after moving `preci`) needs review again.
//! - Hooks are on by default (`[features] hooks = false` turns them off; `codex_hooks` is a
//!   deprecated alias). Tool hooks are "a useful guardrail, not a complete enforcement
//!   boundary": some tool paths skip them, which is why `preci add git-hook` exists as the
//!   push gate that does not depend on the agent.
//! - Project `.codex/` layers (config, hooks, rules) load only in trusted projects
//!   (`projects.<path>.trust_level = "trusted"`); user and system hooks load everywhere.
//!
//! From <https://developers.openai.com/codex/mcp> (redirects to
//! <https://learn.chatgpt.com/docs/extend/mcp?surface=cli>) and the config reference
//! <https://developers.openai.com/codex/config-reference>:
//! - User config is `~/.codex/config.toml`; `CODEX_HOME` relocates the Codex home directory (it
//!   is documented for `hooks.json`, `log_dir` and profile files; preci uses it for both
//!   files, as Codex does for its state directory).
//! - A stdio server is `[mcp_servers.<name>]` with `command` (required), `args` (array), `env`
//!   (table), `env_vars`, `cwd`; `startup_timeout_sec` (default 10) and `tool_timeout_sec`
//!   (default 60) tune timeouts.
//!
//! Not used: `notify` (top-level `config.toml` array; Codex runs the program with a JSON payload
//! after a turn). It cannot block anything, and project config cannot set it.
//!
//! Source note: the hooks page was read directly; the MCP and config-reference pages were read
//! through a summarising fetch, so the `mcp_servers` keys above should be re-checked against the
//! installed Codex (`codex mcp add --help`) if Codex rejects the entry.

use std::path::{Path, PathBuf};

use ::toml_edit::{Array, Item, Table, value};
use serde_json::json;

use crate::claude::hook::ANY_SHELL;
use crate::claude::on_path;
use crate::claude::registration::absolute;
use crate::{Edit, EditKind, Error, InstallCtx, Part, Result};

/// Hook timeout in seconds: above preci's own 25 minute fail-open limit.
const HOOK_TIMEOUT_SECS: u64 = 1800;
const STOP_TIMEOUT_SECS: u64 = 60;

/// Installs preci into the Codex CLI.
#[derive(Debug, Clone, Default)]
pub struct CodexPart {
    codex_home: Option<PathBuf>,
    /// `None` means the platform preci runs on.
    windows: Option<bool>,
}

impl CodexPart {
    pub fn new() -> CodexPart {
        CodexPart::default()
    }

    /// Install into this Codex home instead of `$CODEX_HOME` or `~/.codex`.
    pub fn with_codex_home(mut self, dir: impl AsRef<Path>) -> CodexPart {
        self.codex_home = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Plan for Windows (`commandWindows`) or for Unix. Defaults to the platform preci runs on;
    /// tests use it to check both shapes.
    pub fn windows(mut self, windows: bool) -> CodexPart {
        self.windows = Some(windows);
        self
    }

    /// Where Codex keeps its user config: the override, `$CODEX_HOME`, or `~/.codex`.
    pub fn codex_home(&self, ctx: &InstallCtx) -> PathBuf {
        if let Some(dir) = &self.codex_home {
            return dir.clone();
        }
        match std::env::var_os("CODEX_HOME") {
            Some(dir) if !dir.is_empty() => absolute(Path::new(&dir)),
            _ => ctx.home.join(".codex"),
        }
    }
}

/// The command string Codex runs: the preci path quoted for a shell, then the arguments.
pub fn command_line(exe: &Path, sub: &str) -> String {
    let path = exe.to_string_lossy();
    let quoted = if cfg!(windows) {
        format!("\"{path}\"")
    } else {
        let mut q = String::from("\"");
        for c in path.chars() {
            if matches!(c, '"' | '\\' | '$' | '`') {
                q.push('\\');
            }
            q.push(c);
        }
        q.push('"');
        q
    };
    format!("{quoted} hook codex {sub}")
}

/// Codex's stdin as the shared decision code reads it: on Windows its `Bash` can be PowerShell, where
/// a backslash is only a backslash, or bash.
pub fn claude_payload(stdin: &str) -> String {
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(stdin) else {
        return stdin.to_string();
    };
    if cfg!(windows) && v.get("tool_name").and_then(|n| n.as_str()) == Some("Bash") {
        v["tool_name"] = ANY_SHELL.into();
        return v.to_string();
    }
    stdin.to_string()
}

/// The Windows command: the bare forward-slash absolute path and the arguments, with no quoting,
/// valid unchanged in cmd, PowerShell and sh. `Err` carries the plain message when the path
/// cannot be written that way.
pub fn windows_command_line(exe: &Path, sub: &str) -> std::result::Result<String, String> {
    let path = exe.to_string_lossy().replace('\\', "/");
    let plain = !path.is_empty()
        && path.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '/' | ':' | '_' | '-' | '.' | '+' | '@')
        });
    if !plain {
        return Err(format!(
            "install preci to a path without spaces or special characters, such as C:/tools/preci/preci.exe. Codex runs hooks through a shell, which is not safe with {path}. Then run `preci add codex`."
        ));
    }
    Ok(format!("{path} hook codex {sub}"))
}

fn handler(
    exe: &Path,
    sub: &str,
    timeout: u64,
    message: &str,
    windows: bool,
) -> Result<serde_json::Value> {
    let mut h = json!({
        "type": "command",
        "command": command_line(exe, sub),
        "timeout": timeout,
        "statusMessage": message,
    });
    if windows {
        h["commandWindows"] = windows_command_line(exe, sub).map_err(Error::Other)?.into();
    }
    Ok(h)
}

impl Part for CodexPart {
    fn name(&self) -> &'static str {
        "codex"
    }

    fn describe(&self) -> &'static str {
        "Adds preci's push hooks and MCP server to the Codex CLI."
    }

    fn detect(&self) -> bool {
        on_path("codex")
            || std::env::var_os("CODEX_HOME").is_some_and(|d| Path::new(&d).is_dir())
            || crate::home_dir().is_some_and(|h| h.join(".codex").is_dir())
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        let dir = self.codex_home(ctx);
        let hooks = dir.join("hooks.json");
        let exe = &ctx.preci_exe;
        let insert = |pointer: &str, id: &str, v: serde_json::Value| Edit {
            file: hooks.clone(),
            kind: EditKind::JsonInsert {
                pointer: pointer.into(),
                value: v,
            },
            preci_id: id.into(),
        };
        let mut server = Table::new();
        server.insert("command", value(exe.to_string_lossy().into_owned()));
        let mut args = Array::new();
        args.push("mcp");
        server.insert("args", value(args));
        // config.toml goes first: files are applied in plan order, so a config.toml preci
        // cannot parse stops the install before any other file is written.
        Ok(vec![
            Edit {
                file: dir.join("config.toml"),
                kind: EditKind::TomlInsert {
                    table: "mcp_servers.preci".into(),
                    value: Item::Table(server),
                },
                preci_id: "codex.mcp".into(),
            },
            insert(
                "/hooks/PreToolUse/-",
                "codex.pretooluse",
                json!({
                    "matcher": "Bash",
                    "hooks": [handler(exe, "pre-tool-use", HOOK_TIMEOUT_SECS, "preci: checking before a push", self.windows.unwrap_or(cfg!(windows)))?],
                }),
            ),
            insert(
                "/hooks/Stop/-",
                "codex.stop",
                json!({"hooks": [handler(exe, "stop", STOP_TIMEOUT_SECS, "preci: checking for unchecked changes", self.windows.unwrap_or(cfg!(windows)))?]}),
            ),
        ])
    }
}
