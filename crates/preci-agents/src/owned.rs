//! Telling preci's own entries apart from everyone else's, by what they run and not by exact
//! value, so an entry is still recognised after the user edited it, after preci moved, and
//! without an install record. Entries that only look similar are not preci's.

use std::path::Path;

use serde_json::Value;

use crate::{Edit, EditKind};

/// Where Codex keeps the preci MCP server, as a dotted path in `config.toml`.
pub(crate) const MCP_TABLE: &str = "mcp_servers.preci";

/// Where Copilot CLI and Cursor keep it, as a JSON pointer.
pub(crate) const MCP_POINTER: &str = "/mcpServers/preci";

/// Command line of the MCP server that `bytes` has where the planned `edit` puts preci's.
pub(crate) fn server_in(edit: &Edit, bytes: &[u8]) -> Option<(String, Vec<String>)> {
    match &edit.kind {
        EditKind::TomlInsert { table, .. } if table == MCP_TABLE => {
            crate::toml_edit::server_at(bytes, table)
        }
        EditKind::JsonInsert { pointer, .. } if pointer == MCP_POINTER => {
            let root = crate::jsonpatch::read_value(bytes)?;
            root.pointer(pointer).map(server_of)
        }
        _ => None,
    }
}

/// What a server entry of a JSON config runs: its command and arguments, or its address.
pub(crate) fn server_of(entry: &Value) -> (String, Vec<String>) {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let program = entry.get("command").or_else(|| entry.get("url"));
    let args = entry.get("args").and_then(Value::as_array);
    (
        program.map(text).unwrap_or_default(),
        args.map(|a| a.iter().map(text).collect())
            .unwrap_or_default(),
    )
}

/// `preci hook <agent> <event>`, as one of the hooks preci writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HookId {
    agent: String,
    event: String,
    /// The program the planned entry starts.
    pub program: String,
}

impl HookId {
    /// The hook a planned JSON edit adds. `None` for any other JSON value.
    pub fn of(edit: &Edit) -> Option<HookId> {
        let EditKind::JsonInsert { value, .. } = &edit.kind else {
            return None;
        };
        let handler = match value.get("hooks")?.as_array()?.as_slice() {
            [one] => one,
            _ => return None,
        };
        let (program, args) = split_handler(handler)?;
        match args.as_slice() {
            [hook, agent, event] if hook == "hook" => Some(HookId {
                agent: agent.clone(),
                event: event.clone(),
                program,
            }),
            _ => None,
        }
    }

    /// The program `handler` starts, when the handler is this hook of preci's.
    pub fn program_in(&self, handler: &Value) -> Option<String> {
        let (program, args) = split_handler(handler)?;
        let ours = args == ["hook", self.agent.as_str(), self.event.as_str()]
            && is_ours(&program, &self.program);
        ours.then_some(program)
    }
}

/// A hook that is an entry of its own in the array of its event: Copilot CLI names the program and
/// the arguments, Cursor has one command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlatHook {
    /// The key that holds the program.
    pub key: &'static str,
    args: String,
    /// The program the planned entry starts.
    pub program: String,
}

impl FlatHook {
    /// The hook a planned JSON edit adds. `None` for any other JSON value.
    pub fn of(edit: &Edit) -> Option<FlatHook> {
        match &edit.kind {
            EditKind::JsonInsert { value, .. } => FlatHook::read(value),
            _ => None,
        }
    }

    fn read(entry: &Value) -> Option<FlatHook> {
        if let Some(exec) = entry.get("exec").and_then(Value::as_str) {
            let args = entry.get("args")?.as_array()?.iter();
            let args = args.map(Value::as_str).collect::<Option<Vec<_>>>()?;
            return args.starts_with(&["hook", "copilot"]).then(|| FlatHook {
                key: "exec",
                args: args.join(" "),
                program: exec.to_string(),
            });
        }
        let line = entry.get("command")?.as_str()?;
        let at = line.rfind(" hook cursor ")?;
        Some(FlatHook {
            key: "command",
            args: line[at..].trim().to_string(),
            program: single_program(&line[..at])?,
        })
    }

    /// The program `entry` starts, when the entry is this hook of preci's.
    pub fn program_in(&self, entry: &Value) -> Option<String> {
        let found = FlatHook::read(entry)?;
        let ours = (found.key, &found.args) == (self.key, &self.args)
            && is_ours(&found.program, &self.program);
        ours.then_some(found.program)
    }
}

