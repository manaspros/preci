//! The recipes of `make`, `just`, `task`, `mise`, `composer` and `deno`, as far as preci can read them.
//!
//! None of these files is run, so what only its own program can work out is not known: a value from
//! `$(shell ...)`, a file that isn't there, a key that no line here handles. Then the answer says so
//! ([`Recipe::unknown`]), and nothing runs unasked.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_norway::Value;

use crate::text_of;

/// How deep files include each other.
const MOST_FILES: usize = 10;
/// A value with more text than this is not worked out.
const MOST_TEXT: usize = 10_000;
/// How deep variables stand in each other.
const MOST_DEPTH: usize = 20;

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Recipe {
    /// The recipes that run before it, and with it.
    pub needs: Vec<String>,
    /// Each one is a text for the shell.
    pub lines: Vec<String>,
    /// What its commands get.
    pub env: Vec<(String, String)>,
    /// The folder where it runs, seen from the file.
    pub folder: Option<String>,
    /// The part that preci can't read.
    pub unknown: Option<String>,
}

impl Recipe {
    fn unknown(part: impl Into<String>) -> Recipe {
        Recipe {
            unknown: Some(part.into()),
            ..Recipe::default()
        }
    }

    fn not_known(&mut self, part: impl Into<String>) {
        self.unknown.get_or_insert(part.into());
    }
}

/// All that one folder says about the recipes of one tool. A big file is read once.
pub(crate) enum Recipes {
    Rules(Rules),
    /// Those of the other tools, by their names.
    Named(HashMap<String, Recipe>),
}

impl Recipes {
    /// `None` when there is no such file.
    pub(crate) fn read(root: &Path, folder: &str, tool: &str) -> Option<Recipes> {
        let at = |file: &str| match folder {
            "" => file.to_string(),
            _ => format!("{folder}/{file}"),
        };
        let files: &[&str] = match tool {
            "make" => &["GNUmakefile", "makefile", "Makefile"],
            "just" => &["justfile", "Justfile", ".justfile"],
            "task" => &[
                "Taskfile.yml",
                "taskfile.yml",
                "Taskfile.yaml",
                "taskfile.yaml",
                "Taskfile.dist.yml",
                "Taskfile.dist.yaml",
            ],
            "composer" => &["composer.json"],
            "deno" => &["deno.json", "deno.jsonc"],
            "mise" => &[
                "mise.toml",
                ".mise.toml",
                "mise/config.toml",
                ".config/mise.toml",
            ],
            _ => return None,
        };
        let file = files.iter().find(|f| root.join(at(f)).is_file())?;
        if ["make", "just"].contains(&tool) {
            let mut rules = Rules::new(tool == "just");
            rules.read(root, folder, file, 0);
            return Some(Recipes::Rules(rules));
        }
        let read = text_of(root, &at(file)).and_then(|text| match tool {
            "task" => tasks(&text),
            "composer" => composer(&text),
            "deno" => deno(&text),
            _ => mise(&text),
        });
        Some(match read {
            Some(all) => Recipes::Named(all),
            None => {
                let mut rules = Rules::new(false);
                rules.unsure = Some((*file).to_string());
                Recipes::Rules(rules)
            }
        })
    }

    pub(crate) fn get(&self, name: &str) -> Recipe {
        let missing = || Recipe::unknown(format!("{name}: not found"));
        match self {
            Recipes::Rules(rules) => rules.get(name),
            Recipes::Named(all) => all.get(name).cloned().unwrap_or_else(missing),
        }
    }

    /// What runs when nobody names a recipe.
    pub(crate) fn first(&self) -> Option<String> {
        match self {
            Recipes::Rules(rules) => rules.first.clone(),
            Recipes::Named(all) => all.contains_key("default").then(|| "default".to_string()),
        }
    }
}

// ---- make and just ---------------------------------------------------------------------------

/// The rules of a Makefile or justfile with the files that it includes.
pub(crate) struct Rules {
    just: bool,
    /// The values of a variable. One that is set twice may have either.
    variables: HashMap<String, Vec<String>>,
    rules: HashMap<String, Vec<Rule>>,
    first: Option<String>,
    /// Commands that run with each recipe: `X := $(shell ...)`.
    always: Vec<String>,
    env: Vec<(String, String)>,
    /// Why nobody can say what any of the recipes does.
    unsure: Option<String>,
}

#[derive(Default, Clone)]
struct Rule {
    needs: String,
    lines: Vec<String>,
    /// Those of a recipe of just, with their values when nobody gives one.
    parameters: Vec<(String, Option<String>)>,
}

