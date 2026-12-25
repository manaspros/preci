//! The permission rules of Claude Code, as far as preci needs them.
//!
//! Claude Code compares its rules with the start of a command, so it doesn't see `npm test` in
//! `preci -- npm test`. [`Rules::against`] compares them there, in preci itself, with the real words.
//! When a rule could be about them, preci starts nothing and names the command without itself. This
//! holds whoever starts preci: a shell in the background has nobody above it that could be asked.

use std::path::{Path, PathBuf};

use globset::GlobBuilder;
use preci_agents::claude::registration::config_dir_var;
use preci_core::starter::{Process, Starter, everyone_above, process};
use serde_json::Value;

use super::words::{self, Look};
use super::wsl;

/// Why the rules don't let preci start `words` in `dir`, if they don't.
pub(super) fn against(words: &[String], dir: &Path) -> Option<String> {
    match Rules::here(dir) {
        Ok(rules) => rules.against(words, dir),
        Err(why) => Some(why),
    }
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
    pub settings: Vec<PathBuf>,
}

impl Places {
    /// What the system says and what this process says. When Claude Code is above it, also what that
    /// one says: nothing typed in a command can change its folder and its environment.
    pub fn here(dir: &Path) -> Result<Places, String> {
        let project = std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from);
        let settings = [
            config_dir_var().map(PathBuf::from),
            preci_agents::home_dir().map(|home| home.join(".claude")),
            preci_agents::system_home_dir().map(|home| home.join(".claude")),
        ];
        let mut places = Places {
            folders: [Some(dir.to_path_buf()), project]
                .into_iter()
                .flatten()
                .collect(),
            settings: settings.into_iter().flatten().collect(),
        };
        if places.has_claude() {
            places.add_those_of_claude()?;
        }
        Ok(places)
    }

    /// Whether there is any sign of Claude Code on this computer. Without one nothing is asked.
    fn has_claude(&self) -> bool {
        self.settings.iter().any(|folder| folder.is_dir())
            || ["CLAUDECODE", "CLAUDE_PID"]
                .iter()
                .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
    }

    fn add_those_of_claude(&mut self) -> Result<(), String> {
        let told = std::env::var("CLAUDE_PID").ok();
        let told = told.and_then(|id| process(id.parse().ok()?));
        let above = everyone_above(Process::is_claude).into_iter().chain(told);
        for claude in above.filter(Process::is_claude) {
            if forbidden_by_flags(claude.command_line.as_deref()) {
                return Err("Claude Code was started with rules or settings on its command line, and preci can't read those".into());
            }
            let (folder, variables) = claude
                .folder_and(&["CLAUDE_CONFIG_DIR", "USERPROFILE", "HOME"])
                .ok_or("the system doesn't say in which folder and with which settings Claude Code runs")?;
            for (name, value) in variables {
                self.settings.push(match name {
                    "CLAUDE_CONFIG_DIR" => folder.join(value),
                    _ => folder.join(value).join(".claude"),
                });
            }
            self.folders.push(folder);
        }
        Ok(())
    }
}

/// A deny or ask rule.
struct Rule {
    /// What is in its brackets, for one about commands.
    pattern: String,
    /// With the file, as the person is told.
    shown: String,
}

/// What the settings of the person, the project and the organization say about shell commands.
#[derive(Default)]
pub(super) struct Rules {
    deny: Vec<Rule>,
    ask: Vec<Rule>,
    allow: Vec<String>,
    /// The deny and ask rules about reading or changing files. Claude Code also applies them to
    /// commands that it knows, such as `cat`.
    files: Vec<Rule>,
    /// Then a command that isn't the expected one can run outside of it.
    pub sandbox: bool,
}

