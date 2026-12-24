//! The permission rules of Claude Code, as far as preci needs them.
//!
//! Claude Code compares its rules with the start of a command, so it doesn't see `npm test` in
//! `preci -- npm test`. [`guard`] looks for it. It only ever forbids or asks, and never allows.

use std::path::{Path, PathBuf};

use preci_agents::claude::hook::HookResponse;
use preci_agents::claude::registration::config_dir_var;
use preci_core::starter::Starter;
use preci_discover::behind::{self, Behind, Look};
use preci_discover::typed::{self, Syntax};
use serde_json::{Value, json};

/// Why a command behind `preci --` must not simply start.
pub(super) struct Found {
    /// Or ask.
    deny: bool,
    why: String,
}

impl Found {
    pub fn response(&self) -> HookResponse {
        let decision = if self.deny { "deny" } else { "ask" };
        let body = json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": decision,
                "permissionDecisionReason": self.why,
            }
        });
        HookResponse {
            stdout: format!("{body}\n"),
            ..HookResponse::pass()
        }
    }

    /// For a command that also pushes: a question would let the push go out without its checks.
    pub fn denied(mut self) -> Found {
        self.deny = true;
        self
    }
}

/// Whether a rule could be about what `preci --` is to start here. preci's own problems are no answer,
/// as in every hook.
pub(super) fn guard(stdin: &str) -> Option<Found> {
    std::panic::catch_unwind(|| look(stdin)).ok().flatten()
}

fn look(stdin: &str) -> Option<Found> {
    let payload: Value = serde_json::from_str(stdin).ok()?;
    let syntax = match payload["tool_name"].as_str()? {
        "Bash" => Syntax::Posix,
        "PowerShell" => Syntax::PowerShell,
        _ => return None,
    };
    let command = payload["tool_input"]["command"].as_str()?;
    // Most commands end here, before any file is read.
    let look = behind::look(command, syntax);
    if look.calls.is_empty() && !look.unsure {
        return None;
    }
    let cwd = payload["cwd"].as_str().map(Path::new);
    let rules = cwd.and_then(Rules::read);
    let (deny, reason, text) = why_not(&look, rules.as_ref(), cwd)?;
    let why = match text {
        Some(text) => format!(
            "preci: {reason}. Claude Code doesn't see that behind `preci --`. Without preci it applies its rules itself: {text}"
        ),
        None => format!(
            "preci: {reason}. If this only is text, put it into a file. Otherwise write the command out, without variables or a shell inside of the shell: preci -- <command>"
        ),
    };
    Some(Found {
        deny,
        why: why.replace(['\n', '\r'], " "),
    })
}

/// Whether to deny, why, and the command that this is about, if there is a certain one.
fn why_not(
    look: &Look,
    rules: Option<&Rules>,
    cwd: Option<&Path>,
) -> Option<(bool, String, Option<String>)> {
    let first = look.calls.first().map(|call| call.text.clone());
    let unread = "preci can't read all permission rules here, and one could be about this";
    let Some(rules) = rules else {
        return Some((false, unread.into(), first));
    };
    for (deny, name, list) in [(true, "a deny", &rules.deny), (false, "an ask", &rules.ask)] {
        for call in &look.calls {
            if let Some(rule) = list.iter().find(|rule| could_be_about(rule, &call.forms)) {
                let reason = format!("{name} rule (`{rule}`) could be about this");
                return Some((deny, reason, Some(call.text.clone())));
            }
        }
    }
    if (rules.maybe_more && look.named) || forbidden_by_flags() {
        return Some((false, unread.into(), first));
    }
    if look.unsure && rules.any {
        let reason =
            "it isn't certain what `preci --` starts here, and there are deny or ask rules";
        return Some((false, reason.into(), None));
    }
    if rules.files && look.named {
        let other = look.calls.iter().find(|call| !is_check(call, cwd))?;
        let reason = "a deny or ask rule about `Read` or `Edit` could be about a file of this";
        return Some((false, reason.into(), Some(other.text.clone())));
    }
    None
}

/// Whether it is known as a build, a test or a lint. What else a command does with files, only its
/// own name can tell.
fn is_check(call: &Behind, cwd: Option<&Path>) -> bool {
    let (Some(words), Some(cwd)) = (&call.words, cwd) else {
        return false;
    };
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
    typed::known(root.unwrap_or(cwd), cwd, words).is_some()
}

/// Whether Claude Code was started with rules or settings on its command line, or nobody can say.
pub(super) fn told_by_flags() -> bool {
    started_with(&["--allowed", "--setting-sources"]) || forbidden_by_flags()
}

/// The same for rules that can forbid something.
fn forbidden_by_flags() -> bool {
    started_with(&["--disallowed", "--settings", "--managed-settings"])
}

fn started_with(flags: &[&str]) -> bool {
    let starter = Starter::find();
    let line = starter.program().and_then(|p| p.command_line.as_deref());
    line.is_none_or(|line| flags.iter().any(|flag| line.contains(flag)))
}

