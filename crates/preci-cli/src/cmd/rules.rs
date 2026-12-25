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

use super::pattern::{self, Pattern, simple};
use super::{policies, words, wsl};

/// Why preci starts nothing.
pub(super) struct Against {
    pub why: String,
    /// A rule is about something that the shell has replaced, as `~`. Claude Code would not know it in
    /// the words that preci has.
    pub replaced: bool,
}

impl From<String> for Against {
    fn from(why: String) -> Against {
        Against {
            why,
            replaced: false,
        }
    }
}

/// Why the rules don't let preci start `words` in `dir`, if they don't.
pub(super) fn against(words: &[String], dir: &Path) -> Option<Against> {
    match Rules::here(dir) {
        Ok(rules) => rules.against(words, dir),
        Err(why) => Some(why.into()),
    }
}

/// Whether Claude Code was started with rules or settings on its command line, or nobody can say.
pub(super) fn told_by_flags() -> bool {
    let starter = Starter::find();
    let words = starter.program().and_then(Process::words);
    has_flag(words.as_deref(), &["--allowed", "--setting-sources"])
        || forbidden_by_flags(words.as_deref())
}

/// The same for rules that can forbid something.
fn forbidden_by_flags(words: Option<&[String]>) -> bool {
    has_flag(words, &["--disallowed", "--settings", "--managed-settings"])
}