impl Rules {
    fn new(just: bool) -> Rules {
        let given = [
            ("MAKE", "make"),
            ("CURDIR", "."),
            ("RM", "rm -f"),
            ("CC", "cc"),
            ("CXX", "c++"),
            ("AR", "ar"),
        ];
        let given = given.map(|(name, value)| (name.to_string(), vec![value.to_string()]));
        Rules {
            just,
            variables: if just {
                HashMap::new()
            } else {
                given.into_iter().collect()
            },
            rules: HashMap::new(),
            first: None,
            always: vec![],
            env: vec![],
            unsure: None,
        }
    }

    fn not_sure(&mut self, why: &str) {
        let why: String = why.trim().chars().take(200).collect();
        self.unsure.get_or_insert(why);
    }

    fn read(&mut self, root: &Path, folder: &str, file: &str, deep: usize) {
        let path = match folder {
            "" => file.to_string(),
            _ => format!("{folder}/{file}"),
        };
        let text = text_of(root, &path).filter(|_| deep < MOST_FILES);
        let Some(text) = text else {
            return self.not_sure(file);
        };
        let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
        // The rules that the lines below them belong to.
        let mut now: Vec<(String, usize)> = vec![];
        let mut define = false;
        for line in joined.lines() {
            let bare = line.trim();
            if define {
                define = bare != "endef";
                continue;
            }
            let indented = match self.just {
                true => line.starts_with([' ', '\t']),
                false => line.starts_with('\t'),
            };
            if indented && !now.is_empty() {
                for (name, at) in &now {
                    if let Some(rule) = self.rules.get_mut(name).and_then(|r| r.get_mut(*at)) {
                        rule.lines.push(bare.to_string());
                    }
                }
                continue;
            }
            if bare.is_empty() || bare.starts_with('#') {
                continue;
            }
            let first = bare.split([' ', '\t', '(']).next().unwrap_or("");
            if !self.just {
                match first {
                    "ifeq" | "ifneq" | "ifdef" | "ifndef" | "else" | "endif" => continue,
                    "define" => {
                        define = true;
                        let name = bare.split_whitespace().nth(1).unwrap_or("");
                        self.set(name, "$(shell)", '=');
                        continue;
                    }
                    "include" | "-include" | "sinclude" => {
                        now.clear();
                        self.include(root, folder, bare, first != "include", deep);
                        continue;
                    }
                    "unexport" | "vpath" | "undefine" => continue,
                    _ => {}
                }
            } else {
                match first {
                    "import" | "import?" => {
                        now.clear();
                        let file = bare.split(['\'', '"']).nth(1).unwrap_or("");
                        let there = root.join(folder).join(file).is_file();
                        match file {
                            "" => self.not_sure(bare),
                            _ if !there && first == "import?" => {}
                            _ if file.contains("..") || file.starts_with(['/', '~']) => {
                                self.not_sure(bare);
                            }
                            _ => self.read(root, folder, file, deep + 1),
                        }
                        continue;
                    }
                    // Its settings can name another shell or load the person's `.env`.
                    "set" => {
                        now.clear();
                        let known = [
                            "positional-arguments",
                            "export",
                            "fallback",
                            "ignore-comments",
                            "quiet",
                            "unstable",
                            "allow-duplicate-recipes",
                            "allow-duplicate-variables",
                            "windows-shell",
                            "windows-powershell",
                        ];
                        let what = bare[3..].trim_start();
                        let what = what.split([' ', ':']).next().unwrap_or("");
                        let shell = what == "shell"
                            && ["\"bash\"", "\"sh\"", "'bash'", "'sh'"]
                                .iter()
                                .any(|s| bare.contains(s));
                        if !known.contains(&what) && !shell {
                            self.not_sure(bare);
                        }
                        continue;
                    }
                    "mod" | "mod?" => continue,
                    "alias" => {
                        let words: Vec<&str> = bare.split_whitespace().collect();
                        if let ["alias", name, ":=", of] = words[..] {
                            self.add(name, of, vec![]);
                        }
                        continue;
                    }
                    _ if bare.starts_with('[') => continue,
                    _ => {}
                }
            }
            if self.assigns(bare) {
                now.clear();
                continue;
            }
            now = self.rule(bare);
        }
    }

    fn include(&mut self, root: &Path, folder: &str, line: &str, maybe: bool, deep: usize) {
        for file in line.split_whitespace().skip(1) {
            let Some(file) = self.value(file, 0) else {
                self.not_sure(line);
                continue;
            };
            for file in file.split_whitespace() {
                // An `.env` has the settings of the person.
                let name = file.rsplit('/').next().unwrap_or(file);
                let outside = file.starts_with(['/', '~']) || file.split('/').any(|p| p == "..");
                if name.starts_with(".env") || file.contains(['*', '$']) || outside {
                    self.not_sure(line);
                } else if !(maybe && !root.join(folder).join(file).exists()) {
                    self.read(root, folder, file, deep + 1);
                }
            }
        }
    }

