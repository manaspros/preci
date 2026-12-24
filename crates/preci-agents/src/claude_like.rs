//! Agents whose hooks are built like Claude Code's (all beta): one table, one [`Part`], one
//! translation in each direction.
//!
//! # Facts this adapter relies on (checked 2026-12-24)
//!
//! All of them have `PreToolUse` with `{"matcher", "hooks": [{"type": "command", ...}]}`, send one
//! JSON object on stdin and take exit code 2 as a no.
//!
//! **Grok Build in the terminal**, <https://docs.grok.com/build/features/hooks.md>: every file in
//! `~/.grok/hooks/` counts. The matcher is tested against the name of the tool, and Claude Code's
//! names work. The payload has camelCase keys. `{"decision": "deny", "reason"}` on stdout denies.
//! `PreToolUse` has 5 seconds unless `timeout` says more. What a `Stop` hook prints is ignored, so
//! there is none. `GROK_HOME` moves the folder.
//!
//! **Factory Droid**, <https://docs.factory.com/harness/hooks.md>: `~/.factory/hooks.json` has the
//! events at its top. An event there switches off the same event in `settings.json`, where the
//! user may have hooks, so preci goes where the event already is. `hooks/hooks.json` is the old
//! place, read only while `hooks.json` isn't there. Hooks in `settings.local.json` are added to
//! those of the other files and replace none, but `hooksDisabled` in any of the files turns off
//! all, see [`Like::switched_off`]. The shell tool is `Execute`.
//! Text that a `Stop` hook adds does not reach the model, only the reason of a block does.
//!
//! **Devin**, formerly Windsurf, <https://docs.devin.ai/cli/extensibility/hooks/overview>:
//! `hooks` in `~/.config/devin/config.json`, on Windows in `%APPDATA%\devin`. The shell tool is
//! `exec`. There is no `cwd` in the payload, but `DEVIN_PROJECT_DIR` is set. `PreToolUse` can't add
//! text for the model. The documentation warns of loops at `Stop`, see [`Like::turn`]. Devin also
//! loads the hooks of `~/.claude/settings.json`.
//!
//! **Qwen Code**,
//! <https://github.com/QwenLM/qwen-code/blob/main/docs/users/features/hooks.md>: `hooks` in
//! `~/.qwen/settings.json`. The shell tool is `run_shell_command`. A `timeout` of 1000 or more
//! counts as milliseconds. `args` starts the program without a shell. `PreToolUse` output needs a
//! `permissionDecision`; `allow` leaves the usual questions in place. `QWEN_HOME` moves the folder.
//!
//! Kiro is not here: its hooks have another format, and what ends its end-of-turn hook is not
//! documented. None of these was tried in a real session (they need an account).

use std::path::{Path, PathBuf};

use preci_core::paths::shown;
use serde_json::{Value, json};

use crate::claude::hook::{ANY_SHELL, HookResponse};
use crate::claude::on_path;
use crate::{Edit, EditKind, Error, InstallCtx, Part, Result, jsonpatch};

/// Above preci's own 25 minute limit.
const TIMEOUT_SECS: u64 = 1560;

/// What becomes of a text for the agent when the command goes ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Note {
    /// As in Claude Code: `additionalContext`.
    Context,
    /// The same, beside a `permissionDecision`.
    ContextOfAllow,
    /// Only the person can see it.
    Stderr,
}

/// How preci says no.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum No {
    /// Exit code 2, with the reason on stderr.
    Exit,
    /// `{"decision": "deny"}`.
    Decision,
}

/// One agent.
#[derive(Debug, PartialEq, Eq)]
pub struct Like {
    /// The name of the part, and the word after `preci hook`.
    pub name: &'static str,
    pub title: &'static str,
    describe: &'static str,
    /// Its config folder below the home folder.
    folder: &'static str,
    /// The variable that moves the folder.
    folder_var: Option<&'static str>,
    /// The file in it, and where in the file the events are.
    file: (&'static str, &'static str),
    matcher: &'static str,
    /// Whether an end-of-turn hook can do something there.
    pub stop: bool,
    /// Whether the documentation leaves open what ends a chain of blocked stops.
    pub guard_stop: bool,
    /// `args` beside `command`, and the timeout in milliseconds.
    exec: bool,
    /// The variable with the folder, for a payload without one.
    cwd_var: Option<&'static str>,
    no: No,
    note: Note,
}