/// The agents whose hook is one string for a shell, inside a group as in Claude Code.
const IN_ONE_LINE: [&str; 4] = ["codex", "grok", "droid", "devin"];

/// Program and arguments of a command handler: exec form (`command` + `args`, Claude Code) or
/// one string ending in the arguments ([`IN_ONE_LINE`]; Codex's `commandWindows` is what runs on Windows). `None`
/// when one of the strings does anything else, on whatever system.
fn split_handler(handler: &Value) -> Option<(String, Vec<String>)> {
    let command = handler.get("command")?.as_str()?;
    if let Some(args) = handler.get("args").and_then(Value::as_array) {
        let args = args
            .iter()
            .map(|a| a.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()?;
        return Some((command.to_string(), args));
    }
    let read = |line: &str| {
        let at = IN_ONE_LINE
            .iter()
            .find_map(|agent| line.rfind(&format!(" hook {agent} ")))?;
        let args: Vec<String> = line[at..].split_whitespace().map(str::to_string).collect();
        Some((single_program(&line[..at])?, args))
    };
    let unix = read(command)?;
    let Some(line) = handler.get("commandWindows").and_then(Value::as_str) else {
        return Some(unix);
    };
    let windows = read(line).filter(|(_, args)| *args == unix.1)?;
    Some(if cfg!(windows) { windows } else { unix })
}

/// The program that `text`, the start of a shell's command line, names. `None` when it is more
/// than one word: then the line also does something that preci did not write.
fn single_program(text: &str) -> Option<String> {
    let word = text.trim();
    let mut chars = word.chars();
    let whole = match chars.next()? {
        '"' => loop {
            match chars.next()? {
                '"' => break chars.next().is_none(),
                '$' | '`' => return None,
                '\\' if chars.as_str().starts_with(['"', '\\', '$', '`']) => {
                    chars.next();
                }
                _ => {}
            }
        },
        '\'' => word.len() > 1 && word[1..].find('\'') == Some(word.len() - 2),
        _ => !word.contains(|c: char| c.is_whitespace() || ";&|<>()$`\"'*?{}[]!#=".contains(c)),
    };
    whole.then(|| unquote(word))
}

/// The first command line in a hooks file that calls a hook of preci's together with something
/// else. preci did not write it, so it is not preci's to change.
pub(crate) fn line_of_others(bytes: &[u8]) -> Option<String> {
    fn calls(line: &str) -> bool {
        let Some(at) = line.rfind(" hook ") else {
            return false;
        };
        let (before, words) = (&line[..at], line[at..].split_whitespace());
        let words: Vec<&str> = words.skip(1).collect();
        let program = before.trim_end().trim_end_matches(['"', '\'']);
        let program = program.rsplit(['/', '\\', ' ']).next().unwrap_or_default();
        ["preci", "preci.exe"].contains(&program.to_ascii_lowercase().as_str())
            && words.first().is_some_and(|agent| {
                ["claude", "copilot", "cursor", "qwen"].contains(agent)
                    || IN_ONE_LINE.contains(agent)
            })
            && (words.len() != 2 || single_program(before).is_none())
    }
    fn find(value: &Value) -> Option<String> {
        match value {
            Value::String(line) => calls(line).then(|| line.clone()),
            Value::Array(items) => items.iter().find_map(find),
            Value::Object(items) => items.values().find_map(find),
            _ => None,
        }
    }
    let root = crate::jsonpatch::read_value(bytes)?;
    // Droid's file has the events at its top.
    find(root.get("hooks").unwrap_or(&root))
}

/// What a server entry holds besides what preci writes: a variable that the user set, say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Extra {
    /// The keys, without their values, which can be secret.
    pub names: String,
    /// The entry as text.
    pub text: String,
}

/// The [`Extra`] of preci's server in the file that `edit` changes.
pub(crate) fn server_extra(edit: &Edit, bytes: &[u8]) -> Option<Extra> {
    match &edit.kind {
        EditKind::TomlInsert { table, value } if table == MCP_TABLE => {
            crate::toml_edit::extra_at(bytes, table, value)
        }
        EditKind::JsonInsert { pointer, value } if pointer == MCP_POINTER => json_extra(
            crate::jsonpatch::read_value(bytes)?.pointer(pointer)?,
            value,
        ),
        _ => None,
    }
}