/// What the settings of the person, the project and the organization say about shell commands.
#[derive(Default)]
pub(super) struct Rules {
    deny: Vec<String>,
    ask: Vec<String>,
    allow: Vec<String>,
    /// There is a deny or ask rule, about whatever.
    any: bool,
    /// One of them is about reading or changing files. Claude Code also applies it to commands that
    /// it knows, such as `cat`.
    files: bool,
    /// Then a command that isn't the expected one can run outside of it.
    pub sandbox: bool,
    /// An organization's rules may be where preci can't look, and nothing says whether there are any.
    pub maybe_more: bool,
}

impl Rules {
    /// `None` when there are settings that can't be read or that come from somewhere else.
    pub fn read(cwd: &Path) -> Option<Rules> {
        let mut rules = Rules {
            maybe_more: is_wsl(),
            ..Rules::default()
        };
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
                "deny" => &mut self.deny,
                "ask" => &mut self.ask,
                _ => &mut self.allow,
            };
            let Some(rules) = permissions.get(name) else {
                continue;
            };
            for rule in rules.as_array()? {
                let rule = rule.as_str()?;
                list.extend(about_commands(rule));
                if name != "allow" {
                    self.any = true;
                    let tool = rule.split('(').next().unwrap_or_default().trim();
                    self.files |= ["Read", "Edit", "Write"].contains(&tool);
                }
            }
        }
        Some(())
    }

    /// Whether a deny or ask rule could be about one of `forms`.
    pub fn stand_against(&self, forms: &[String]) -> bool {
        let mut against = self.deny.iter().chain(&self.ask);
        against.any(|rule| could_match(rule, forms))
    }

    /// Whether the person gets the same questions for the new command as for the old one.
    pub fn allow_both_or_none(&self, old: &[String], new: &[String]) -> bool {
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
    let text = text.replace(['\'', '"'], "");
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// Whether the text of the pattern before its first `*` fits. In doubt it is true: `\*` and `\\` in a
/// rule stand for the letter itself, so the text ends before a `\` as well.
fn could_match(pattern: &str, forms: &[String]) -> bool {
    let start = pattern.split(['*', '\\']).next().unwrap_or_default();
    let start = simple(start.trim_end().trim_end_matches(':'));
    // `&` is how PowerShell calls a path.
    let start = start.trim_start_matches("& ");
    forms
        .iter()
        .any(|form| simple(form).trim_start_matches("& ").starts_with(start))
}

/// The same, and all other parts of the pattern are there too, in their order.
fn could_be_about(pattern: &str, forms: &[String]) -> bool {
    let mut parts = vec![String::new()];
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' => parts.push(String::new()),
            // What it stands for is left open.
            '\\' => {
                chars.next();
                parts.push(String::new());
            }
            c => parts.last_mut().expect("never empty").push(c),
        }
    }
    let parts: Vec<String> = parts
        .iter()
        .map(|p| simple(p.trim_end().trim_end_matches(':')))
        .collect();
    let fits = |form: &String| {
        let form = simple(form);
        let mut rest = form.as_str();
        parts
            .iter()
            .all(|part| match rest.split_once(part.as_str()) {
                Some((_, after)) => {
                    rest = after;
                    true
                }
                None => false,
            })
    };
    could_match(pattern, forms) && forms.iter().any(fits)
}

fn surely_matches(pattern: &str, form: &str) -> bool {
    let start = pattern
        .strip_suffix(" *")
        .or_else(|| pattern.strip_suffix(":*"));
    match start {
        _ if pattern.contains('\\') => false,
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

/// Claude Code in WSL can also take an organization's rules from Windows, and those can be in its
/// registry, which is out of reach here.
fn is_wsl() -> bool {
    #[cfg(debug_assertions)]
    if let Some(wsl) = std::env::var_os("PRECI_TEST_WSL") {
        return wsl == "1";
    }
    cfg!(target_os = "linux")
        && std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|kernel| kernel.to_lowercase().contains("microsoft"))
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
            // What a `\\` stands for is left open.
            (r"Bash(npm test \*)", "npm test *", true, false),
            (r"Bash(npm \\test)", r"npm \test", true, false),
            (r"Bash(cargo \*)", "npm test", false, false),
            ("Bash('npm' test)", "npm test", true, false),
            ("PowerShell(npm *)", "npm test", true, true),
        ] {
            let pattern = about_commands(rule).unwrap();
            assert_eq!(could_match(&pattern, &forms(command)), could, "{rule}");
            assert_eq!(surely_matches(&pattern, command), surely, "{rule}");
        }
        for (pattern, form, about) in [
            ("* --force", "npm test", false),
            ("* --force", "npm test --force", true),
            ("npm * x:*", "npm test x y", true),
            (r"npm \* x", "npm test", false),
            ("npm test", "npm test -- a", true),
        ] {
            assert_eq!(could_be_about(pattern, &forms(form)), about, "{pattern}");
        }
        for rule in ["Bash", "Bash(*)", "Bash(:*)", "*", "Read(./x)", "WebFetch"] {
            assert_eq!(about_commands(rule), None, "{rule}");
        }
    }
}
