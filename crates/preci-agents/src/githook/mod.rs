//! The git `pre-push` hook: runs preci's checks before a push, for humans and for agents
//! without hooks of their own.
//!
//! preci writes `<git-common-dir>/hooks/pre-push` only when nothing else owns that job. When the
//! repo already uses lefthook, husky, `core.hooksPath` or has a pre-push hook preci did not
//! write, [`GitHookPart::advice`] says which line to add and `plan` writes nothing.
//!
//! The script is POSIX `sh`; Git for Windows runs hooks with its own `sh`, so it works on all
//! three platforms. The script passes git's stdin on untouched: `preci hook git pre-push` reads
//! the ref lines there to learn what is pushed.

use preci_core::proc::{Held, Input};
use std::path::{Path, PathBuf};

use crate::owned::unquote;
use crate::{Edit, EditKind, Error, InstallCtx, Part, Result};

/// Marks a hook file as preci's own, so a reinstall may replace it.
const MARKER: &str = "preci-managed";

/// The hook script for `exe`.
///
/// If the preci binary has been moved or deleted the hook lets the push through (with a note),
/// because a missing tool must never block a push.
pub fn script(exe: &Path) -> String {
    let raw = exe.to_string_lossy().replace('\\', "/");
    let mut path = String::new();
    for c in raw.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            path.push('\\');
        }
        path.push(c);
    }
    format!(
        "#!/bin/sh\n\
         # {MARKER}: written by `preci add git-hook`; undo with `preci remove git-hook`.\n\
         preci=\"{path}\"\n\
         if [ ! -f \"$preci\" ]; then\n\
         \x20 echo \"preci: internal error, not blocking (see preci doctor)\" >&2\n\
         \x20 exit 0\n\
         fi\n\
         exec \"$preci\" hook git pre-push \"$@\"\n"
    )
}

/// The folder git reads hooks from, when `core.hooksPath` points it away from preci's hook.
pub fn hooks_moved_to(repo: &preci_core::git::Repo) -> Option<PathBuf> {
    let dir = repo.root.join(hooks_path(repo)?);
    let same = match (
        dir.canonicalize(),
        repo.common_dir.join("hooks").canonicalize(),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    (!same).then_some(dir)
}

/// The preci that a hook file calls: the program on its `hook git pre-push` line, with the
/// script's own `preci="…"` line followed. `None` when no line that runs calls the hook.
pub(crate) fn program_called(text: &str) -> Option<String> {
    let live = || {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#') && !l.starts_with("//"))
    };
    let line = live().find(|l| l.contains(" hook git pre-push"))?;
    let before = line.split(" hook git pre-push").next()?.trim_end();
    // JSON escapes the quotes around the program.
    let before = before.replace("\\\"", "\"");
    let word = match before.strip_suffix('"') {
        Some(rest) => format!("\"{}\"", &rest[rest.rfind('"').map_or(0, |i| i + 1)..]),
        None => before
            .rsplit([' ', '\'', '"'])
            .next()
            .unwrap_or_default()
            .to_string(),
    };
    let word = unquote(&word);
    if word != "$preci" {
        return Some(word);
    }
    let set = live().find_map(|l| l.strip_prefix("preci="))?;
    Some(unquote(set))
}

/// True when `bytes` is a script preci wrote, for whatever path, and nobody changed since.
pub(crate) fn is_script(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|text| {
        program_called(text).is_some_and(|program| script(Path::new(&program)) == text)
    })
}

/// A hook of preci's with lines of the user's in it, made to call the preci that `script` calls.
/// Only preci's own line changes. `None` when the hook does not call preci that way.
pub(crate) fn with_program(bytes: &[u8], script: &str) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let program = program_called(text)?;
    let own = |line: &&str| line.starts_with("preci=");
    let Some(old) = text.lines().find(own) else {
        // The user wrote the path into the call.
        return crate::program_exists(&program).then(|| bytes.to_vec());
    };
    let new = script.lines().find(own)?;
    Some(text.replacen(old, new, 1).into_bytes())
}

/// A pre-push hook someone wired by hand in another hook manager's file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wired {
    pub file: PathBuf,
    /// The preci it calls.
    pub program: String,
}

/// The line that runs the hook from another hook runner's own file.
fn hook_line(exe: &Path) -> String {
    let raw = exe.to_string_lossy().replace('\\', "/");
    format!("\"{raw}\" hook git pre-push \"$@\"")
}

/// What to do by hand when preci did not install the hook itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advice {
    /// What owns pre-push in this repo, for example `lefthook`.
    pub manager: String,
    /// The file to edit.
    pub target: PathBuf,
    /// The text to add there.
    pub snippet: String,
}

impl std::fmt::Display for Advice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "preci: this repo already uses {}, so preci did not write a pre-push hook. Add this to {}:\n\n{}\n\nThen run `preci status` to check it is wired.",
            self.manager,
            preci_core::paths::shown(&self.target),
            self.snippet.trim_end()
        )
    }
}