pub static ALL: [Like; 4] = [
    Like {
        name: "grok",
        title: "Grok Build in the terminal",
        describe: "Adds preci's push hook to Grok Build in the terminal (beta).",
        folder: ".grok",
        folder_var: Some("GROK_HOME"),
        file: ("hooks/preci.json", "/hooks"),
        matcher: "Bash",
        stop: false,
        guard_stop: false,
        exec: false,
        cwd_var: Some("GROK_WORKSPACE_ROOT"),
        no: No::Decision,
        note: Note::Stderr,
    },
    Like {
        name: "droid",
        title: "Factory Droid",
        describe: "Adds preci's push hooks to Factory Droid (beta).",
        folder: ".factory",
        folder_var: None,
        file: ("hooks.json", ""),
        matcher: "Execute",
        stop: true,
        guard_stop: false,
        exec: false,
        cwd_var: Some("FACTORY_PROJECT_DIR"),
        no: No::Exit,
        note: Note::Context,
    },
    Like {
        name: "devin",
        title: "Devin",
        describe: "Adds preci's push hooks to Devin, formerly Windsurf (beta).",
        folder: ".config/devin",
        folder_var: None,
        file: ("config.json", "/hooks"),
        matcher: "^exec$",
        stop: true,
        guard_stop: true,
        exec: false,
        cwd_var: Some("DEVIN_PROJECT_DIR"),
        no: No::Exit,
        note: Note::Stderr,
    },
    Like {
        name: "qwen",
        title: "Qwen Code",
        describe: "Adds preci's push hooks to Qwen Code (beta).",
        folder: ".qwen",
        folder_var: Some("QWEN_HOME"),
        file: ("settings.json", "/hooks"),
        matcher: "^run_shell_command$",
        stop: true,
        guard_stop: false,
        exec: true,
        cwd_var: None,
        no: No::Exit,
        note: Note::ContextOfAllow,
    },
];

/// The agent called `name`.
pub fn by_name(name: &str) -> Option<&'static Like> {
    ALL.iter().find(|like| like.name == name)
}

fn read(file: &Path) -> Option<Value> {
    jsonpatch::read_value(&std::fs::read(file).ok()?)
}

/// The file with Droid's hooks alone. Making the new one would switch off what is in the old one.
fn droid_hooks(dir: &Path) -> PathBuf {
    let (new, old) = (dir.join("hooks.json"), dir.join("hooks/hooks.json"));
    if !new.exists() && old.exists() {
        old
    } else {
        new
    }
}

fn var(name: &str) -> Option<PathBuf> {
    let dir = std::env::var_os(name).filter(|v| !v.is_empty())?;
    Some(dir.into())
}

impl Like {
    /// Its config folder.
    pub fn folder(&self, home: &Path) -> PathBuf {
        if let Some(dir) = self.folder_var.and_then(var) {
            return crate::claude::registration::absolute(&dir);
        }
        if self.name == "devin" && cfg!(windows) {
            return crate::config_dir::roaming(home).join("devin");
        }
        home.join(self.folder)
    }

    /// The command is there, or the folder it makes.
    pub fn found(&self) -> bool {
        on_path(self.name) || crate::home_dir().is_some_and(|home| self.folder(&home).is_dir())
    }

