//! `preci add mcp`: register the preci MCP server in Claude Code and/or Codex, and nothing else
//! (no hooks, no skill). Whichever of the two CLIs is present gets the registration.
//!
//! The registration commands are the same ones `preci add claude` and `preci add codex` use
//! (see the notes at the top of those modules).

use std::path::{Path, PathBuf};

use ::toml_edit::{Array, Item, Table, value};

use crate::claude::on_path;
use crate::claude::registration::absolute;
use crate::codex::CodexPart;
use crate::{Edit, EditKind, InstallCtx, Part, Result};

/// Which agents get the MCP registration.
#[derive(Debug, Clone, Default)]
pub struct McpPart {
    /// The `claude` program to run, when Claude Code is present.
    claude: Option<String>,
    /// Register in Codex. `Some(home)` overrides where Codex keeps its config.
    codex: Option<Option<PathBuf>>,
    /// The user's `CLAUDE_CONFIG_DIR`, as for [`crate::claude::ClaudePart::config_dir`].
    claude_dir: Option<PathBuf>,
}

/// The agents an [`McpPart`] registers in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTarget {
    Claude,
    Codex,
}

impl McpPart {
    /// Register in every agent CLI found on this machine.
    pub fn detected() -> McpPart {
        McpPart {
            claude: on_path("claude").then(|| "claude".to_string()),
            codex: CodexPart::new().detect().then_some(None),
            claude_dir: None,
        }
    }

    /// Register nowhere (tests build on this).
    pub fn none() -> McpPart {
        McpPart::default()
    }

    /// Register in Claude Code through this program.
    pub fn with_claude(mut self, program: impl Into<String>) -> McpPart {
        self.claude = Some(program.into());
        self
    }

    /// Register in Codex, in this Codex home (or the default one for `None`).
    pub fn with_codex(mut self, home: Option<PathBuf>) -> McpPart {
        self.codex = Some(home);
        self
    }

    /// The user's `CLAUDE_CONFIG_DIR`. The recorded edit must name the same file as the one of
    /// `preci add claude`, or the two would not count as one shared registration.
    pub fn claude_config_dir(mut self, dir: Option<std::ffi::OsString>) -> McpPart {
        self.claude_dir = dir
            .filter(|d| !d.is_empty())
            .map(|d| absolute(Path::new(&d)));
        self
    }

    pub fn targets(&self) -> Vec<McpTarget> {
        let mut t = Vec::new();
        if self.claude.is_some() {
            t.push(McpTarget::Claude);
        }
        if self.codex.is_some() {
            t.push(McpTarget::Codex);
        }
        t
    }
}

impl Part for McpPart {
    fn name(&self) -> &'static str {
        "mcp"
    }

    fn describe(&self) -> &'static str {
        "Registers preci's search tools (MCP server) in Claude Code and Codex, with no hooks."
    }

    fn detect(&self) -> bool {
        !self.targets().is_empty()
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        let abs = ctx.preci_exe.to_string_lossy().into_owned();
        let mut edits = Vec::new();
        // The edits are identical to the ones `preci add claude` / `preci add codex` plan (same
        // ids, same command, same value), so the install framework treats the registration as
        // shared: whichever part installs first makes it, the other only records that it needs
        // it, and it is undone when the last of them is removed.
        if let Some(claude) = &self.claude {
            let argv = |parts: &[&str]| -> Vec<String> {
                std::iter::once(claude.clone())
                    .chain(parts.iter().map(|p| (*p).to_string()))
                    .collect()
            };
            let mut add = argv(&[
                "mcp",
                "add",
                "--transport",
                "stdio",
                "--scope",
                "user",
                "preci",
                "--",
            ]);
            add.push(abs.clone());
            add.push("mcp".into());
            edits.push(Edit {
                file: self
                    .claude_dir
                    .clone()
                    .unwrap_or_else(|| ctx.home.join(".claude"))
                    .join("settings.json"),
                kind: EditKind::Command {
                    argv: add,
                    undo: argv(&["mcp", "remove", "preci", "--scope", "user"]),
                },
                preci_id: "claude.mcp".into(),
            });
        }
        if let Some(home) = &self.codex {
            let part = home
                .as_ref()
                .map_or_else(CodexPart::new, |h| CodexPart::new().with_codex_home(h));
            let mut server = Table::new();
            server.insert("command", value(abs));
            let mut args = Array::new();
            args.push("mcp");
            server.insert("args", value(args));
            edits.push(Edit {
                file: part.codex_home(ctx).join("config.toml"),
                kind: EditKind::TomlInsert {
                    table: "mcp_servers.preci".into(),
                    value: Item::Table(server),
                },
                preci_id: "codex.mcp".into(),
            });
        }
        Ok(edits)
    }
}
