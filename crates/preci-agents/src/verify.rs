//! Is an edit still in place, and does it still work? Everything that reports on an install asks
//! here, for the edits the manifest recorded and for the ones a part would make now.
//!
//! Read-only: nothing here writes a file or runs a command.

use std::path::Path;

use serde_json::Value;

use crate::claude::registration::{Home, Registration};
use crate::owned::{self, FlatHook, HookId, program_exists};
use crate::{Edit, EditKind, InstallCtx, command_line, githook, jsonpatch};

/// What a look at one edit found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditState {
    /// The edit is there. A hook entry counts when it runs preci, even if the user changed its
    /// timeout, say.
    Present,
    /// The edit is gone (the file, the key or the array element no longer exists).
    Missing,
    /// A file preci wrote whole holds something else. `works` is false when it is the git hook
    /// and no longer calls preci.
    Changed { works: bool },
    /// The edit is there, but the preci it calls is not.
    ProgramGone { program: String },
    /// An MCP server with preci's name that runs something else.
    Taken { runs: String },
    /// preci cannot tell without running something (a CLI command edit).
    Unchecked,
}

/// [`edit_state`], and for the registration in Claude Code what its config file says.
pub fn look(edit: &Edit, ctx: &InstallCtx) -> EditState {
    let Some(home) = Home::of(edit, &ctx.home) else {
        return edit_state(edit);
    };
    match home.read() {
        Registration::Unknown => EditState::Unchecked,
        Registration::Missing => EditState::Missing,
        Registration::Runs { command, args } => server_state(edit, &command, &args),
    }
}

fn server_state(edit: &Edit, command: &str, args: &[String]) -> EditState {
    let planned = owned::planned_server(edit).unwrap_or_default();
    if owned::is_our_server(command, args, &planned) {
        runs(command.to_string())
    } else {
        EditState::Taken {
            runs: command_line(command, args),
        }
    }
}

/// The state of an entry that is there and starts `program`.
fn runs(program: String) -> EditState {
    if program_exists(&program) {
        EditState::Present
    } else {
        EditState::ProgramGone { program }
    }
}

/// Look at `edit` on disk.
///
/// A file that cannot be read or parsed counts as [`EditState::Missing`]: preci's entry is not
/// usable there.
pub fn edit_state(edit: &Edit) -> EditState {
    let present = match &edit.kind {
        EditKind::Command { .. } => return EditState::Unchecked,
        EditKind::WriteFile { contents } => return file_state(edit, contents),
        _ if owned::planned_server(edit).is_some() => {
            let bytes = std::fs::read(&edit.file).ok();
            return match bytes.and_then(|b| owned::server_in(edit, &b)) {
                Some((command, args)) => server_state(edit, &command, &args),
                None => EditState::Missing,
            };
        }
        EditKind::JsonInsert { pointer, value } => {
            let root = || {
                let bytes = std::fs::read(&edit.file).ok()?;
                jsonpatch::read_value(&bytes)
            };
            let found = if let Some(hook) = HookId::of(edit) {
                root().map(|r| jsonpatch::hook_programs(&r, pointer, &hook))
            } else if let Some(hook) = FlatHook::of(edit) {
                root().map(|r| jsonpatch::flat_hook_programs(&r, pointer, &hook))
            } else if json_present(&edit.file, pointer, value) {
                return EditState::Present;
            } else {
                None
            };
            return match found.into_iter().flatten().next() {
                Some(program) => runs(program),
                None => EditState::Missing,
            };
        }
        EditKind::TomlInsert { table, value } => toml_present(&edit.file, table, value),
    };
    if present {
        EditState::Present
    } else {
        EditState::Missing
    }
}

fn file_state(edit: &Edit, contents: &str) -> EditState {
    let bytes = match std::fs::read(&edit.file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return EditState::Missing,
        Err(_) => return EditState::Changed { works: false },
    };
    let same = bytes == contents.as_bytes();
    if edit.preci_id != "git-hook.pre-push" {
        return if same {
            EditState::Present
        } else {
            EditState::Changed { works: true }
        };
    }
    let program = githook::program_called(&String::from_utf8_lossy(&bytes));
    let works = program.as_deref().is_some_and(program_exists);
    match program {
        Some(_) if works && (same || githook::is_script(&bytes)) => EditState::Present,
        Some(program) if githook::is_script(&bytes) => EditState::ProgramGone { program },
        _ => EditState::Changed { works },
    }
}

