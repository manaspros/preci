//! The permission rules of Claude Code, as far as preci needs them.
//!
//! Claude Code compares its rules with the start of a command, so it doesn't see `npm test` in
//! `preci -- npm test`. [`against`] compares them there, in preci itself, with the real words. When a
//! rule could be about them, preci starts nothing and names the command without itself. Claude Code
//! then applies its rules, so this is never a way around one.

use std::path::{Path, PathBuf};

use globset::GlobBuilder;
use preci_agents::claude::registration::config_dir_var;
use preci_core::starter::{Process, Starter, everyone_above, process};
use serde_json::Value;

use super::words::{self, Look};

/// Why Claude Code's rules don't let preci start `words` in `dir`. `None` also when Claude Code isn't
/// above this preci: a person in a terminal of their own has no such rules.
pub(super) fn against(words: &[String], dir: &Path) -> Option<String> {
    let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let (mut claude, more) = everyone_above(Process::is_claude);
    claude.retain(Process::is_claude);
    let told: Option<u32> = std::env::var("CLAUDE_PID")
        .ok()
        .and_then(|id| id.parse().ok());
    claude.extend(told.and_then(process).filter(Process::is_claude));
    if claude.is_empty() && more {
        return Some(
            "the system didn't say whether Claude Code started this, and so which rules hold"
                .into(),
        );
    }
    if claude.is_empty() {
        return (set("CLAUDECODE") || set("CLAUDE_PID")).then(|| {
            "the environment says that Claude Code started this, but preci can't find it, and so not its rules".into()
        });
    }
    let mut places = Places::here(dir);
    for claude in &claude {
        if forbidden_by_flags(claude.command_line.as_deref()) {
            return Some("Claude Code was started with rules or settings on its command line, and preci can't read those".into());
        }
        // What is typed in a command can change preci's own folder and environment, and not these.
        let Some((folder, variables)) =
            claude.folder_and(&["CLAUDE_CONFIG_DIR", "USERPROFILE", "HOME"])
        else {
            return Some("the system doesn't say in which folder Claude Code runs, so preci can't find its rules".into());
        };
        for (name, value) in variables {
            match name {
                "CLAUDE_CONFIG_DIR" => places.settings.push(folder.join(value)),
                _ => places.settings.push(folder.join(value).join(".claude")),
            }
        }
        places.folders.push(folder);
    }
    let rules = match Rules::read(&places) {
        Ok(rules) => rules,
        Err(why) => return Some(why),
    };
    rules.against(words, dir)
}

/// Whether Claude Code was started with rules or settings on its command line, or nobody can say.
pub(super) fn told_by_flags() -> bool {
    let starter = Starter::find();
    let line = starter.program().and_then(|p| p.command_line.as_deref());
    has_flag(line, &["--allowed", "--setting-sources"]) || forbidden_by_flags(line)
}

/// The same for rules that can forbid something.
fn forbidden_by_flags(line: Option<&str>) -> bool {
    has_flag(line, &["--disallowed", "--settings", "--managed-settings"])
}

fn has_flag(line: Option<&str>, flags: &[&str]) -> bool {
    line.is_none_or(|line| flags.iter().any(|flag| line.contains(flag)))
}

/// Where settings can be.
pub(super) struct Places {
    /// The settings in these folders and in all above them count.
    folders: Vec<PathBuf>,
    /// `~/.claude`, or what stands for it.
    settings: Vec<PathBuf>,
}

impl Places {
    /// What this process says and what the system says.
    pub fn here(dir: &Path) -> Places {
        let project = std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from);
        let settings = [
            config_dir_var().map(PathBuf::from),
            preci_agents::home_dir().map(|home| home.join(".claude")),
            preci_agents::system_home_dir().map(|home| home.join(".claude")),
        ];
        Places {
            folders: [Some(dir.to_path_buf()), project]
                .into_iter()
                .flatten()
                .collect(),
            settings: settings.into_iter().flatten().collect(),
        }
    }
}

/// What the settings of the person, the project and the organization say about shell commands.
#[derive(Default)]
pub(super) struct Rules {
    deny: Vec<String>,
    ask: Vec<String>,
    allow: Vec<String>,
    /// The deny and ask rules about reading or changing files. Claude Code also applies them to
    /// commands that it knows, such as `cat`.
    files: Vec<String>,
    /// Then a command that isn't the expected one can run outside of it.
    pub sandbox: bool,
    /// An organization's rules may be where preci can't look, and nothing says whether there are any.
    pub maybe_more: bool,
}

