//! `preci hook claude memory`: starts a plain build or test of Claude with `preci --`.
//!
//! Claude Code looks up its permission rules for the command that a hook hands back, and not for
//! the one that Claude wanted to run. So a new command could get past a deny rule, or past a
//! question to the person. This hook never answers for them: it returns no decision, and it changes
//! a command only when it has read all rules that could be about it and found none. Where the rules
//! are in the way but let the command run, Claude gets one line that names the safe command.
//! Otherwise, and whenever something can't be read, nothing happens. `preci --` itself keeps to the
//! rules as well, and this hook asks the same ([`crate::cmd::rules::Rules`]). So a command that it would not start,
//! or that it did not start, isn't changed.

use std::path::{Path, PathBuf};

use preci_agents::claude::hook::HookResponse;
use preci_discover::typed::{self, Syntax};
use serde_json::{Map, Value, json};

use crate::cmd::refused;
use crate::cmd::rules::{self, Rules};

pub(super) fn hook(stdin: &str) -> i32 {
    super::quiet_panics();
    let answer = std::panic::catch_unwind(|| {
        super::force_panic_for_tests();
        answer(stdin)
    });
    match answer {
        Ok(None) => 0,
        Ok(Some(response)) => super::emit(&response),
        Err(_) => {
            let cwd = super::payload_cwd(stdin);
            super::log_error("claude", cwd.as_deref(), "Memory", "panic");
            0
        }
    }
}

/// A command that can be started with `preci --`.
struct Candidate {
    input: Map<String, Value>,
    /// As Claude wrote it.
    text: String,
    words: Vec<String>,
    syntax: Syntax,
    cwd: PathBuf,
    mode: String,
}

fn answer(stdin: &str) -> Option<HookResponse> {
    let found = candidate(stdin)?;
    let safe = format!("{} -- {}", this_preci(found.syntax)?, found.text);
    let old = [found.text.clone(), found.words.join(" ")];
    let new = [safe.clone(), format!("preci -- {}", found.text)];
    let rules = Rules::here(&found.cwd).ok()?;
    if rules.sandbox
        || rules.against(&found.words, &found.cwd).is_some()
        || rules.stand_against(&old)
        || rules.stand_against(&new)
        || rules::told_by_flags()
        || refused::was(&found.words)
    {
        return None;
    }
    let as_it_was = match found.mode.as_str() {
        "bypassPermissions" => true,
        "default" | "acceptEdits" => rules.allow_both_or_none(&old, &new),
        "auto" => false,
        _ => return None,
    };
    if !as_it_was {
        return Some(HookResponse::context(
            "PreToolUse",
            &format!(
                "preci: next time start this with `{safe}`. The output and the exit code stay the same, and it is stopped before the computer runs out of memory."
            ),
        ));
    }
    let mut input = found.input;
    input.insert("command".into(), Value::String(safe));
    let body = json!({
        "hookSpecificOutput": {"hookEventName": "PreToolUse", "updatedInput": input}
    });
    Some(HookResponse {
        stdout: format!("{body}\n"),
        ..HookResponse::pass()
    })
}

/// The cheap part, which most commands don't pass: no file is read before the command is known to be
/// a plain one.
fn candidate(stdin: &str) -> Option<Candidate> {
    let payload: Value = serde_json::from_str(stdin).ok()?;
    let syntax = match payload["tool_name"].as_str()? {
        "Bash" => Syntax::Posix,
        "PowerShell" => Syntax::PowerShell,
        _ => return None,
    };
    let input = payload["tool_input"].as_object()?;
    let text = input.get("command")?.as_str()?.trim().to_string();
    let words = typed::one_command(&text, syntax)?;
    // `npm` can be a script there, for which PowerShell keeps the first `--` to itself. preci is none,
    // so the program behind it would get one more.
    if syntax == Syntax::PowerShell && words.iter().any(|w| w == "--") {
        return None;
    }
    let cwd = PathBuf::from(payload["cwd"].as_str()?);
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
    typed::known(root.unwrap_or(&cwd), &cwd, &words)?;
    starts(&words[0], &cwd).then_some(())?;
    Some(Candidate {
        input: input.clone(),
        mode: payload["permission_mode"].as_str()?.to_string(),
        text,
        words,
        syntax,
        cwd,
    })
}

/// Whether preci finds the program that the shell would start. A function or an alias of the
/// person's shell has no file.
fn starts(program: &str, cwd: &Path) -> bool {
    if program.contains(['/', '\\']) {
        let file = cwd.join(program);
        return preci_core::paths::is_script(&file)
            || (cfg!(windows) && ["exe", "cmd", "bat"].iter().any(|end| ends_in(&file, end)));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|dir| {
        let file = dir.join(program);
        if cfg!(windows) {
            ["exe", "cmd", "bat"].iter().any(|end| ends_in(&file, end))
        } else {
            file.is_file()
        }
    })
}

/// `gradlew` with `bat` for `gradlew.bat`, and `gradlew.bat` itself.
fn ends_in(file: &Path, end: &str) -> bool {
    let mut longer = file.as_os_str().to_owned();
    longer.push(format!(".{end}"));
    Path::new(&longer).is_file()
        || (file
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(end))
            && file.is_file())
}

/// How the shell calls the program that this hook is: `preci`, or its whole path.
fn this_preci(syntax: Syntax) -> Option<String> {
    let this = std::env::current_exe().ok()?;
    let real = this.canonicalize().ok()?;
    let name = format!("preci{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut all = std::env::split_paths(&path).map(|dir| dir.join(&name));
    // The first one is the one that the shell takes.
    let first = all.find(|file| file.is_file());
    if first.is_some_and(|f| f.canonicalize().is_ok_and(|f| f == real)) {
        return Some("preci".into());
    }
    let path = this.to_str()?;
    if path.contains(['\'', '\n']) {
        return None;
    }
    Some(match syntax {
        Syntax::Posix if cfg!(windows) => format!("'{}'", path.replace('\\', "/")),
        Syntax::Posix => format!("'{path}'"),
        Syntax::PowerShell => format!("& '{path}'"),
    })
}