fn json_present(file: &Path, pointer: &str, value: &Value) -> bool {
    let Some(root) = std::fs::read(file)
        .ok()
        .and_then(|b| jsonpatch::read_value(&b))
    else {
        return false;
    };
    let Some(rest) = pointer.strip_prefix('/') else {
        return false;
    };
    let tokens: Vec<String> = rest
        .split('/')
        .map(|t| t.replace("~1", "/").replace("~0", "~"))
        .collect();
    let Some((last, parents)) = tokens.split_last() else {
        return false;
    };
    let mut cur = &root;
    for tok in parents {
        cur = match cur {
            Value::Object(map) => match map.get(tok) {
                Some(v) => v,
                None => return false,
            },
            Value::Array(arr) => match tok.parse::<usize>().ok().and_then(|i| arr.get(i)) {
                Some(v) => v,
                None => return false,
            },
            _ => return false,
        };
    }
    match cur {
        Value::Object(map) => map.get(last) == Some(value),
        // An append (`-`) or an insert at an index: the element may have moved since, so look
        // for it by value.
        Value::Array(arr) => arr.contains(value),
        _ => false,
    }
}

fn toml_present(file: &Path, table: &str, value: &toml_edit::Item) -> bool {
    let Ok(text) = std::fs::read_to_string(file) else {
        return false;
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return false;
    };
    let mut cur: &dyn toml_edit::TableLike = doc.as_table();
    let segs: Vec<&str> = table.split('.').collect();
    let Some((last, parents)) = segs.split_last() else {
        return false;
    };
    for seg in parents {
        match cur.get(seg).and_then(toml_edit::Item::as_table_like) {
            Some(t) => cur = t,
            None => return false,
        }
    }
    let rendered = |item: &toml_edit::Item| {
        item.as_value()
            .map(|v| v.to_string().trim().to_string())
            .unwrap_or_else(|| item.to_string().trim().to_string())
    };
    cur.get(last)
        .is_some_and(|found| rendered(found) == rendered(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn edit(file: PathBuf, kind: EditKind) -> Edit {
        Edit {
            file,
            kind,
            preci_id: "t".into(),
        }
    }

    #[test]
    fn json_array_append_is_found_by_value() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.json");
        let value = serde_json::json!({"matcher": "Bash", "hooks": []});
        let e = edit(
            file.clone(),
            EditKind::JsonInsert {
                pointer: "/hooks/PreToolUse/-".into(),
                value: value.clone(),
            },
        );
        assert_eq!(edit_state(&e), EditState::Missing, "no file");
        std::fs::write(&file, r#"{"hooks":{"PreToolUse":[]}}"#).unwrap();
        assert_eq!(edit_state(&e), EditState::Missing, "empty array");
        std::fs::write(
            &file,
            serde_json::json!({"hooks": {"PreToolUse": [{"other": 1}, value]}}).to_string(),
        )
        .unwrap();
        assert_eq!(edit_state(&e), EditState::Present);
    }

    #[test]
    fn json_object_key_must_hold_the_same_value() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.json");
        let e = edit(
            file.clone(),
            EditKind::JsonInsert {
                pointer: "/a/b".into(),
                value: serde_json::json!(1),
            },
        );
        std::fs::write(&file, r#"{"a":{"b":2}}"#).unwrap();
        assert_eq!(edit_state(&e), EditState::Missing);
        std::fs::write(&file, r#"{"a":{"b":1}}"#).unwrap();
        assert_eq!(edit_state(&e), EditState::Present);
        std::fs::write(&file, "not json").unwrap();
        assert_eq!(edit_state(&e), EditState::Missing);
    }

    #[test]
    fn toml_key_and_whole_file_edits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("c.toml");
        let e = edit(
            file.clone(),
            EditKind::TomlInsert {
                table: "guard.enabled".into(),
                value: toml_edit::value(false),
            },
        );
        std::fs::write(&file, "[guard]\nenabled = true\n").unwrap();
        assert_eq!(edit_state(&e), EditState::Missing);
        std::fs::write(&file, "[guard]\nenabled = false\n").unwrap();
        assert_eq!(edit_state(&e), EditState::Present);

        let whole = dir.path().join("hook");
        let w = edit(
            whole.clone(),
            EditKind::WriteFile {
                contents: "x\n".into(),
            },
        );
        assert_eq!(edit_state(&w), EditState::Missing);
        std::fs::write(&whole, "x\n").unwrap();
        assert_eq!(edit_state(&w), EditState::Present);
        std::fs::write(&whole, "changed\n").unwrap();
        assert_eq!(edit_state(&w), EditState::Changed { works: true });

        let c = edit(
            dir.path().join("none"),
            EditKind::Command {
                argv: vec!["x".into()],
                undo: vec!["y".into()],
            },
        );
        assert_eq!(edit_state(&c), EditState::Unchecked);
    }
}
