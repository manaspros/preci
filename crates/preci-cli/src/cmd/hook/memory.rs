//! `preci hook claude memory`: starts a plain build or test of Claude with `preci --`.
//!
//! Claude Code looks up its permission rules for the command that a hook hands back, and not for
//! the one that Claude wanted to run. So a new command could get past a deny rule, or past a
//! question to the person. This hook never answers for them: it returns no decision, and it changes
//! a command only when it has read all rules that could be about it and found none. Where the rules
//! are in the way but let the command run, Claude gets one line that names the safe command.
//! Otherwise, and whenever something can't be read, nothing happens.

use std::path::{Path, PathBuf};

use preci_agents::claude::hook::HookResponse;
use preci_agents::claude::registration::config_dir_var;
use preci_core::starter::Starter;
use preci_discover::typed::{self, Syntax};
use serde_json::{Map, Value, json};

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

/// A command that can be started with `preci run --`.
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
    let new = [
        safe.clone(),
        format!("preci -- {}", found.text),
        format!("preci run -- {}", found.text),
    ];
    let rules = Rules::read(&found.cwd)?;
    if rules.sandbox || rules.stand_against(&old) || rules.stand_against(&new) || told_by_flags() {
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

/// Whether Claude Code was started with rules or settings on its command line, or nobody can say.
fn told_by_flags() -> bool {
    const FLAGS: [&str; 5] = [
        "--allowed",
        "--disallowed",
        "--settings",
        "--setting-sources",
        "--managed-settings",
    ];
    let starter = Starter::find();
    let line = starter.program().and_then(|p| p.command_line.as_deref());
    line.is_none_or(|line| FLAGS.iter().any(|flag| line.contains(flag)))
}

/// What the settings of the person, the project and the organization say about shell commands.
#[derive(Default)]
struct Rules {
    /// For `deny` and `ask`.
    against: Vec<String>,
    allow: Vec<String>,
    /// Then a command that isn't the expected one can run outside of it.
    sandbox: bool,
}

impl Rules {
    /// `None` when there are settings that can't be read or that come from somewhere else.
    fn read(cwd: &Path) -> Option<Rules> {
        let mut rules = Rules::default();
        for file in settings_files(cwd)? {
            let text = match std::fs::read_to_string(&file) {
                Ok(text) => text,
                Err(e) if is_absent(&e) => continue,
                Err(_) => return None,
            };
            let text = text.trim_start_matches('\u{feff}');
            if !text.trim().is_empty() {
                rules.add(&serde_json::from_str(text).ok()?)?;
            }
        }
        Some(rules)
    }

    fn add(&mut self, settings: &Value) -> Option<()> {
        let settings = settings.as_object()?;
        if settings.contains_key("policyHelper") {
            return None;
        }
        if let Some(sandbox) = settings.get("sandbox") {
            self.sandbox |= sandbox.get("enabled") != Some(&Value::Bool(false));
        }
        let Some(permissions) = settings.get("permissions") else {
            return Some(());
        };
        let permissions = permissions.as_object()?;
        for name in ["deny", "ask", "allow"] {
            let list = match name {
                "allow" => &mut self.allow,
                _ => &mut self.against,
            };
            let Some(rules) = permissions.get(name) else {
                continue;
            };
            for rule in rules.as_array()? {
                list.extend(about_commands(rule.as_str()?));
            }
        }
        Some(())
    }

    /// Whether a deny or ask rule could be about one of `forms`.
    fn stand_against(&self, forms: &[String]) -> bool {
        self.against.iter().any(|rule| could_match(rule, forms))
    }

    /// Whether the person gets the same questions for the new command as for the old one.
    fn allow_both_or_none(&self, old: &[String], new: &[String]) -> bool {
        let could = |forms| self.allow.iter().any(|rule| could_match(rule, forms));
        let surely = |form| self.allow.iter().any(|rule| surely_matches(rule, form));
        // "Don't ask again" for the new command, which has the old one in it, word for word.
        self.allow.contains(&new[0])
            || (!could(old) && !could(new))
            || (surely(&old[0]) && surely(&new[0]))
    }
}

fn is_absent(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    [NotFound, NotADirectory].contains(&e.kind())
}

/// What is in the brackets of `Bash(npm test *)`. `None` for a rule about other tools, and for one
/// about all commands: that one treats the old and the new command alike.
fn about_commands(rule: &str) -> Option<String> {
    let (tool, rest) = rule.trim().split_once('(')?;
    let pattern = rest.strip_suffix(')').unwrap_or(rest).trim();
    let shell = ["Bash", "PowerShell"].contains(&tool.trim()) || tool.contains('*');
    (shell && !["", "*", ":*"].contains(&pattern)).then(|| pattern.to_string())
}

fn simple(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// Whether the text of the pattern before its first `*` fits. That is true more often than the rule
/// matches, never less often.
fn could_match(pattern: &str, forms: &[String]) -> bool {
    let start = pattern.split('*').next().unwrap_or_default();
    let start = simple(start.trim_end().trim_end_matches(':'));
    // `&` is how PowerShell calls a path.
    let start = start.trim_start_matches("& ").trim_matches(['\'', '"']);
    forms.iter().any(|form| {
        let form = simple(form);
        let form = form
            .trim_start_matches("& ")
            .trim_start_matches(['\'', '"']);
        form.starts_with(start)
    })
}

fn surely_matches(pattern: &str, form: &str) -> bool {
    let start = pattern
        .strip_suffix(" *")
        .or_else(|| pattern.strip_suffix(":*"));
    match start {
        Some(start) if !start.contains('*') => form
            .strip_prefix(start)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')),
        Some(_) => false,
        None => pattern == form,
    }
}

/// Every settings file that Claude Code may read for a command in `cwd`. `None` when an
/// organization's settings are somewhere that preci doesn't read.
fn settings_files(cwd: &Path) -> Option<Vec<PathBuf>> {
    let home = config_dir_var().map(PathBuf::from);
    let home = home.or_else(|| Some(preci_agents::home_dir()?.join(".claude")))?;
    let mut files = vec![
        home.join("settings.json"),
        home.join("settings.local.json"),
        // What the organization's server said last.
        home.join("remote-settings.json"),
    ];
    let project = std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from);
    let started = project.as_deref().unwrap_or(cwd);
    let mut folders: Vec<PathBuf> = cwd.ancestors().map(Path::to_path_buf).collect();
    folders.extend(started.ancestors().map(Path::to_path_buf));
    // In a worktree Claude Code takes the local settings of the main checkout.
    folders.extend([cwd, started].into_iter().filter_map(main_checkout));
    folders.dedup();
    for folder in folders {
        let folder = folder.join(".claude");
        files.push(folder.join("settings.json"));
        files.push(folder.join("settings.local.json"));
    }
    let managed = managed_folder()?;
    files.push(managed.join("managed-settings.json"));
    match std::fs::read_dir(managed.join("managed-settings.d")) {
        Ok(entries) => {
            for entry in entries {
                let file = entry.ok()?.path();
                files.extend(
                    file.extension()
                        .is_some_and(|e| e == "json")
                        .then_some(file),
                );
            }
        }
        Err(e) if is_absent(&e) => {}
        Err(_) => return None,
    }
    Some(files)
}

/// The main checkout of the worktree around `dir`, from its `.git` file:
/// `gitdir: /repo/.git/worktrees/name`.
fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let root = dir.ancestors().find(|d| d.join(".git").is_file())?;
    let text = std::fs::read_to_string(root.join(".git")).ok()?;
    let git_dir = root.join(text.strip_prefix("gitdir:")?.trim());
    let common = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
    let common = git_dir.join(common.trim()).canonicalize().ok()?;
    Some(common.parent()?.to_path_buf())
}