/// Installs `.git/hooks/pre-push`.
#[derive(Debug, Clone, Default)]
pub struct GitHookPart;

impl GitHookPart {
    pub fn new() -> GitHookPart {
        GitHookPart
    }

    fn repo<'a>(&self, ctx: &'a InstallCtx) -> Result<&'a preci_core::git::Repo> {
        ctx.repo.as_ref().ok_or_else(|| {
            Error::Other(
                "preci cannot install a git hook because this folder is not a git repository. Run `git init`, then `preci add git-hook`.".into(),
            )
        })
    }

    fn hook_file(&self, ctx: &InstallCtx) -> Result<PathBuf> {
        Ok(self.repo(ctx)?.common_dir.join("hooks").join("pre-push"))
    }

    /// The hook manager's file that already calls preci, when the user added the line there.
    pub fn wired(&self, ctx: &InstallCtx) -> Result<Option<Wired>> {
        let Some(advice) = self.advice(ctx)? else {
            return Ok(None);
        };
        let text = std::fs::read_to_string(&advice.target).unwrap_or_default();
        Ok(program_called(&text).map(|program| Wired {
            file: advice.target,
            program,
        }))
    }

    /// `Some` when another tool owns pre-push here and preci must not write its own hook.
    pub fn advice(&self, ctx: &InstallCtx) -> Result<Option<Advice>> {
        let repo = self.repo(ctx)?;
        let exe = &ctx.preci_exe;
        let line = hook_line(exe);

        for name in [
            "lefthook.yml",
            ".lefthook.yml",
            "lefthook.yaml",
            ".lefthook.yaml",
            "lefthook.toml",
            ".lefthook.toml",
            "lefthook.json",
            ".lefthook.json",
        ] {
            let file = repo.root.join(name);
            if file.is_file() {
                let run = format!(
                    "\"{}\" hook git pre-push",
                    exe.to_string_lossy().replace('\\', "/")
                );
                let snippet = if name.ends_with(".toml") {
                    format!("[pre-push.commands.preci]\nrun = '{run}'\n")
                } else if name.ends_with(".json") {
                    let v = serde_json::json!({"pre-push": {"commands": {"preci": {"run": run}}}});
                    format!("{}\n", serde_json::to_string_pretty(&v).unwrap_or_default())
                } else {
                    format!(
                        "pre-push:\n  commands:\n    preci:\n      run: '{}'\n",
                        run.replace('\'', "''")
                    )
                };
                return Ok(Some(Advice {
                    manager: "lefthook".into(),
                    target: file,
                    snippet,
                }));
            }
        }
        let husky = repo.root.join(".husky");
        if husky.is_dir() {
            return Ok(Some(Advice {
                manager: "husky".into(),
                target: husky.join("pre-push"),
                snippet: format!("{line}\n"),
            }));
        }
        if let Some(path) = hooks_path(repo) {
            let dir = if path.is_absolute() {
                path.clone()
            } else {
                repo.root.join(&path)
            };
            return Ok(Some(Advice {
                manager: format!("core.hooksPath ({})", preci_core::paths::shown(&path)),
                target: dir.join("pre-push"),
                snippet: format!("{line}\n"),
            }));
        }
        let file = self.hook_file(ctx)?;
        // Anything that is not clearly preci's own file is someone else's: a file we cannot
        // read, or read as bytes without the marker on its second line, is never overwritten.
        let ours = match std::fs::read(&file) {
            Ok(bytes) => is_ours(&bytes),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        if !ours {
            return Ok(Some(Advice {
                manager: "a pre-push hook that preci did not write".into(),
                target: file,
                snippet: format!("{line}\n"),
            }));
        }
        Ok(None)
    }
}

/// True when `bytes` is a hook preci wrote: the marker is on the second line.
fn is_ours(bytes: &[u8]) -> bool {
    bytes
        .split(|b| *b == b'\n')
        .nth(1)
        .is_some_and(|line| line.windows(MARKER.len()).any(|w| w == MARKER.as_bytes()))
}

/// The value of `core.hooksPath` for `repo`, if set.
fn hooks_path(repo: &preci_core::git::Repo) -> Option<PathBuf> {
    let out = repo
        .command()
        .args(["config", "--get", "core.hooksPath"])
        .held_output(Input::Nothing)
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let text = text.trim();
    (!text.is_empty()).then(|| PathBuf::from(text))
}

impl Part for GitHookPart {
    fn name(&self) -> &'static str {
        "git-hook"
    }

    fn describe(&self) -> &'static str {
        "Adds a git pre-push hook that runs preci's checks before every push."
    }

    fn detect(&self) -> bool {
        true
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        if self.advice(ctx)?.is_some() {
            return Ok(Vec::new());
        }
        Ok(vec![Edit {
            file: self.hook_file(ctx)?,
            kind: EditKind::WriteFile {
                contents: script(&ctx.preci_exe),
            },
            preci_id: "git-hook.pre-push".into(),
        }])
    }
}