impl Rules {
    /// The reason when there are settings that can't be read or that come from somewhere else.
    pub fn read(places: &Places) -> Result<Rules, String> {
        let mut rules = Rules {
            maybe_more: is_wsl(),
            ..Rules::default()
        };
        let files = settings_files(places)
            .ok_or("an organization has settings for Claude Code where preci can't read them")?;
        for file in files {
            let broken = || format!("the settings in {} can't be read", file.display());
            let text = match std::fs::read_to_string(&file) {
                Ok(text) => text,
                Err(e) if is_absent(&e) => continue,
                Err(_) => return Err(broken()),
            };
            let text = text.trim_start_matches('\u{feff}');
            if !text.trim().is_empty() {
                let settings = serde_json::from_str(text).ok();
                settings.and_then(|s| rules.add(&s)).ok_or_else(broken)?;
            }
        }
        Ok(rules)
    }

    /// Why these rules are against `words`, if they could be.
    pub fn against(&self, words: &[String], dir: &Path) -> Option<String> {
        let look = words::look(words);
        for (name, list) in [("a deny", &self.deny), ("an ask", &self.ask)] {
            if let Some(rule) = list.iter().find(|rule| is_about(rule, &look)) {
                return Some(format!("{name} rule (`{rule}`) could be about this"));
            }
        }
        if self.maybe_more {
            return Some(
                "in WSL there can be rules in the registry of Windows, where preci can't look"
                    .into(),
            );
        }
        if look.unsure && !(self.deny.is_empty() && self.ask.is_empty()) {
            return Some(
                "it isn't certain what this starts, and there are deny or ask rules".into(),
            );
        }
        let first = self.files.first()?;
        let root = dir.ancestors().find(|d| d.join(".git").exists());
        if !words::is_known(root.unwrap_or(dir), dir, words) {
            return Some(format!(
                "there is a rule about files (`{first}`), and preci doesn't know which ones this uses"
            ));
        }
        let rule = self
            .files
            .iter()
            .find(|rule| names_a_file_of(rule, words, dir))?;
        Some(format!("a rule about files (`{rule}`) could be about this"))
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
                    let tool = rule.split('(').next().unwrap_or_default().trim();
                    if ["Read", "Edit", "Write"].contains(&tool) {
                        self.files.push(rule.to_string());
                    }
                }
            }
        }
        Some(())
    }

    /// Whether a deny or ask rule could be about one of `forms`, by its start alone.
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

fn is_about(rule: &str, look: &Look) -> bool {
    could_be_about(rule, &look.whole)
        || look.inside.iter().any(|form| {
            // There any word can be the start, so `rm` must not be found in `rmdir`.
            let start = rule.split(['*', '\\']).next().unwrap_or_default();
            let whole_word = start.len() == rule.len() || start.ends_with([' ', ':']);
            let start = simple(start.trim_end().trim_end_matches(':'));
            let rest = simple(form).strip_prefix(start.as_str()).map(String::from);
            rest.is_some_and(|r| !whole_word || r.is_empty() || r.starts_with(' '))
                && could_be_about(rule, std::slice::from_ref(form))
        })
}

/// Whether one of `words` is a path that `rule` could be about, such as `Read(./.env)`. The folder
/// that the pattern starts from doesn't count, so this finds too many rather than too few.
fn names_a_file_of(rule: &str, words: &[String], dir: &Path) -> bool {
    let pattern = rule
        .split_once('(')
        .map_or("", |(_, p)| p.trim_end().trim_end_matches(')'));
    let pattern = pattern.trim().replace('\\', "?");
    let pattern = pattern.trim_start_matches(['~', '.', '/']).to_string();
    // The dot belongs to the name in `.env`, `./.env` and `//**/.env`.
    let dotted = rule.split_once('(').is_some_and(|(_, p)| {
        let p = p
            .trim()
            .trim_start_matches("./")
            .trim_start_matches(['~', '/']);
        p.starts_with('.') && !p.starts_with("..")
    });
    let pattern = if dotted {
        format!(".{pattern}")
    } else {
        pattern
    };
    let pattern = pattern.trim_end_matches("/**").trim_end_matches('/');
    if pattern.is_empty() || pattern == "**" {
        return words[1..].iter().any(|w| !paths_in(w, dir).is_empty());
    }
    let globs: Option<Vec<_>> = [format!("**/{pattern}"), format!("**/{pattern}/**")]
        .iter()
        .map(|p| {
            let glob = GlobBuilder::new(p)
                .case_insensitive(true)
                .literal_separator(true)
                .build();
            Some(glob.ok()?.compile_matcher())
        })
        .collect();
    let mut paths = words[1..].iter().flat_map(|w| paths_in(w, dir));
    match globs {
        Some(globs) => paths.any(|path| globs.iter().any(|glob| glob.is_match(&path))),
        None => paths.next().is_some(),
    }
}