    /// The file in `dir` that gets the hook for `event`, and the pointer to the event in it.
    fn place(&self, dir: &Path, event: &str) -> Result<(PathBuf, String)> {
        let (file, at) = self.file;
        let own = (dir.join(file), format!("{at}/{event}"));
        if self.name != "droid" {
            return Ok(own);
        }
        let own = (droid_hooks(dir), own.1);
        let shared = (dir.join("settings.json"), format!("/hooks/{event}"));
        if read(&own.0).is_some_and(|root| root.pointer(&own.1).is_some()) {
            return Ok(own);
        }
        let text = std::fs::read(&shared.0).unwrap_or_default();
        if text.iter().all(u8::is_ascii_whitespace) {
            return Ok(own);
        }
        let Some(root) = jsonpatch::read_value(&text) else {
            return Err(Error::Other(format!(
                "preci left Factory Droid as it is, because {} is not valid JSON. Hooks of yours in it could be switched off by preci's. Fix that file, or take the comments out, then run `preci add droid`.",
                shown(&shared.0)
            )));
        };
        Ok(match root.pointer(&shared.1) {
            Some(_) => shared,
            None => own,
        })
    }

    /// The file in the config folder `dir` that turns all hooks off, preci's too. Only Droid is
    /// known to have such a switch beside the hooks. The first file with it decides.
    pub fn switched_off(&self, dir: &Path) -> Option<PathBuf> {
        if self.name != "droid" {
            return None;
        }
        let places = [
            (dir.join("settings.local.json"), "/hooks/hooksDisabled"),
            (droid_hooks(dir), "/hooksDisabled"),
            (dir.join("settings.json"), "/hooks/hooksDisabled"),
        ];
        let (file, off) = places.into_iter().find_map(|(file, at)| {
            let off = read(&file)?.pointer(at)?.as_bool()?;
            Some((file, off))
        })?;
        off.then_some(file)
    }

    /// The payload as the shared decision code reads it. The matcher has already picked the shell
    /// tool, so its name does not matter here, and none of them says which shell it is. Input that preci can't read is passed on as it is
    /// and matches nothing.
    pub fn claude_payload(&self, stdin: &str, get: &dyn Fn(&str) -> Option<String>) -> String {
        let Ok(v) = serde_json::from_str::<Value>(stdin) else {
            return stdin.to_string();
        };
        let either = |snake: &str, camel: &str| v.get(snake).or_else(|| v.get(camel)).cloned();
        let mut input = either("tool_input", "toolInput").unwrap_or_default();
        if let Some(parsed) = input.as_str().and_then(|s| serde_json::from_str(s).ok()) {
            input = parsed;
        }
        let cwd = v["cwd"].as_str().filter(|c| !c.is_empty());
        let cwd = cwd.map(str::to_string);
        let cwd = cwd.or_else(|| get(self.cwd_var?).filter(|c| !c.is_empty()));
        json!({
            "tool_name": ANY_SHELL,
            "tool_input": {"command": input["command"].as_str()},
            "cwd": cwd,
            "tool_use_id": either("tool_use_id", "toolUseId").filter(Value::is_string),
            "stop_hook_active": either("stop_hook_active", "stopHookActive")
                .filter(Value::is_boolean),
        })
        .to_string()
    }

    /// Names the turn that `stdin` belongs to, when preci has to count the stops itself. `Some("")`:
    /// it can't be told, so preci must not hold the end of the turn.
    pub fn turn(&self, stdin: &str) -> Option<String> {
        if !self.guard_stop {
            return None;
        }
        let v: Value = serde_json::from_str(stdin).unwrap_or_default();
        let id = |key: &str| v[key].as_str().unwrap_or_default().to_string();
        let (session, prompt) = (id("session_id"), id("prompt_id"));
        Some(match session.is_empty() || prompt.is_empty() {
            true => String::new(),
            false => format!("{session} {prompt}"),
        })
    }

    /// The answer to `PreToolUse` in the form this agent reads.
    pub fn finish(&self, mut r: HookResponse) -> HookResponse {
        if r.exit_code != 0 {
            if self.no == No::Decision {
                let answer = json!({"decision": "deny", "reason": r.stderr.trim_end()});
                r.stdout = format!("{answer}\n");
                r.exit_code = 0;
            }
            return r;
        }
        let Some(text) = serde_json::from_str::<Value>(&r.stdout).ok().and_then(|v| {
            let text = v.pointer("/hookSpecificOutput/additionalContext")?;
            text.as_str().map(str::to_string)
        }) else {
            return r;
        };
        match self.note {
            Note::Context => {}
            Note::ContextOfAllow => {
                let answer = json!({"hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                    "permissionDecisionReason": "preci does not hold this command",
                    "additionalContext": text,
                }});
                r.stdout = format!("{answer}\n");
            }
            Note::Stderr => {
                r.stdout.clear();
                r.stderr.push_str(text.trim_end());
                r.stderr.push('\n');
            }
        }
        r
    }
}

