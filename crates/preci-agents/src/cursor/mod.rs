//! The adapter for the Cursor app, now called Grok Build (beta): hooks and the MCP server.
//!
//! # Facts this adapter relies on (checked 2026-12-24)
//!
//! Sources: <https://docs.grok.com/build/agents-window/hooks.md> and
//! <https://docs.grok.com/build/agents-window/mcp>. `cursor.com/docs` redirects there, and the app
//! still keeps its files in `~/.cursor`. Grok Build in the terminal has other hooks: see
//! [`crate::claude_like`].
//! - `~/.cursor/hooks.json` is `{"version": 1, "hooks": {"<event>": [entry]}}`. An entry has
//!   `command` (a string), optional `matcher` (a regex; for `beforeShellExecution`, against the
//!   whole command), `timeout` in seconds and `failClosed` (default false).
//! - `beforeShellExecution` gets `command`, `cwd` and `workspace_roots`, and answers
//!   `{"permission": "allow"|"deny", "user_message": ..., "agent_message": ...}`.
//! - `stop` gets `status` (`completed`, `aborted` or `error`) and `loop_count`, the number of
//!   follow-ups so far. `{"followup_message": ...}` gives the agent another turn.
//! - Exit 0 uses the JSON; exit 2 blocks; other failures let the command run, except that
//!   invalid JSON from a permission hook blocks. preci therefore always prints JSON and exits 0.
//! - The app also loads Claude Code's hooks from `.claude/settings*.json` (on by default). Every
//!   payload has a `cursor_version`, so preci's Claude hook knows and leaves it to this one.
//! - MCP servers are in `~/.cursor/mcp.json` under `mcpServers`.
//! - On Windows, hook commands run in PowerShell, which starts a program only from a path without
//!   quotes. So preci writes the bare forward-slash path and refuses one that would need quoting.
//!
//! Not tried in a real session (it needs an account).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::claude::hook::HookResponse;
use crate::claude::on_path;
use crate::claude_like::shell_line;
use crate::{Edit, EditKind, Error, InstallCtx, Part, Result};

/// Above preci's own 25 minute fail-open limit. Without it Cursor applies its own, unstated one.
const TIMEOUT_SECS: u64 = 1560;
/// The end-of-turn hook only looks at the last run.
const STOP_TIMEOUT_SECS: u64 = 60;

/// Installs preci into Cursor.
#[derive(Debug, Clone, Default)]
pub struct CursorPart {
    cursor_home: Option<PathBuf>,
    /// `None` means the platform preci runs on.
    windows: Option<bool>,
}

impl CursorPart {
    pub fn new() -> CursorPart {
        CursorPart::default()
    }

    /// Install into this folder instead of `~/.cursor`.
    pub fn with_cursor_home(mut self, dir: impl AsRef<Path>) -> CursorPart {
        self.cursor_home = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Plan for Windows or for Unix; tests use it to check both shapes.
    pub fn windows(mut self, windows: bool) -> CursorPart {
        self.windows = Some(windows);
        self
    }

    pub fn cursor_home(&self, ctx: &InstallCtx) -> PathBuf {
        self.cursor_home
            .clone()
            .unwrap_or_else(|| ctx.home.join(".cursor"))
    }

    fn command_line(&self, exe: &Path, event: &str) -> Result<String> {
        let windows = self.windows.unwrap_or(cfg!(windows));
        shell_line(exe, windows, &format!("hook cursor {event}")).ok_or_else(|| {
            let path = exe.to_string_lossy().replace('\\', "/");
            Error::Other(format!(
                "preci cannot add itself to Cursor because preci is installed at {path}. Cursor runs the hook command as one string, and a path with spaces or special characters is not safe there. Install preci to a path without spaces (for example C:/tools/preci/preci.exe), then run `preci add cursor`."
            ))
        })
    }
}

impl Part for CursorPart {
    fn name(&self) -> &'static str {
        "cursor"
    }

