//! Building the `Command` for an install edit.
//!
//! On Unix this is plain `Command::new(program)`. On Windows, `CreateProcess` only finds
//! `.exe` files, but agent CLIs are often `.cmd` shims (`claude.cmd`, `codex.cmd`), so the
//! program is resolved through PATH and PATHEXT first, and `.cmd`/`.bat` files are run through
//! `cmd /C` with their arguments quoted for `cmd`.

use std::process::Command;

#[cfg(not(windows))]
pub(crate) fn command_for(program: &str, args: &[String]) -> Result<Command, String> {
    let mut command = preci_core::proc::command(program);
    command.args(args);
    Ok(command)
}

#[cfg(windows)]
pub(crate) fn command_for(program: &str, args: &[String]) -> Result<Command, String> {
    use std::os::windows::process::CommandExt;

    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    let resolved = find_program(program, &path_var, &pathext);
    let target = resolved.as_deref().unwrap_or(std::path::Path::new(program));
    let is_batch = target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    if !is_batch {
        let mut command = preci_core::proc::command(target);
        command.args(args);
        return Ok(command);
    }

    let mut line = quote_for_cmd(&target.to_string_lossy())?;
    for arg in args {
        line.push(' ');
        line.push_str(&quote_for_cmd(arg)?);
    }
    // `/s` strips the outer quotes we add, so every inner quote is kept as written.
    let mut command = preci_core::proc::command("cmd.exe");
    command
        .args(["/d", "/s", "/c"])
        .raw_arg(format!("\"{line}\""));
    Ok(command)
}

/// Quote one word for `cmd.exe`. Characters that cannot be made literal inside a batch-file
/// command line (`"`, `%`, line breaks) are refused rather than risking a different command.
#[cfg(windows)]
fn quote_for_cmd(word: &str) -> Result<String, String> {
    if word.contains(['"', '%', '\n', '\r']) {
        return Err(format!(
            "`{word}` contains a quote, percent sign or line break, which cannot be passed safely \
             to a .cmd file"
        ));
    }
    let needs_quotes = word.is_empty()
        || word.contains([
            ' ', '\t', '&', '|', '<', '>', '^', '(', ')', '!', ',', ';', '=',
        ]);
    Ok(if needs_quotes {
        format!("\"{word}\"")
    } else {
        word.to_string()
    })
}

/// Find `program` the way a Windows shell would: in each PATH directory (or just where it
/// points, when it already has a directory part), trying PATHEXT extensions in order. Only
/// runnable types (`.exe`, `.com`, `.bat`, `.cmd`) are accepted.
#[cfg(windows)]
pub(crate) fn find_program(
    program: &str,
    path_var: &std::ffi::OsStr,
    pathext: &str,
) -> Option<std::path::PathBuf> {
    use std::path::{Path, PathBuf};

    let given = Path::new(program);
    let has_dir = given.is_absolute() || given.components().count() > 1;
    let dirs: Vec<PathBuf> = if has_dir {
        vec![PathBuf::new()]
    } else {
        std::env::split_paths(path_var).collect()
    };
    let runnable = |ext: &str| {
        ["exe", "com", "bat", "cmd"]
            .iter()
            .any(|r| ext.trim_start_matches('.').eq_ignore_ascii_case(r))
    };
    let exts: Vec<&str> = pathext
        .split(';')
        .filter(|e| !e.is_empty() && runnable(e))
        .collect();

    for dir in dirs {
        let base = dir.join(program);
        let has_runnable_ext = given
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(runnable);
        if has_runnable_ext && base.is_file() {
            return Some(base);
        }
        for ext in &exts {
            let mut name = base.clone().into_os_string();
            name.push(ext);
            let candidate = PathBuf::from(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn find_program_walks_path_then_pathext() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("tool.cmd"), "@echo off\r\n").unwrap();
        fs::write(b.join("tool.exe"), "").unwrap();
        fs::write(b.join("other.txt"), "").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();

        // The first PATH directory wins, even though `.exe` ranks first in PATHEXT.
        let found = find_program("tool", &path, ".EXE;.CMD").unwrap();
        assert!(
            found
                .to_string_lossy()
                .eq_ignore_ascii_case(&a.join("tool.cmd").to_string_lossy()),
            "{found:?}"
        );
        // A name that already has a runnable extension is used as written.
        assert_eq!(
            find_program("tool.exe", &path, ".EXE;.CMD").unwrap(),
            b.join("tool.exe")
        );
        // Non-runnable extensions and unknown names are not found.
        assert!(find_program("other", &path, ".TXT;.EXE").is_none());
        assert!(find_program("missing", &path, ".EXE;.CMD").is_none());
    }

    #[test]
    fn quoting_refuses_unsafe_characters() {
        assert_eq!(quote_for_cmd("plain").unwrap(), "plain");
        assert_eq!(quote_for_cmd("two words").unwrap(), "\"two words\"");
        assert_eq!(quote_for_cmd("a&b").unwrap(), "\"a&b\"");
        assert!(quote_for_cmd("100%").is_err());
        assert!(quote_for_cmd("say \"hi\"").is_err());
    }
}