/// Installs preci into one of [`ALL`].
#[derive(Debug, Clone)]
pub struct LikePart {
    like: &'static Like,
    folder: Option<PathBuf>,
    /// `None` means the platform preci runs on.
    windows: Option<bool>,
}

impl LikePart {
    pub fn new(like: &'static Like) -> LikePart {
        LikePart {
            like,
            folder: None,
            windows: None,
        }
    }

    /// Install into this folder instead of the agent's own.
    pub fn with_folder(mut self, dir: impl AsRef<Path>) -> LikePart {
        self.folder = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Plan for Windows or for Unix; tests use it to check both shapes.
    pub fn windows(mut self, windows: bool) -> LikePart {
        self.windows = Some(windows);
        self
    }

    fn handler(&self, exe: &Path, sub: &str) -> Result<Value> {
        let like = self.like;
        if like.exec {
            return Ok(json!({
                "type": "command",
                "command": exe.to_string_lossy(),
                "args": ["hook", like.name, sub],
                "timeout": TIMEOUT_SECS * 1000,
            }));
        }
        let args = format!("hook {} {sub}", like.name);
        let windows = self.windows.unwrap_or(cfg!(windows));
        let command = shell_line(exe, windows, &args).ok_or_else(|| {
            Error::Other(format!(
                "preci cannot add itself to {} because preci is installed at {}. The hook command is one string there, and a path with spaces or special characters is not safe in it. Install preci to a path without them (for example C:/tools/preci/preci.exe), then run `preci add {}`.",
                like.title,
                exe.to_string_lossy().replace('\\', "/"),
                like.name
            ))
        })?;
        Ok(json!({"type": "command", "command": command, "timeout": TIMEOUT_SECS}))
    }
}

/// One line for a shell: `exe` in quotes on Unix. On Windows the bare path with forward slashes,
/// which cmd, PowerShell and sh all read the same; `None` when it would need quotes.
pub(crate) fn shell_line(exe: &Path, windows: bool, args: &str) -> Option<String> {
    let path = exe.to_string_lossy();
    if !windows {
        let mut quoted = String::new();
        for c in path.chars() {
            if matches!(c, '"' | '\\' | '$' | '`') {
                quoted.push('\\');
            }
            quoted.push(c);
        }
        return Some(format!("\"{quoted}\" {args}"));
    }
    let path = path.replace('\\', "/");
    let plain =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | ':' | '_' | '-' | '.' | '+' | '@');
    (!path.is_empty() && path.chars().all(plain)).then(|| format!("{path} {args}"))
}

impl Part for LikePart {
    fn name(&self) -> &'static str {
        self.like.name
    }

    fn describe(&self) -> &'static str {
        self.like.describe
    }

    fn detect(&self) -> bool {
        self.like.found()
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        let like = self.like;
        let dir = self.folder.clone();
        let dir = dir.unwrap_or_else(|| like.folder(&ctx.home));
        let mut edits = Vec::new();
        let mut add = |event: &str, group: Value| -> Result<()> {
            let (file, pointer) = like.place(&dir, event)?;
            edits.push(Edit {
                file,
                kind: EditKind::JsonInsert {
                    pointer: format!("{pointer}/-"),
                    value: group,
                },
                preci_id: format!("{}.{}", like.name, event.to_lowercase()),
            });
            Ok(())
        };
        let push = self.handler(&ctx.preci_exe, "pre-tool-use")?;
        add(
            "PreToolUse",
            json!({"matcher": like.matcher, "hooks": [push]}),
        )?;
        if like.stop {
            let stop = self.handler(&ctx.preci_exe, "stop")?;
            add("Stop", json!({"hooks": [stop]}))?;
        }
        Ok(edits)
    }
}