    /// Whether the line sets a variable: `X := y`, `export X = y`.
    fn assigns(&mut self, line: &str) -> bool {
        let (exported, line) = match line.strip_prefix("export ") {
            Some(rest) => (true, rest.trim_start()),
            None => (false, line),
        };
        let line = line.strip_prefix("override ").unwrap_or(line).trim_start();
        let plain = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
        let end = line.find(|c| !plain(c)).unwrap_or(line.len());
        let (name, rest) = line.split_at(end);
        let rest = rest.trim_start();
        let how = [":::=", "::=", ":=", "?=", "+=", "!=", "="]
            .into_iter()
            .find(|o| rest.starts_with(o));
        let Some(how) = how.filter(|_| !name.is_empty()) else {
            // `export` alone, or `export X`.
            return exported || line == "export";
        };
        let value = rest[how.len()..].trim();
        if self.just {
            let quoted = ['\'', '"'].into_iter().find_map(|q| {
                let inner = value.strip_prefix(q)?.strip_suffix(q)?;
                (!inner.contains(q) && !inner.contains('\\')).then_some(inner)
            });
            if let Some(command) = value.strip_prefix('`').and_then(|v| v.strip_suffix('`')) {
                self.always.push(command.to_string());
            }
            // Anything else is worked out by just.
            self.set(name, quoted.unwrap_or("{{?}}"), '=');
            if exported {
                self.env.push((name.to_string(), format!("{{{{{name}}}}}")));
            }
            return true;
        }
        // A comment ends the value.
        let value = value.split(" #").next().unwrap_or(value).trim_end();
        match how {
            "!=" => {
                self.always.push(value.to_string());
                self.set(name, "$(shell)", '=');
            }
            "+=" => self.set(name, value, '+'),
            _ => {
                if name == "SHELL" {
                    let shell = value.rsplit('/').next().unwrap_or(value);
                    if !["sh", "bash", "bash -e", "env bash"].contains(&shell) {
                        self.not_sure(line);
                    }
                }
                if [".SHELLFLAGS", "MAKEFLAGS", ".DEFAULT_GOAL"].contains(&name) {
                    match name {
                        ".DEFAULT_GOAL" => self.first = Some(value.to_string()),
                        // `--eval` and the like.
                        "MAKEFLAGS" if value.contains("--eval") => self.not_sure(line),
                        _ => {}
                    }
                }
                self.commands_in(value);
                self.set(name, value, '=');
            }
        }
        if exported {
            self.env.push((name.to_string(), format!("$({name})")));
        }
        true
    }

    /// `$(shell ...)` in the value of a variable runs when make reads the file.
    fn commands_in(&mut self, value: &str) {
        let mut rest = value;
        while let Some((_, after)) = rest
            .split_once("$(shell ")
            .or_else(|| rest.split_once("${shell "))
        {
            let mut open = 1;
            let end = after.find(|c| {
                open += match c {
                    '(' | '{' => 1,
                    ')' | '}' => -1,
                    _ => 0,
                };
                open == 0
            });
            let end = end.unwrap_or(after.len());
            self.always.push(after[..end].to_string());
            rest = &after[end..];
        }
        if value.contains("$(eval") || value.contains("${eval") {
            self.not_sure(value);
        }
    }

    fn set(&mut self, name: &str, value: &str, how: char) {
        let values = self.variables.entry(name.to_string()).or_default();
        if how == '+' {
            for old in values.iter_mut() {
                old.push(' ');
                old.push_str(value);
            }
        }
        if (how != '+' || values.is_empty()) && !values.iter().any(|v| v == value) {
            values.push(value.to_string());
        }
    }

    fn add(&mut self, name: &str, needs: &str, parameters: Vec<(String, Option<String>)>) -> usize {
        if self.first.is_none() && !name.starts_with('.') {
            self.first = Some(name.to_string());
        }
        let rules = self.rules.entry(name.to_string()).or_default();
        rules.push(Rule {
            needs: needs.to_string(),
            lines: vec![],
            parameters,
        });
        rules.len() - 1
    }