pub(crate) fn json_extra(entry: &Value, planned: &Value) -> Option<Extra> {
    let own = |key: &str, value: &Value| {
        ["type", "command", "args"].contains(&key)
            || planned.get(key) == Some(value)
            || value.as_object().is_some_and(|m| m.is_empty())
    };
    let names = entry.as_object()?.iter();
    let names: Vec<&str> = names
        .filter(|(key, value)| !own(key, value))
        .map(|(key, _)| key.as_str())
        .collect();
    (!names.is_empty()).then(|| Extra {
        names: names.join(", "),
        text: format!("{entry:#}\n"),
    })
}

/// The word inside double quotes, with the shell's escapes undone.
pub(crate) fn unquote(word: &str) -> String {
    let word = word.trim();
    let Some(inner) = word.strip_prefix('"').and_then(|w| w.strip_suffix('"')) else {
        return word.trim_matches('\'').to_string();
    };
    let mut out = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('\\', Some('"' | '\\' | '$' | '`')) => out.extend(chars.next()),
            _ => out.push(c),
        }
    }
    out
}

/// Whether `program` is preci: named `preci`, or the very program preci was going to write.
fn is_ours(program: &str, planned: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    lower == "preci" || lower == "preci.exe" || same_program(program, planned)
}

/// Whether an MCP server with this command line is preci's.
pub(crate) fn is_our_server(command: &str, args: &[String], planned: &str) -> bool {
    args == ["mcp"] && is_ours(command, planned)
}

/// Whether two spellings name the same program file.
pub fn same_program(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if cfg!(windows) {
        let norm = |p: &str| p.replace('\\', "/").to_lowercase();
        return norm(a) == norm(b);
    }
    false
}

/// Whether `program` can be started: the file exists, or a bare name is on PATH.
pub fn program_exists(program: &str) -> bool {
    if program.contains(['/', '\\']) {
        Path::new(program).is_file()
    } else {
        crate::claude::on_path(program)
    }
}

/// The program a planned MCP edit registers.
pub(crate) fn planned_server(edit: &Edit) -> Option<String> {
    match &edit.kind {
        EditKind::JsonInsert { pointer, value } if pointer == MCP_POINTER => {
            value.get("command")?.as_str().map(str::to_string)
        }
        EditKind::TomlInsert { table, value } if table == MCP_TABLE => value
            .as_table_like()?
            .get("command")?
            .as_str()
            .map(str::to_string),
        EditKind::Command { argv, .. } if edit.preci_id == "claude.mcp" => {
            argv.iter().skip_while(|a| *a != "--").nth(1).cloned()
        }
        _ => None,
    }
}

/// Whether the edit is one of the on/off switches in preci's own settings file.
pub(crate) fn is_switch(edit: &Edit) -> bool {
    edit.preci_id.starts_with("settings.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id() -> HookId {
        HookId {
            agent: "codex".into(),
            event: "stop".into(),
            program: "C:/tools/preci-copy.exe".into(),
        }
    }

    #[test]
    fn codex_command_strings_are_recognised_with_and_without_quotes() {
        for (command, ours) in [
            ("\"/opt/my tools/preci\" hook codex stop", true),
            ("/opt/preci hook codex stop", true),
            ("C:/tools/preci-copy.exe hook codex stop", true),
            ("/opt/preci hook codex stop --mine", false),
            ("/opt/preci hook codex pre-tool-use", false),
            ("/opt/other hook codex stop", false),
            ("echo hi", false),
            ("'/opt/my tools/preci' hook codex stop", true),
            ("/bin/log && /opt/preci hook codex stop", false),
            ("\"/bin/log\" \"/opt/preci\" hook codex stop", false),
            ("'/bin/log' '/opt/preci' hook codex stop", false),
            ("/bin/log;/opt/preci hook codex stop", false),
            ("LEVEL=1 /opt/preci hook codex stop", false),
            ("X=/opt/preci hook codex stop", false),
            ("\"$(/bin/log)/preci\" hook codex stop", false),
            ("/bin/log\n/opt/preci hook codex stop", false),
        ] {
            let found = id().program_in(&json!({"type": "command", "command": command}));
            assert_eq!(found.is_some(), ours, "{command}");
        }
        // Each system has a line of its own, and both have to be preci's.
        let mixed = json!({
            "command": "/opt/preci hook codex stop",
            "commandWindows": "log.exe & C:/preci.exe hook codex stop",
        });
        assert_eq!(id().program_in(&mixed), None);
        let quoted = json!({"command": "\"/opt/my \\\"x\\\" tools/preci\" hook codex stop"});
        assert_eq!(
            id().program_in(&quoted).unwrap(),
            "/opt/my \"x\" tools/preci"
        );
    }
}
