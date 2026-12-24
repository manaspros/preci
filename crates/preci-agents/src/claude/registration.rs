//! Is the preci MCP server registered in Claude Code, and what does it run?
//!
//! Read from Claude Code's own config file. Nothing is started: `claude mcp get` reports whether
//! the server connects, so it may run it.
//!
//! - <https://code.claude.com/docs/en/mcp> ("MCP installation scopes"): user scope is stored in
//!   `~/.claude.json`, project scope in `.mcp.json` in the project root.
//! - Not documented, observed with the `claude` command (2026-12-22): with `CLAUDE_CONFIG_DIR`
//!   set the file is `$CLAUDE_CONFIG_DIR/.claude.json`; a server is
//!   `mcpServers.<name> = {"type": "stdio", "command": …, "args": […]}`; adding a name that
//!   exists and removing one that does not both exit 1.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::owned::{Extra, json_extra, server_of};
use crate::{Edit, EditKind, jsonpatch};

/// What Claude Code's config says about the server named `preci`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Registration {
    /// The config file is not there or cannot be read, so preci cannot tell.
    Unknown,
    Missing,
    Runs {
        command: String,
        args: Vec<String>,
    },
}

/// `CLAUDE_CONFIG_DIR` as an absolute path, when it is set to something.
pub fn config_dir_var() -> Option<OsString> {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty())?;
    Some(absolute(Path::new(&dir)).into_os_string())
}

/// `path` made absolute against the current folder, so a record of it works from any folder.
pub(crate) fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Where a registration lives. The edit's `file` names the settings file beside it.
pub(crate) enum Home {
    /// User scope, in the default place (`~/.claude.json`).
    Default(PathBuf),
    /// User scope, under this `CLAUDE_CONFIG_DIR`.
    Dir(PathBuf),
    /// Project scope, in this repo.
    Project(PathBuf),
}

impl Home {
    /// `None` when `edit` is not preci's registration in Claude Code.
    pub fn of(edit: &Edit, home: &Path) -> Option<Home> {
        let EditKind::Command { argv, .. } = &edit.kind else {
            return None;
        };
        if edit.preci_id != "claude.mcp" {
            return None;
        }
        let dir = edit.file.parent()?.to_path_buf();
        if argv.windows(2).any(|w| w == ["--scope", "project"]) {
            return Some(Home::Project(dir.parent()?.to_path_buf()));
        }
        let moved = config_dir_var().is_some_and(|d| Path::new(&d) == dir);
        Some(if dir == home.join(".claude") && !moved {
            Home::Default(home.to_path_buf())
        } else {
            Home::Dir(dir)
        })
    }

    /// The config file that holds the registration.
    pub fn file(&self) -> PathBuf {
        match self {
            Home::Default(home) => home.join(".claude.json"),
            Home::Dir(dir) => dir.join(".claude.json"),
            Home::Project(root) => root.join(".mcp.json"),
        }
    }

    /// What the entry holds besides what `claude mcp add` wrote for preci.
    pub fn extra(&self) -> Option<Extra> {
        let config = jsonpatch::read_value(&std::fs::read(self.file()).ok()?)?;
        json_extra(&config["mcpServers"]["preci"], &Value::Null)
    }

    pub fn read(&self) -> Registration {
        let project = matches!(self, Home::Project(_));
        let bytes = match std::fs::read(self.file()) {
            Ok(b) => b,
            // Claude Code writes `.mcp.json` only for a registration, but `.claude.json` always.
            Err(e) if project && e.kind() == std::io::ErrorKind::NotFound => {
                return Registration::Missing;
            }
            Err(_) => return Registration::Unknown,
        };
        let Some(config) = jsonpatch::read_value(&bytes) else {
            return Registration::Unknown;
        };
        let server = &config["mcpServers"]["preci"];
        if server.is_null() {
            return Registration::Missing;
        }
        let (command, args) = server_of(server);
        Registration::Runs { command, args }
    }

    /// Make `claude` act on this place, whatever folder and environment preci runs in.
    pub fn prepare(&self, command: &mut Command) {
        match self {
            Home::Default(_) => {
                command.env_remove("CLAUDE_CONFIG_DIR");
            }
            Home::Dir(dir) => {
                command.env("CLAUDE_CONFIG_DIR", dir);
            }
            Home::Project(root) => {
                command.current_dir(root);
            }
        }
    }

    /// `argv` as a line to paste in a terminal that acts on this place.
    pub fn by_hand(&self, argv: &[String]) -> String {
        let line = argv.join(" ");
        match self {
            Home::Default(_) => line,
            Home::Dir(d) if cfg!(windows) => {
                format!("$env:CLAUDE_CONFIG_DIR='{}'; {line}", d.display())
            }
            Home::Dir(d) => format!("CLAUDE_CONFIG_DIR='{}' {line}", d.display()),
            Home::Project(root) => format!("cd \"{}\"; {line}", root.display()),
        }
    }
}