impl Rules {
    /// All rules that count in `dir`. The reason when there are settings that can't be read.
    pub fn here(dir: &Path) -> Result<Rules, String> {
        let places = Places::here(dir)?;
        let mut rules = Rules::default();
        let mut files = settings_files(&places)
            .ok_or("an organization has settings for Claude Code where preci can't read them")?;
        if places.has_claude() {
            for (file, settings) in wsl::policies()? {
                rules
                    .add(&settings, &file)
                    .ok_or_else(|| format!("the settings in {file} can't be read"))?;
            }
        }
        files.sort();
        files.dedup();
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
                let name = file.display().to_string();
                settings
                    .and_then(|s| rules.add(&s, &name))
                    .ok_or_else(broken)?;
            }
        }
        Ok(rules)
    }

    /// Why these rules are against `words`, if they could be.
    pub fn against(&self, words: &[String], dir: &Path) -> Option<String> {
        let look = words::look(words);
        for (name, list) in [("a deny", &self.deny), ("an ask", &self.ask)] {
            if let Some(rule) = list.iter().find(|rule| is_about(&rule.pattern, &look)) {
                return Some(format!("{name} rule ({}) could be about this", rule.shown));
            }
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
                "there is a rule about files ({}), and preci doesn't know which ones this uses",
                first.shown
            ));
        }
        let rule = self
            .files
            .iter()
            .find(|rule| names_a_file_of(&rule.pattern, words, dir))?;
        Some(format!(
            "a rule about files ({}) could be about this",
            rule.shown
        ))
    }

    fn add(&mut self, settings: &Value, file: &str) -> Option<()> {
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
            let Some(rules) = permissions.get(name) else {
                continue;
            };
            for rule in rules.as_array()? {
                let rule = rule.as_str()?;
                let as_rule = |pattern: String| Rule {
                    pattern,
                    shown: format!("`{rule}` in {file}"),
                };
                let pattern = about_commands(rule);
                match name {
                    "deny" => self.deny.extend(pattern.map(as_rule)),
                    "ask" => self.ask.extend(pattern.map(as_rule)),
                    _ => self.allow.extend(pattern),
                }
                let tool = rule.split('(').next().unwrap_or_default().trim();
                if name != "allow" && ["Read", "Edit", "Write"].contains(&tool) {
                    self.files.push(as_rule(rule.to_string()));
                }
            }
        }
        Some(())
    }

    /// Whether a deny or ask rule could be about one of `forms`, by its start alone.
    pub fn stand_against(&self, forms: &[String]) -> bool {
        let mut against = self.deny.iter().chain(&self.ask);
        against.any(|rule| {
            let mut parts = commands_in(&rule.pattern).into_iter();
            parts.any(|part| could_match(&part, forms))
        })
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

pub(super) fn is_absent(e: &std::io::Error) -> bool {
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

/// The commands that a pattern is about, without what a shell keeps to itself: `CI=1` in front,
/// `> x`, and `&&` or `|` between two. preci sees none of these.
fn commands_in(pattern: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        let part = parts.last_mut().expect("never empty");
        match c {
            '\\' => {
                part.push(c);
                part.extend(chars.next());
            }
            '|' | '&' | ';' | '\n' if chars.peek() != Some(&'>') => parts.push(String::new()),
            '>' | '<' | '&' | '|' => {
                // `2>&1`: the number in front belongs to it, and so does the next word.
                part.truncate(part.trim_end_matches(|c: char| c.is_ascii_digit()).len());
                while chars.next_if(|c| "<>&| ".contains(*c)).is_some() {}
                while chars.next_if(|c| !" |&;<>\n".contains(*c)).is_some() {}
            }
            c => part.push(c),
        }
    }
    let mut found: Vec<String> = parts.iter().map(|p| without_variables(p)).collect();
    let first = found.remove(0);
    // `x && *` is about `x`.
    found.retain(|p| !["", "*"].contains(&p.as_str()));
    found.insert(0, first);
    found
}

/// `npm test` for `CI=1 X='a b' npm test`.
fn without_variables(part: &str) -> String {
    let mut rest = part.trim();
    while let Some((name, value)) = rest.split_once('=') {
        let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if name.is_empty() || !name.chars().all(is_name) {
            break;
        }
        let end = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].find(quote).map(|at| at + 2),
            _ => value.find(' '),
        };
        rest = end.map_or("*", |at| value[at..].trim_start());
        if rest.is_empty() {
            rest = "*";
        }
    }
    rest.to_string()
}

fn is_about(rule: &str, look: &Look) -> bool {
    commands_in(rule)
        .iter()
        .any(|part| is_about_one(part, look))
}

fn is_about_one(rule: &str, look: &Look) -> bool {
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
pub(super) fn settings_files(places: &Places) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    for folder in &places.settings {
        files.push(folder.join("settings.json"));
        files.push(folder.join("settings.local.json"));
        // What the organization's server said last.
        files.push(folder.join("remote-settings.json"));
    }
    let mut folders: Vec<PathBuf> = Vec::new();
    for folder in &places.folders {
        let not_here = preci_agents::home_of_the_tester();
        let above = folder
            .ancestors()
            .filter(|f| Some(*f) != not_here.as_deref());
        folders.extend(above.map(Path::to_path_buf));
        // In a worktree Claude Code takes the local settings of the main checkout.
        folders.extend(main_checkout(folder));
    }
    for folder in folders {
        let folder = folder.join(".claude");
        files.push(folder.join("settings.json"));
        files.push(folder.join("settings.local.json"));
    }
    files.extend(files_of_an_organization(&managed_folder()?)?);
    Some(files)
}

/// The files with settings of an organization in `folder`, there or not. `None` when nobody can say.
pub(super) fn files_of_an_organization(folder: &Path) -> Option<Vec<PathBuf>> {
    let mut files = vec![folder.join("managed-settings.json")];
    match std::fs::read_dir(folder.join("managed-settings.d")) {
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
        let user = preci_agents::system_user_name()?;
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
    fn a_rule_is_compared_without_what_a_shell_keeps_to_itself() {
        for (rule, commands) in [
            ("npm test", &["npm test"][..]),
            ("CI=1 npm test", &["npm test"]),
            ("CI=1 X='a b' npm *", &["npm *"]),
            ("CI=1 *", &["*"]),
            ("CI=1", &["*"]),
            ("npm * > *", &["npm *"]),
            ("npm test 2>&1*", &["npm test"]),
            ("npm test &> x", &["npm test"]),
            ("npm test > a b", &["npm test  b"]),
            ("npm test >> a | tee *", &["npm test", "tee *"]),
            ("cd web && npm test", &["cd web", "npm test"]),
            ("cd web; *", &["cd web"]),
            ("npm run a=b", &["npm run a=b"]),
            (r"echo \> x", &[r"echo \> x"]),
        ] {
            let found: Vec<String> = commands_in(rule);
            assert_eq!(found, commands, "{rule}");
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