/// The paths that a word can name: itself, or a part of `--config=x`, `-cx`, `a:b` and `@x`. A plain
/// word such as `test` is one when the file is there.
fn paths_in(word: &str, dir: &Path) -> Vec<String> {
    let mut parts: Vec<&str> = word.split(['=', ',', '@', ';']).collect();
    parts.extend(word.split(':'));
    parts.push(word);
    if word.starts_with('-') && !word.starts_with("--") {
        parts.extend(word.get(2..));
    }
    let mut found = Vec::new();
    for part in parts
        .into_iter()
        .filter(|p| !p.is_empty() && !p.starts_with("--"))
    {
        let path = dir.join(part);
        let looks = part.contains(['/', '\\', '.']) && part != ".";
        if !looks && !path.exists() || part == "." {
            continue;
        }
        let real = path.canonicalize().ok();
        for path in [std::path::absolute(&path).ok(), real]
            .into_iter()
            .flatten()
        {
            found.push(without_dots(&path));
        }
    }
    found
}

/// `/a/c` for `/a/b/../c`, and `/c/x` for `C:\\x`, as in a rule.
fn without_dots(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for part in path.components() {
        match part {
            std::path::Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            std::path::Component::ParentDir => drop(parts.pop()),
            #[cfg(windows)]
            std::path::Component::Prefix(prefix) => {
                use std::path::Prefix::{Disk, VerbatimDisk};
                if let Disk(letter) | VerbatimDisk(letter) = prefix.kind() {
                    parts.push(char::from(letter).to_string());
                }
            }
            _ => {}
        }
    }
    format!("/{}", parts.join("/"))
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

/// Every settings file that Claude Code may read. `None` when an organization's settings are
/// somewhere that preci doesn't read.
fn settings_files(places: &Places) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    for folder in &places.settings {
        files.push(folder.join("settings.json"));
        files.push(folder.join("settings.local.json"));
        // What the organization's server said last.
        files.push(folder.join("remote-settings.json"));
    }
    let mut folders: Vec<PathBuf> = Vec::new();
    for folder in &places.folders {
        folders.extend(folder.ancestors().map(Path::to_path_buf));
        // In a worktree Claude Code takes the local settings of the main checkout.
        folders.extend(main_checkout(folder));
    }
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
    files.sort();
    files.dedup();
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

    #[test]
    fn inside_of_a_command_a_rule_needs_whole_words() {
        let about = |rule: &str, words: &str| {
            let words: Vec<String> = words.split(' ').map(String::from).collect();
            is_about(rule, &words::look(&words))
        };
        assert!(about("rm *", "timeout 9 rm x"));
        assert!(about("rm:*", "timeout 9 rm"));
        assert!(about("rm*", "timeout 9 rmdir x"));
        assert!(about("* --force", "timeout 9 git push --force"));
        assert!(!about("rm *", "cargo test rmdir"));
        assert!(!about("npm test", "cargo npm tests"));
    }

    #[test]
    fn a_word_can_name_a_file_of_a_rule() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let names =
            |rule: &str, word: &str| names_a_file_of(rule, &["x".into(), word.into()], dir.path());
        for (rule, word) in [
            ("Read(./.env)", ".env"),
            ("Read(.env)", "./a/../.env"),
            ("Read(**/.env)", "--config=.env"),
            ("Read(//**/.env)", "-c.env"),
            ("Read(*.env)", "x/prod.env"),
            ("Read(.env.*)", "@.env.local"),
            ("Read(~/.ssh/**)", "/home/a/.ssh/id"),
            ("Read(./secrets/**)", "secrets/a/b"),
            ("Edit(/src/**)", "src"),
            ("Edit(src/)", "src/x.rs"),
            ("Read(../b/x)", "../b/x"),
            ("Read(//c/Users/a/**)", "/c/Users/a/x"),
            ("Read(.ENV)", ".env"),
            ("Read(**)", "src"),
            ("Read", "a.txt"),
            ("Read(a[)", "a.txt"),
        ] {
            assert!(names(rule, word), "{rule}: {word}");
        }
        for (rule, word) in [
            ("Read(./.env)", "src"),
            ("Read(./.env)", "."),
            ("Read(./.env)", "env"),
            ("Read(./.env)", ".env.example"),
            ("Read(./test/**)", "test"),
            ("Read(**)", "test"),
        ] {
            assert!(!names(rule, word), "{rule}: {word}");
        }
    }
}