/// A question to Claude is one word with spaces in it.
fn has_flag(words: Option<&[String]>, flags: &[&str]) -> bool {
    let is_flag = |word: &String| {
        let name = word.split('=').next().unwrap_or_default();
        !name.contains(' ') && flags.iter().any(|flag| name.starts_with(flag))
    };
    words.is_none_or(|words| words.iter().any(is_flag))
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
    /// one says: nothing typed in a command can change its folder and its environment. A system that
    /// doesn't show the environment leaves that of this process, which comes from there.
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
            if forbidden_by_flags(claude.words().as_deref()) {
                return Err("Claude Code was started with rules or settings on its command line, and preci can't read those".into());
            }
            let (folder, variables) = claude
                .folder_and(&["CLAUDE_CONFIG_DIR", "USERPROFILE", "HOME"])
                .ok_or("the system doesn't say in which folder Claude Code runs")?;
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

/// All settings that count in `dir`, each with its name, and where they were looked for. The reason when
/// there are some that can't be read.
pub(super) fn settings_in(dir: &Path) -> Result<(Places, Vec<(String, Value)>), String> {
    let places = Places::here(dir)?;
    let mut found = Vec::new();
    let mut files = settings_files(&places);
    files.sort();
    files.dedup();
    let files = files.iter().map(|file| policies::file(file));
    for (name, text) in files.chain(policies::places()) {
        let broken = || format!("the settings in {name} can't be read");
        if let Some(text) = text.map_err(|()| broken())? {
            let settings: Value = serde_json::from_str(&text).map_err(|_| broken())?;
            found.push((name, settings));
        }
    }
    if places.has_claude() {
        found.extend(wsl::policies()?);
    }
    Ok((places, found))
}

/// A deny or ask rule about commands.
struct Rule {
    commands: Vec<Pattern>,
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
    /// commands that it knows, such as `cat`. Each with what is [shown](Rule::shown).
    files: Vec<(String, String)>,
    /// Then a command that isn't the expected one can run outside of it.
    pub sandbox: bool,
}

impl Rules {
    /// All rules that count in `dir`. The reason when there are settings that can't be read.
    pub fn here(dir: &Path) -> Result<Rules, String> {
        let (_, found) = settings_in(dir)?;
        let mut rules = Rules::default();
        for (name, settings) in found {
            rules
                .add(&settings, &name)
                .ok_or_else(|| format!("the settings in {name} can't be read"))?;
        }
        Ok(rules)
    }

    /// Why these rules are against `words`, if they could be.
    pub fn against(&self, words: &[String], dir: &Path) -> Option<Against> {
        let look = words::look(words);
        let is_about = |p: &&Pattern| {
            p.is_about(&look.whole)
                || p.is_about(&look.inside)
                || look.code.iter().any(|code| p.is_named_in(code))
        };
        let mut all = self.deny.iter().chain(&self.ask).flat_map(|r| &r.commands);
        let replaced = all.any(|p| p.replaced && is_about(&p));
        for (name, list) in [("a deny", &self.deny), ("an ask", &self.ask)] {
            let mut list = list.iter();
            if let Some(rule) = list.find(|r| r.commands.iter().any(|p| is_about(&p))) {
                let why = format!("{name} rule ({}) could be about this", rule.shown);
                return Some(Against { why, replaced });
            }
        }
        if look.unsure && !(self.deny.is_empty() && self.ask.is_empty()) {
            let why = "it isn't certain what this starts, and there are deny or ask rules";
            return Some(why.to_string().into());
        }
        let mut files = self.files.iter();
        let (_, shown) = files.find(|(rule, _)| names_a_file_of(rule, words, dir))?;
        Some(format!("a rule about files ({shown}) could be about this").into())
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
                let tool = rule.split('(').next().unwrap_or_default().trim();
                let shown = format!("`{rule}` in {file}");
                if name != "allow" && ["Read", "Edit", "Write"].contains(&tool) {
                    self.files.push((rule.to_string(), shown));
                    continue;
                }
                let Some(text) = about_commands(rule) else {
                    continue;
                };
                if name == "allow" {
                    self.allow.push(text);
                    continue;
                }
                let commands = pattern::read(&text, tool != "Bash")?;
                if !commands.is_empty() {
                    let list = if name == "deny" {
                        &mut self.deny
                    } else {
                        &mut self.ask
                    };
                    list.push(Rule { commands, shown });
                }
            }
        }
        Some(())
    }

    /// Whether a deny or ask rule could be about one of `forms`.
    pub fn stand_against(&self, forms: &[String]) -> bool {
        let mut rules = self.deny.iter().chain(&self.ask);
        rules.any(|rule| rule.commands.iter().any(|p| p.is_about(forms)))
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

/// What is in the brackets of `Bash(npm test *)`. `None` for a rule about other tools, and for one
/// about all commands: that one treats the old and the new command alike.
fn about_commands(rule: &str) -> Option<String> {
    let (tool, rest) = rule.trim().split_once('(')?;
    let pattern = rest.strip_suffix(')').unwrap_or(rest).trim();
    let shell = ["Bash", "PowerShell"].contains(&tool.trim()) || tool.contains('*');
    (shell && !["", "*", ":*"].contains(&pattern)).then(|| pattern.to_string())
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

/// Whether one of `words` names a file that `rule` could be about, such as `Read(./.env)`. The folder
/// that the pattern starts from doesn't count, so this finds too many rather than too few. What a
/// program opens without such a word, Claude Code doesn't see either.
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
    // These take a file in ways of their own, as in `sed -n r.env`.
    let knows = ["cat", "head", "tail", "sed", "tee", "grep"];
    if words
        .iter()
        .any(|w| knows.contains(&words::program_of(w).as_str()))
    {
        let name = pattern
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_lowercase();
        let name = name
            .split(['*', '?', '[', '{'])
            .max_by_key(|part| part.len());
        let name = name.filter(|name| !name.is_empty());
        if name.is_some_and(|name| words[1..].iter().any(|w| w.to_lowercase().contains(name))) {
            return true;
        }
    }
    let mut paths = words[1..].iter().flat_map(|w| paths_in(w, dir));
    match globs {
        Some(globs) => paths.any(|path| globs.iter().any(|glob| glob.is_match(&path))),
        None => paths.next().is_some(),
    }
}

/// The paths that a word can name: itself, or a part of `--config=x`, `-cx`, `a:b`, `cat x` and `@x`.
/// A plain word such as `test` is one when the file is there.
fn paths_in(word: &str, dir: &Path) -> Vec<String> {
    let is_between = |c: char| c.is_whitespace() || "=:,;'\"`@()|&<>".contains(c);
    let mut parts: Vec<&str> = word.split(is_between).collect();
    parts.push(word);
    let short = parts
        .iter()
        .filter(|p| p.starts_with('-') && !p.starts_with("--"));
    let values: Vec<&str> = short.filter_map(|p| p.get(2..)).collect();
    parts.extend(values);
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

/// Every settings file that Claude Code may read, without those of [`policies`].
fn settings_files(places: &Places) -> Vec<PathBuf> {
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
    files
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

#[cfg(test)]
mod tests {
    use super::*;

    fn forms(text: &str) -> Vec<String> {
        vec![text.to_string()]
    }

    #[test]
    fn an_allow_rule_could_be_or_surely_is_about_a_command() {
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
        for rule in ["Bash", "Bash(*)", "Bash(:*)", "*", "Read(./x)", "WebFetch"] {
            assert_eq!(about_commands(rule), None, "{rule}");
        }
    }

    #[test]
    fn only_a_command_can_be_one_inside_of_a_command() {
        let about = |rule: &str, text: &str| {
            let mut rules = Rules::default();
            let settings = serde_json::json!({"permissions": {"deny": [format!("Bash({rule})")]}});
            rules.add(&settings, "x").unwrap();
            let words: Vec<String> = text.split(' ').map(String::from).collect();
            rules.against(&words, Path::new(".")).is_some()
        };
        assert!(about("rm *", "timeout 9 rm x"));
        assert!(about("rm:*", "timeout 9 rm"));
        assert!(about("rm*", "timeout 9 rmdir x"));
        assert!(about("* --force", "timeout 9 git push --force"));
        assert!(!about("rm *", "timeout 9 rmdir x"));
        assert!(!about("rm *", "cargo test rm"));
        assert!(!about("npm test", "cargo npm tests"));
        assert!(about("rm *", "python -c system('rm')"));
        assert!(!about("rm *", "python -c print(1)"));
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
            ("Read(./.env)", "a .env"),
            ("Read(./.env)", "X=$(shell cat .env)"),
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