    fn describe(&self) -> &'static str {
        "Adds preci's push hooks and MCP server to Cursor (beta)."
    }

    fn detect(&self) -> bool {
        on_path("cursor") || crate::home_dir().is_some_and(|h| h.join(".cursor").is_dir())
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        let dir = self.cursor_home(ctx);
        let hooks = dir.join("hooks.json");
        // First, so that a path preci cannot write stops the install before any file changes.
        let command = self.command_line(&ctx.preci_exe, "before-shell-execution")?;
        let stop = self.command_line(&ctx.preci_exe, "stop")?;
        let insert = |file: &Path, pointer: &str, id: &str, value: Value| Edit {
            file: file.to_path_buf(),
            kind: EditKind::JsonInsert {
                pointer: pointer.into(),
                value,
            },
            preci_id: id.into(),
        };
        let mut edits = vec![insert(
            &dir.join("mcp.json"),
            "/mcpServers/preci",
            "cursor.mcp",
            json!({"type": "stdio", "command": ctx.preci_exe.to_string_lossy(), "args": ["mcp"]}),
        )];
        if !crate::has_version(&hooks) {
            edits.push(insert(&hooks, "/version", "cursor.version", json!(1)));
        }
        edits.push(insert(
            &hooks,
            "/hooks/beforeShellExecution/-",
            "cursor.beforeshell",
            json!({"command": command, "matcher": "git|gh", "timeout": TIMEOUT_SECS}),
        ));
        edits.push(insert(
            &hooks,
            "/hooks/stop/-",
            "cursor.stop",
            json!({"command": stop, "timeout": STOP_TIMEOUT_SECS}),
        ));
        Ok(edits)
    }
}

/// Cursor's stdin as the shared decision code reads it. Input preci cannot read is passed on
/// unchanged and matches nothing.
pub fn claude_payload(stdin: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(stdin) else {
        return stdin.to_string();
    };
    let cwd = folder(&v);
    let tool = if cfg!(windows) { "PowerShell" } else { "Bash" };
    json!({"tool_name": tool, "tool_input": {"command": v["command"]}, "cwd": cwd}).to_string()
}

fn folder(v: &Value) -> Option<&str> {
    let cwd = v["cwd"].as_str().filter(|c| !c.is_empty());
    cwd.or_else(|| v["workspace_roots"][0].as_str())
}

/// The `stop` payload as the shared code reads it. A turn that the person ended, that failed, or
/// that is itself a follow-up counts as one that preci has spoken to.
pub fn claude_stop_payload(stdin: &str) -> String {
    let v: Value = serde_json::from_str(stdin).unwrap_or_default();
    let done = v["status"] == "completed" && v["loop_count"].as_u64() == Some(0);
    json!({"cwd": folder(&v), "stop_hook_active": !done}).to_string()
}

/// The answer to `stop`: what the agent is told goes in as its next message.
pub fn finish_stop(r: HookResponse) -> HookResponse {
    let text = if r.exit_code != 0 {
        Some(r.stderr.trim_end().to_string())
    } else {
        let v: Value = serde_json::from_str(&r.stdout).unwrap_or_default();
        let text = v.pointer("/hookSpecificOutput/additionalContext");
        text.and_then(Value::as_str).map(str::to_string)
    };
    let answer = text.map_or_else(|| json!({}), |text| json!({"followup_message": text}));
    HookResponse {
        exit_code: 0,
        stdout: format!("{answer}\n"),
        stderr: if r.exit_code == 0 {
            r.stderr
        } else {
            String::new()
        },
        cause: r.cause,
    }
}

/// `beforeShellExecution` stdout: a deny with the digest for a blocked command, else an allow.
pub fn cursor_output(r: &HookResponse) -> String {
    let body = if r.exit_code == 0 {
        json!({"permission": "allow"})
    } else {
        json!({
            "permission": "deny",
            "user_message": "preci held this command. The agent has been told why.",
            "agent_message": r.stderr.trim_end(),
        })
    };
    format!("{body}\n")
}

/// The response Cursor gets. Always exit 0 with JSON.
pub fn finish(r: HookResponse) -> HookResponse {
    HookResponse {
        exit_code: 0,
        stdout: cursor_output(&r),
        stderr: if r.exit_code == 0 {
            r.stderr
        } else {
            String::new()
        },
        cause: r.cause,
    }
}