/// The folder with the organization's settings files.
fn managed_folder() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("PRECI_TEST_MANAGED_DIR") {
        return Some(dir.into());
    }
    #[cfg(windows)]
    {
        if preci_core::proc::windows::registry_has(r"SOFTWARE\Policies\ClaudeCode", "Settings") {
            return None;
        }
        let programs = std::env::var_os("ProgramFiles");
        Some(
            PathBuf::from(programs.unwrap_or_else(|| r"C:\Program Files".into()))
                .join("ClaudeCode"),
        )
    }
    #[cfg(target_os = "macos")]
    {
        const PLIST: &str = "com.anthropic.claudecode.plist";
        let managed = Path::new("/Library/Managed Preferences");
        let user = std::env::var_os("USER").unwrap_or_default();
        if managed.join(PLIST).exists() || managed.join(user).join(PLIST).exists() {
            return None;
        }
        Some("/Library/Application Support/ClaudeCode".into())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        // Claude Code in WSL can take the settings of Windows, whose registry is out of reach here.
        if Path::new("/mnt/c/Program Files/ClaudeCode").exists() {
            return None;
        }
        Some("/etc/claude-code".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forms(text: &str) -> Vec<String> {
        vec![text.to_string()]
    }

    #[test]
    fn a_rule_is_about_a_command_when_its_start_fits() {
        for (rule, command, could, surely) in [
            ("Bash(npm test)", "npm test", true, true),
            ("Bash(npm test)", "npm test -- x", true, false),
            ("Bash(npm test:*)", "npm test -- x", true, true),
            ("Bash(npm test *)", "npm test", true, true),
            ("Bash(npm test *)", "npm tests", true, false),
            ("Bash(npm *)", "npm test", true, true),
            ("Bash(NPM  test)", "npm test", true, false),
            ("Bash(* test)", "npm test", true, false),
            ("Bash(npm * x)", "npm test", true, false),
            ("Bash(npm run*)", "npm test", false, false),
            ("Bash(cargo *)", "npm test", false, false),
            ("PowerShell(npm *)", "npm test", true, true),
        ] {
            let pattern = about_commands(rule).unwrap();
            assert_eq!(could_match(&pattern, &forms(command)), could, "{rule}");
            assert_eq!(surely_matches(&pattern, command), surely, "{rule}");
        }
        for rule in ["Bash", "Bash(*)", "Bash(:*)", "*", "Read(./x)", "WebFetch"] {
            assert_eq!(about_commands(rule), None, "{rule}");
        }
    }
}