    /// `test: lint ; go test ./...`, or `test filter='': lint` of just.
    fn rule(&mut self, line: &str) -> Vec<(String, usize)> {
        if self.just {
            return self.just_rule(line);
        }
        // `$(eval ...)` and other calls write rules that nobody sees here.
        if line.starts_with("$(") && !line.contains(':') {
            self.not_sure(line);
            return vec![];
        }
        let Some((head, needs)) = colon(line) else {
            self.not_sure(line);
            return vec![];
        };
        let needs = needs.trim_start_matches(':');
        let (needs, command) = match needs.split_once(';') {
            Some((needs, command)) => (needs, Some(command.trim().to_string())),
            None => (needs, None),
        };
        let needs = needs.split('#').next().unwrap_or("");
        let head = head.trim_end_matches('&');
        let mut out = vec![];
        for word in head.split_whitespace() {
            let names = match self.value(word, 0) {
                Some(names) => names,
                // `$(BIN)/tool` is a file, but `$(X)` can be any name.
                None if word.contains('/') => continue,
                None => {
                    self.not_sure(line);
                    continue;
                }
            };
            for name in names.split_whitespace() {
                // A value for this target only: `test: export X = y`.
                if needs.contains('=') {
                    let own = needs.trim().trim_start_matches("export ");
                    if let Some((name, _)) = own.split_once(['=', ':', '?', '+']) {
                        self.set(name.trim(), "$(shell)", '=');
                    }
                    if needs.contains("export ") {
                        self.not_sure(line);
                    }
                    continue;
                }
                let at = self.add(name, needs, vec![]);
                if let Some(command) = &command
                    && let Some(rule) = self.rules.get_mut(name).and_then(|r| r.get_mut(at))
                {
                    rule.lines.push(command.clone());
                }
                out.push((name.to_string(), at));
            }
        }
        out
    }

    fn just_rule(&mut self, line: &str) -> Vec<(String, usize)> {
        // A `:` can also stand in the value of a parameter.
        let mut quote = None;
        let end = line.find(|c| match (quote, c) {
            (Some(q), c) if q == c => {
                quote = None;
                false
            }
            (None, '\'' | '"' | '`') => {
                quote = Some(c);
                false
            }
            (None, ':') => true,
            _ => false,
        });
        let Some(end) = end else {
            self.not_sure(line);
            return vec![];
        };
        let (head, needs) = (&line[..end], &line[end + 1..]);
        let mut words = head.trim_start_matches('@').split_whitespace();
        let Some(name) = words.next() else {
            return vec![];
        };
        let parameters = words.map(|word| {
            let own = word.trim_start_matches(['$', '+', '*']);
            let (name, value) = match own.split_once('=') {
                Some((name, value)) => {
                    let quoted = value.trim_matches(['\'', '"']);
                    let plain = value.len() >= 2 && value.starts_with(['\'', '"']);
                    (name, plain.then(|| quoted.to_string()))
                }
                // `*args` may be empty.
                None => (own, word.starts_with('*').then(String::new)),
            };
            (name.to_string(), value)
        });
        let parameters = parameters.collect();
        let needs = needs.split('#').next().unwrap_or("");
        let at = self.add(name, needs, parameters);
        vec![(name.to_string(), at)]
    }

    /// `text` with the values of its variables. `None` for one that only the tool can work out.
    fn value(&self, text: &str, deep: usize) -> Option<String> {
        self.value_with(text, deep, &[])
    }

    fn value_with(
        &self,
        text: &str,
        deep: usize,
        own: &[(String, Option<String>)],
    ) -> Option<String> {
        if deep > MOST_DEPTH || text.len() > MOST_TEXT {
            return None;
        }
        let (open, close) = if self.just { ("{{", "}}") } else { ("$", "") };
        let mut out = String::new();
        let mut rest = text;
        while let Some((before, after)) = rest.split_once(open) {
            out.push_str(before);
            let (name, behind) = if self.just {
                after.split_once(close)?
            } else {
                match after.chars().next()? {
                    // A `$` for the shell.
                    '$' => {
                        out.push('$');
                        rest = &after[1..];
                        continue;
                    }
                    '(' => after[1..].split_once(')')?,
                    '{' => after[1..].split_once('}')?,
                    c if c.is_ascii_alphanumeric() => after.split_at(1),
                    _ => return None,
                }
            };
            let name = name.trim();
            match own.iter().find(|(n, _)| n == name) {
                Some((_, value)) => out.push_str(value.as_ref()?),
                None => {
                    let [value] = &self.variables.get(name)?[..] else {
                        return None;
                    };
                    let value = match self.just {
                        // Its values are texts, not worked out again.
                        true => (value != "{{?}}").then(|| value.clone())?,
                        false => self.value(value, deep + 1)?,
                    };
                    out.push_str(&value);
                }
            }
            if out.len() > MOST_TEXT {
                return None;
            }
            rest = behind;
        }
        Some(out + rest)
    }

