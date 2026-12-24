//! The GitHub Copilot CLI adapter (beta): hooks and MCP server.
//!
//! # Copilot CLI facts this adapter relies on (checked 2026-12-24)
//!
//! From <https://docs.github.com/en/copilot/reference/hooks-reference> and
//! <https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/use-hooks>:
//! - User hooks are `~/.copilot/hooks/*.json` (`$COPILOT_HOME/hooks/`). A file is
//!   `{"version": 1, "hooks": {"<Event>": [entry]}}`.
//! - A command entry may use `exec` + `args`, which starts the program with no shell, so a preci
//!   path with spaces needs no quoting. `timeoutSec` is in seconds (default 30).
//! - The PascalCase names `PreToolUse` and `Stop` get Claude-shaped, snake_case payloads; the
//!   shell tool is reported as `Bash` on every platform, PowerShell included, and the `matcher`
//!   `Bash` of a PascalCase `PreToolUse` covers both. So preci isn't started for other tools.
//! - PreToolUse: exit 0 with `{"permissionDecision":"deny","permissionDecisionReason":...}`
//!   denies. **Any other non-zero exit denies too**, so preci always exits 0. A timeout does not
//!   deny. There is no way to add context to an allowed call.
//! - Stop: `{"decision":"block","reason":...}` gives the agent another turn.
//! - Copilot also reads `.claude/settings.json` in a repository.
//!
//! From <https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers>
//! and <https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-config-dir-reference>:
//! - MCP servers are in `~/.copilot/mcp-config.json` under `mcpServers`, with `type: "local"`,
//!   `command`, `args` and `tools`. `COPILOT_HOME` moves the whole `~/.copilot` folder.
//!
//! Not tried against a real Copilot CLI session (it needs an account).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::claude::hook::{ANY_SHELL, HookResponse};
use crate::claude::on_path;
use crate::{Edit, EditKind, InstallCtx, Part, Result};

/// Above preci's own 25 minute fail-open limit.
const TIMEOUT_SECS: u64 = 1560;

/// Installs preci into the Copilot CLI.
#[derive(Debug, Clone, Default)]
pub struct CopilotPart {
    copilot_home: Option<PathBuf>,
}

impl CopilotPart {
    pub fn new() -> CopilotPart {
        CopilotPart::default()
    }

    /// Install into this folder instead of `$COPILOT_HOME` or `~/.copilot`.
    pub fn with_copilot_home(mut self, dir: impl AsRef<Path>) -> CopilotPart {
        self.copilot_home = Some(dir.as_ref().to_path_buf());
        self
    }

    pub fn copilot_home(&self, ctx: &InstallCtx) -> PathBuf {
        if let Some(dir) = &self.copilot_home {
            return dir.clone();
        }
        match std::env::var_os("COPILOT_HOME") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => ctx.home.join(".copilot"),
        }
    }
}

impl Part for CopilotPart {
    fn name(&self) -> &'static str {
        "copilot"
    }

    fn describe(&self) -> &'static str {
        "Adds preci's push hooks and MCP server to the Copilot CLI (beta)."
    }

    fn detect(&self) -> bool {
        on_path("copilot")
            || std::env::var_os("COPILOT_HOME").is_some_and(|d| Path::new(&d).is_dir())
            || crate::home_dir().is_some_and(|h| h.join(".copilot").is_dir())
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        let dir = self.copilot_home(ctx);
        let hooks = dir.join("hooks").join("preci.json");
        let exe = ctx.preci_exe.to_string_lossy().into_owned();
        let insert = |file: &Path, pointer: &str, id: &str, value: Value| Edit {
            file: file.to_path_buf(),
            kind: EditKind::JsonInsert {
                pointer: pointer.into(),
                value,
            },
            preci_id: id.into(),
        };
        let entry = |sub: &str| {
            json!({
                "type": "command",
                "exec": exe,
                "args": ["hook", "copilot", sub],
                "timeoutSec": TIMEOUT_SECS,
            })
        };
        // The MCP file goes first: a file preci cannot parse stops the install before any other
        // file is written.
        let mut edits = vec![insert(
            &dir.join("mcp-config.json"),
            "/mcpServers/preci",
            "copilot.mcp",
            json!({"type": "local", "command": exe, "args": ["mcp"], "tools": ["*"]}),
        )];
        if !crate::has_version(&hooks) {
            edits.push(insert(&hooks, "/version", "copilot.version", json!(1)));
        }
        let mut push = entry("pre-tool-use");
        push["matcher"] = "Bash".into();
        edits.push(insert(
            &hooks,
            "/hooks/PreToolUse/-",
            "copilot.pretooluse",
            push,
        ));
        edits.push(insert(
            &hooks,
            "/hooks/Stop/-",
            "copilot.stop",
            entry("stop"),
        ));
        Ok(edits)
    }
}

/// Copilot's stdin as the shared decision code reads it. Copilot calls every shell `Bash`, so on
/// Windows the command can be PowerShell or bash, and `tool_input` may arrive as a JSON string.
/// Input preci cannot read is passed on unchanged and matches nothing.
pub fn claude_payload(stdin: &str) -> String {
    let Ok(mut v) = serde_json::from_str::<Value>(stdin) else {
        return stdin.to_string();
    };
    if let Some(input) = v.get("tool_input").and_then(Value::as_str)
        && let Ok(parsed) = serde_json::from_str::<Value>(input)
    {
        v["tool_input"] = parsed;
    }
    if cfg!(windows) && v.get("tool_name").and_then(Value::as_str) == Some("Bash") {
        v["tool_name"] = ANY_SHELL.into();
    }
    v.to_string()
}

/// The text a non-blocking response meant for the agent.
fn context(r: &HookResponse) -> Option<String> {
    serde_json::from_str::<Value>(&r.stdout)
        .ok()?
        .pointer("/hookSpecificOutput/additionalContext")?
        .as_str()
        .map(str::to_string)
}

fn reason(r: &HookResponse) -> &str {
    match r.stderr.trim_end() {
        "" => "preci: the checks did not pass. Run `preci run --agent`.",
        text => text,
    }
}

/// PreToolUse stdout: a deny with the digest for a blocked call, otherwise nothing.
pub fn copilot_output(r: &HookResponse) -> String {
    if r.exit_code == 0 {
        return String::new();
    }
    format!(
        "{}\n",
        json!({"permissionDecision": "deny", "permissionDecisionReason": reason(r)})
    )
}

/// The PreToolUse response Copilot gets. Always exit 0: any other code denies the call.
pub fn finish_pre_tool_use(r: HookResponse) -> HookResponse {
    let stdout = copilot_output(&r);
    // Copilot has no context field here, so a warning can only go to stderr.
    let stderr = match (r.exit_code, context(&r)) {
        (0, Some(text)) => format!("{}{text}\n", r.stderr),
        (0, None) => r.stderr,
        _ => String::new(),
    };
    HookResponse {
        exit_code: 0,
        stdout,
        stderr,
        cause: r.cause,
    }
}

/// The Stop response Copilot gets: `decision: block` carries a message to the agent (once, the
/// next Stop has `stop_hook_active`).
pub fn finish_stop(r: HookResponse) -> HookResponse {
    let message = if r.exit_code == 0 {
        context(&r)
    } else {
        Some(reason(&r).to_string())
    };
    let stdout = message.map_or_else(String::new, |m| {
        format!("{}\n", json!({"decision": "block", "reason": m}))
    });
    HookResponse {
        exit_code: 0,
        stdout,
        stderr: if r.exit_code == 0 {
            r.stderr
        } else {
            String::new()
        },
        cause: r.cause,
    }
}
