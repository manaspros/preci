//! The Cursor adapter (beta): a shell hook and the MCP server.
//!
//! # Cursor facts this adapter relies on (checked 2026-12-22)
//!
//! Sources: <https://cursor.com/docs/hooks.md> and <https://cursor.com/docs/context/mcp>. Both
//! answer with a permanent redirect (HTTP 308) to
//! <https://docs.grok.com/build/agents-window/hooks.md> and
//! <https://docs.grok.com/build/agents-window/mcp>. The redirect is sent by cursor.com itself and
//! the pages keep Cursor's paths, but they call the product "Grok Build" and name no publisher,
//! so **preci could not confirm that they describe the Cursor app**.
//! - `~/.cursor/hooks.json` is `{"version": 1, "hooks": {"<event>": [entry]}}`. An entry has
//!   `command` (a string), optional `matcher` (a regex; for `beforeShellExecution`, against the
//!   whole command), `timeout` in seconds and `failClosed` (default false).
//! - `beforeShellExecution` gets `command`, `cwd` and `workspace_roots`, and answers
//!   `{"permission": "allow"|"deny", "user_message": ..., "agent_message": ...}`.
//! - Exit 0 uses the JSON; exit 2 blocks; other failures let the command run, except that
//!   invalid JSON from a permission hook blocks. preci therefore always prints JSON and exits 0.
//! - Cursor can also load Claude Code hooks from `.claude/settings*.json` (on by default).
//! - MCP servers are in `~/.cursor/mcp.json` under `mcpServers`.
//! - **Not documented: which shell runs `command`.** As for Codex, preci quotes the path on Unix
//!   and on Windows writes the bare forward-slash path, refusing one that would need quoting.
//!
//! Not tried against a real Cursor session (it needs an account).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::claude::hook::HookResponse;
use crate::claude::on_path;
use crate::{Edit, EditKind, Error, InstallCtx, Part, Result};

/// Above preci's own 25 minute fail-open limit. Without it Cursor applies its own, unstated one.
const TIMEOUT_SECS: u64 = 1560;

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

    fn command_line(&self, exe: &Path) -> Result<String> {
        const SUB: &str = "hook cursor before-shell-execution";
        let path = exe.to_string_lossy();
        if !self.windows.unwrap_or(cfg!(windows)) {
            let mut quoted = String::new();
            for c in path.chars() {
                if matches!(c, '"' | '\\' | '$' | '`') {
                    quoted.push('\\');
                }
                quoted.push(c);
            }
            return Ok(format!("\"{quoted}\" {SUB}"));
        }
        let path = path.replace('\\', "/");
        let plain = !path.is_empty()
            && path.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '/' | ':' | '_' | '-' | '.' | '+' | '@')
            });
        if !plain {
            return Err(Error::Other(format!(
                "preci cannot add itself to Cursor because preci is installed at {path}. Cursor runs the hook command as one string, and a path with spaces or special characters is not safe there. Install preci to a path without spaces (for example C:/tools/preci/preci.exe), then run `preci add cursor`."
            )));
        }
        Ok(format!("{path} {SUB}"))
    }
}

impl Part for CursorPart {
    fn name(&self) -> &'static str {
        "cursor"
    }

    fn describe(&self) -> &'static str {
        "Adds preci's push hook and MCP server to Cursor (beta)."
    }

    fn detect(&self) -> bool {
        on_path("cursor") || crate::home_dir().is_some_and(|h| h.join(".cursor").is_dir())
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        let dir = self.cursor_home(ctx);
        let hooks = dir.join("hooks.json");
        // First, so that a path preci cannot write stops the install before any file changes.
        let command = self.command_line(&ctx.preci_exe)?;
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
        Ok(edits)
    }
}

/// Cursor's stdin as the shared decision code reads it. Input preci cannot read is passed on
/// unchanged and matches nothing.
pub fn claude_payload(stdin: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(stdin) else {
        return stdin.to_string();
    };
    let cwd = v["cwd"]
        .as_str()
        .filter(|c| !c.is_empty())
        .or_else(|| v["workspace_roots"][0].as_str());
    let tool = if cfg!(windows) { "PowerShell" } else { "Bash" };
    json!({"tool_name": tool, "tool_input": {"command": v["command"]}, "cwd": cwd}).to_string()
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