    fn get(&self, name: &str) -> Recipe {
        let mut out = Recipe {
            unknown: self.unsure.clone(),
            lines: self.always.clone(),
            ..Recipe::default()
        };
        for (name, value) in &self.env {
            match self.value(value, 0) {
                Some(value) => out.env.push((name.clone(), value)),
                None => out.not_known(format!("export {name}")),
            }
        }
        let Some(rules) = self.rules.get(name) else {
            out.not_known(format!("{name}: not found"));
            return out;
        };
        for rule in rules {
            self.needs(rule, &mut out);
            // Its first line can name another program: `#!/usr/bin/env python3`.
            if let Some(first) = rule
                .lines
                .first()
                .filter(|l| self.just && l.starts_with("#!"))
            {
                if !first.ends_with("sh") {
                    out.not_known(first.clone());
                }
                let whole = rule.lines[1..].join("\n");
                self.line(&whole, rule, &mut out);
                continue;
            }
            for line in &rule.lines {
                let line = line.trim_start_matches(['@', '-', '+', ' ']);
                self.line(line, rule, &mut out);
            }
        }
        out
    }

    fn line(&self, line: &str, rule: &Rule, out: &mut Recipe) {
        // The name of the target.
        let line = match self.just {
            true => line.to_string(),
            false => line.replace("$@", "target"),
        };
        match self.value_with(&line, 0, &rule.parameters) {
            Some(line) => out.lines.push(line),
            // The rest of the line can still say what it does.
            None => {
                out.not_known(line.clone());
                out.lines.push(
                    line.replace("$(", "${")
                        .replace("{{", "$")
                        .replace("}}", ""),
                );
            }
        }
    }

    fn needs(&self, rule: &Rule, out: &mut Recipe) {
        let Some(needs) = self.value_with(&rule.needs, 0, &rule.parameters) else {
            out.not_known(rule.needs.trim());
            return;
        };
        // `(build "x")` of just gives an argument.
        if needs.contains(['(', '%', '*']) {
            out.not_known(needs.trim());
        }
        let words = needs.split_whitespace();
        let words = words.map(|w| w.trim_matches(['(', ')']));
        let words = words.filter(|w| !w.is_empty() && *w != "|" && *w != "&&");
        out.needs.extend(words.map(str::to_string));
    }
}

/// The head of a rule and what follows its `:`, which is not the one of a `$(X:a=b)`.
fn colon(line: &str) -> Option<(&str, &str)> {
    let mut open = 0;
    let at = line.find(|c| {
        match c {
            '(' | '{' => open += 1,
            ')' | '}' => open -= 1,
            _ => {}
        }
        c == ':' && open == 0
    })?;
    Some((&line[..at], &line[at + 1..]))
}

// ---- the others ------------------------------------------------------------------------------

fn list(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Sequence(items)) => items.clone(),
        Some(Value::Null) | None => vec![],
        Some(value) => vec![value.clone()],
    }
}

fn plain(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// The tasks of a Taskfile.
fn tasks(text: &str) -> Option<HashMap<String, Recipe>> {
    let doc: Value = serde_norway::from_str(text).ok()?;
    let mut general = None;
    // An `.env` has the settings of the person, and `set` changes how the shell reads.
    if let Some(key) = ["dotenv", "set", "shopt"]
        .iter()
        .find(|k| doc.get(**k).is_some())
    {
        general = Some(format!("{key}:"));
    }
    let given = values(doc.get("vars"));
    let tasks = doc.get("tasks")?.as_mapping()?;
    let all = tasks.iter().filter_map(|(name, task)| {
        let name = plain(name)?;
        let mut out = task_of(task, &given, doc.get("env"));
        if let Some(key) = &general {
            out.not_known(key);
        }
        Some((name, out))
    });
    let mut all: HashMap<String, Recipe> = all.collect();
    // Its aliases are names, too.
    for (name, task) in tasks {
        for alias in list(task.get("aliases")) {
            if let (Some(name), Some(alias)) = (plain(name), plain(&alias))
                && let Some(recipe) = all.get(&name).cloned()
            {
                all.entry(alias).or_insert(recipe);
            }
        }
    }
    Some(all)
}

/// Variables with a plain value.
fn values(vars: Option<&Value>) -> HashMap<String, String> {
    let vars = vars.and_then(Value::as_mapping).into_iter().flatten();
    let vars = vars.filter_map(|(name, value)| Some((plain(name)?, plain(value)?)));
    vars.collect()
}

fn task_of(task: &Value, given: &HashMap<String, String>, env: Option<&Value>) -> Recipe {
    const SAID: [&str; 16] = [
        "desc",
        "summary",
        "silent",
        "aliases",
        "sources",
        "generates",
        "method",
        "run",
        "internal",
        "interactive",
        "ignore_error",
        "prefix",
        "label",
        "platforms",
        "prompt",
        "watch",
    ];
    const READ: [&str; 9] = [
        "cmds",
        "cmd",
        "deps",
        "vars",
        "env",
        "dir",
        "status",
        "preconditions",
        "requires",
    ];
    let mut out = Recipe::default();
    let mut given = given.clone();
    let mut items = vec![];
    let mut deps = vec![];
    if let Value::Mapping(map) = task {
        for key in map.keys().filter_map(Value::as_str) {
            if !SAID.contains(&key) && !READ.contains(&key) {
                out.not_known(format!("{key}:"));
            }
        }
        // One that hides a variable of the file with a value from a command.
        let own = task.get("vars").and_then(Value::as_mapping);
        for (name, value) in own.into_iter().flatten() {
            let Some(name) = plain(name) else { continue };
            match plain(value) {
                Some(value) => given.insert(name, value),
                None => given.remove(&name),
            };
        }
        items.extend(list(task.get("cmds")));
        items.extend(list(task.get("cmd")));
        for key in ["status", "preconditions"] {
            items.extend(list(task.get(key)).into_iter().map(|v| match v.get("sh") {
                Some(sh) => sh.clone(),
                None => v,
            }));
        }
        deps = list(task.get("deps"));
        out.folder = task.get("dir").and_then(plain);
    } else {
        items = list(Some(task));
    }
    for env in [env, task.get("env")] {
        for (name, value) in env.and_then(Value::as_mapping).into_iter().flatten() {
            match (plain(name), plain(value).and_then(|v| filled(&v, &given))) {
                (Some(name), Some(value)) => out.env.push((name, value)),
                (name, _) => out.not_known(name.unwrap_or_default()),
            }
        }
    }
    let known = |item: &Value, keys: &[&str]| {
        let map = item.as_mapping().into_iter().flatten();
        let mut names = map.filter_map(|(key, _)| key.as_str());
        names.all(|key| keys.contains(&key))
    };
    for item in deps {
        match (&item, item.get("task").and_then(Value::as_str)) {
            (Value::String(name), _) => out.needs.push(name.clone()),
            (_, Some(name)) if known(&item, &["task", "silent"]) => out.needs.push(name.into()),
            (_, name) => {
                out.needs.extend(name.map(str::to_string));
                out.not_known("deps:");
            }
        }
    }
    for item in items {
        let text = match &item {
            Value::String(text) => Some(text.as_str()),
            // It runs at the end.
            _ => ["cmd", "defer"].iter().find_map(|k| item.get(*k)?.as_str()),
        };
        if let Some(name) = item.get("task").and_then(Value::as_str) {
            out.needs.push(name.to_string());
            if !known(&item, &["task", "silent", "ignore_error"]) {
                out.not_known(format!("task: {name}"));
            }
            continue;
        }
        let keys = ["cmd", "defer", "silent", "ignore_error", "platforms", "msg"];
        if text.is_none() || !known(&item, &keys) {
            out.not_known("cmds:");
        }
        let Some(text) = text else { continue };
        match filled(text, &given) {
            Some(text) => out.lines.push(text),
            None => {
                out.not_known(text);
                out.lines.push(text.replace("{{.", "$").replace("}}", ""));
            }
        }
    }
    out
}

/// `text` with the values of `{{.NAME}}`. `None` for all that a Taskfile can work out.
fn filled(text: &str, given: &HashMap<String, String>) -> Option<String> {
    let mut out = text.to_string();
    for _ in 0..MOST_DEPTH {
        let Some((before, after)) = out.split_once("{{") else {
            return Some(out);
        };
        let (name, behind) = after.split_once("}}")?;
        let name = name.trim().trim_matches('-').trim().strip_prefix('.')?;
        let value = match name {
            // Nobody gives any.
            "CLI_ARGS" => "",
            "TASKFILE_DIR" | "ROOT_DIR" => ".",
            name => given.get(name)?,
        };
        if before.len() + value.len() + behind.len() > MOST_TEXT {
            return None;
        }
        out = format!("{before}{value}{behind}");
    }
    None
}

/// The scripts of a `composer.json`.
fn composer(text: &str) -> Option<HashMap<String, Recipe>> {
    let doc: serde_json::Value = serde_json::from_str(text).ok()?;
    let scripts = doc.get("scripts").and_then(|s| s.as_object());
    let all = scripts.into_iter().flatten().map(|(name, script)| {
        let mut out = Recipe::default();
        let lines: Vec<Option<&str>> = match script {
            serde_json::Value::Array(lines) => lines.iter().map(|l| l.as_str()).collect(),
            line => vec![line.as_str()],
        };
        for line in lines {
            let Some(line) = line else {
                out.not_known(name);
                continue;
            };
            let method = line.split(' ').next().unwrap_or("").contains("::");
            match line.strip_prefix('@') {
                Some(rest) if rest.starts_with("php ") || rest.starts_with("composer ") => {
                    out.lines.push(rest.to_string());
                }
                Some(rest) if rest.starts_with("putenv ") => {
                    let set = rest[7..].split_once('=');
                    match set {
                        Some((name, value)) => out.env.push((name.into(), value.into())),
                        None => out.not_known(line),
                    }
                }
                Some(rest) => {
                    let mut words = rest.split_whitespace();
                    out.needs.extend(words.next().map(str::to_string));
                    if words.next().is_some() {
                        out.not_known(line);
                    }
                }
                // PHP code, by the name of its class.
                None if method => out.not_known(line),
                None => out.lines.push(line.to_string()),
            }
        }
        (name.clone(), out)
    });
    Some(all.collect())
}

/// The tasks of a `deno.json`. With comments it is no JSON, but YAML reads most of these.
fn deno(text: &str) -> Option<HashMap<String, Recipe>> {
    let doc: Value = serde_norway::from_str(text).ok()?;
    let tasks = doc.get("tasks").and_then(Value::as_mapping);
    let all = tasks.into_iter().flatten().filter_map(|(name, task)| {
        let command = task.as_str().or_else(|| task.get("command")?.as_str());
        let needs = list(task.get("dependencies"));
        let needs: Vec<String> = needs.iter().filter_map(plain).collect();
        let mut out = Recipe {
            lines: command.map(str::to_string).into_iter().collect(),
            needs,
            ..Recipe::default()
        };
        if out.lines.is_empty() && out.needs.is_empty() {
            out.not_known(plain(name)?);
        }
        Some((plain(name)?, out))
    });
    Some(all.collect())
}

/// The tasks of a `mise.toml`.
fn mise(text: &str) -> Option<HashMap<String, Recipe>> {
    use toml_edit::{Item, TableLike};

    const SAID: [&str; 10] = [
        "description",
        "alias",
        "sources",
        "outputs",
        "hide",
        "quiet",
        "silent",
        "raw",
        "interactive",
        "timeout",
    ];
    let doc: toml_edit::DocumentMut = text.parse().ok()?;
    let strings = |item: Option<&Item>| -> Option<Vec<String>> {
        let Some(item) = item else {
            return Some(vec![]);
        };
        if let Some(text) = item.as_str() {
            return Some(vec![text.to_string()]);
        }
        let all = item.as_array()?.iter();
        all.map(|v| v.as_str().map(str::to_string)).collect()
    };
    let pairs = |out: &mut Recipe, env: Option<&dyn TableLike>| {
        for (name, value) in env.into_iter().flat_map(|t| t.iter()) {
            let number = || value.as_integer().map(|n| n.to_string());
            match value.as_str().map(str::to_string).or_else(number) {
                // `_.file` reads the person's `.env`.
                Some(value) if name != "_" && !value.contains("{{") => {
                    out.env.push((name.to_string(), value));
                }
                _ => out.not_known(format!("env.{name}")),
            }
        }
    };
    let env = doc.get("env").and_then(Item::as_table_like);
    let tasks = doc.get("tasks").and_then(Item::as_table_like);
    let all = tasks
        .into_iter()
        .flat_map(|t| t.iter())
        .map(|(name, task)| {
            let mut out = Recipe::default();
            pairs(&mut out, env);
            let Some(task) = task.as_table_like() else {
                match strings(Some(task)) {
                    Some(lines) => out.lines = lines,
                    None => out.not_known(name),
                }
                return (name.to_string(), out);
            };
            pairs(&mut out, task.get("env").and_then(Item::as_table_like));
            out.folder = task.get("dir").and_then(Item::as_str).map(str::to_string);
            for (key, value) in task.iter() {
                match key {
                    "run" => match strings(Some(value)) {
                        Some(lines) => out.lines.extend(lines),
                        None => out.not_known(format!("{name}: run")),
                    },
                    "depends" | "depends_post" => match strings(Some(value)) {
                        Some(names) => out.needs.extend(names),
                        None => out.not_known(format!("{name}: {key}")),
                    },
                    "env" | "dir" | "wait_for" => {}
                    _ if SAID.contains(&key) => {}
                    _ => out.not_known(format!("{name}: {key}")),
                }
            }
            if out
                .lines
                .iter()
                .any(|l| l.starts_with("#!") || l.contains("{{"))
            {
                let line = out.lines.join(" ");
                out.not_known(line);
            }
            (name.to_string(), out)
        });
    let all: HashMap<String, Recipe> = all.collect();
    Some(all)
}

/// The tasks that others wait for in a `turbo.json`, by their names. `None` for one that can't be read.
pub(crate) fn turbo_needs(text: &str, names: &[String]) -> Option<Vec<String>> {
    let doc: Value = serde_norway::from_str(text).ok()?;
    let tasks = doc.get("tasks").or_else(|| doc.get("pipeline"));
    let mut out: Vec<String> = names.to_vec();
    let mut seen: HashSet<String> = names.iter().cloned().collect();
    let mut i = 0;
    while i < out.len() {
        let name = out[i].clone();
        let of = |key: &Value| {
            let key = key.as_str().unwrap_or("");
            key == name || key.rsplit('#').next() == Some(&name)
        };
        let all = tasks.and_then(Value::as_mapping).into_iter().flatten();
        for (_, task) in all.filter(|(key, _)| of(key)) {
            for need in list(task.get("dependsOn")) {
                let need = need
                    .as_str()
                    .unwrap_or("")
                    .trim_start_matches('^')
                    .to_string();
                let need = need.rsplit('#').next().unwrap_or("").to_string();
                if !need.is_empty() && !need.starts_with('$') && seen.insert(need.clone()) {
                    out.push(need);
                }
            }
        }
        i += 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make(text: &str, name: &str) -> Recipe {
        let folder = std::env::temp_dir().join(format!("preci-recipes-{}", std::process::id()));
        let folder = folder.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Makefile"), text).unwrap();
        let read = Recipes::read(&folder, "", "make").unwrap().get("test");
        let _ = std::fs::remove_dir_all(&folder);
        read
    }

    #[test]
    fn a_makefile_is_read_as_make_does() {
        let plain = make(
            "A = b\nX := $(A) c\n.PHONY: test\ntest: lint $(A) | dir ; @echo 1\n\t@$(X) $$HOME\nlint:\n",
            "plain",
        );
        assert_eq!(plain.needs, ["lint", "b", "dir"]);
        assert_eq!(plain.lines, ["echo 1", "b c $HOME"]);
        assert_eq!(plain.unknown, None);
        for (name, text) in [
            ("unset", "test:\n\t$(NOBODY) up\n"),
            (
                "twice",
                "ifdef CI\nX = a\nelse\nX = b\nendif\ntest:\n\t$(X)\n",
            ),
            ("shell", "X := $(shell git push)\ntest:\n\t$(X)\n"),
            ("missing", "include nothing.mk\ntest:\n\tgo test\n"),
            (
                "rules",
                "$(foreach x,a b,$(eval $(x): c))\ntest:\n\tgo test\n",
            ),
            ("own", "test: export A = b\ntest:\n\tgo test\n"),
            ("pattern", "te%:\n\tgo test\n"),
        ] {
            assert!(make(text, name).unknown.is_some(), "{text}");
        }
        assert!(
            make("X := $(shell git push)\ntest:\n\tgo test\n", "always")
                .lines
                .contains(&"git push".to_string())
        );
    }

    #[test]
    fn a_taskfile_says_what_it_does_not_know() {
        let read = |task: &str| {
            let text = format!("vars: {{ DC: docker compose }}\ntasks:\n  test:\n    {task}\n");
            tasks(&text).unwrap().remove("test").unwrap()
        };
        let good = read("cmds: ['{{.DC}} up', { task: lint }]");
        assert_eq!(
            (good.lines, good.needs),
            (vec!["docker compose up".into()], vec!["lint".into()])
        );
        assert_eq!(good.unknown, None);
        for odd in [
            "cmds: ['{{.NOBODY}} up']",
            "cmds: ['{{if eq OS \"linux\"}}a{{end}}']",
            "cmds: [{ for: [a], cmd: x }]",
            "dotenv: ['.env']\n    cmds: [x]",
        ] {
            assert!(read(odd).unknown.is_some(), "{odd}");
        }
    }

    #[test]
    fn the_needs_of_a_turbo_task_are_followed() {
        let text =
            r#"{"tasks":{"test":{"dependsOn":["^build","a#db"]},"build":{"dependsOn":["gen"]}}}"#;
        let all = turbo_needs(text, &["test".into()]).unwrap();
        assert_eq!(all, ["test", "build", "db", "gen"]);
    }
}
