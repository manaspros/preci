//! What the scripts of a repo do: those in a `package.json`, also in the packages of a workspace, the
//! recipes of `make`, `just`, `task`, `mise` and `composer`, and files such as `bin/ci`.
//!
//! `npm run lint` is a check by its name. In many projects it is `eslint . --fix`, and that changes
//! the user's files. So the text of a script is read for commands that change files, publish, or need
//! more than the source. Any other command is fine: most scripts start a program that no list knows.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_norway::Value;

use crate::shell;
use crate::verdict::{self, tool_name};
use crate::{NotHere, Why, is_file, needs, read_optional};

/// Scripts of one step that are read. More than this is a circle, or nothing to decide by reading.
const MOST_SCRIPTS: usize = 400;
/// Folders of a workspace that are looked at.
const MOST_PACKAGES: usize = 300;

type Folder = Vec<String>;

/// The reason why a step, or a script that it runs, has to stay in hosted CI or be picked by a
/// person. `None` also when there is no such script: then only its name counts. `dir` is the folder
/// that the step starts in.
pub(crate) fn held_back(root: &Path, dir: Option<&str>, step: &str) -> Option<NotHere> {
    let find = || {
        let start = enter(&vec![], dir.unwrap_or("."))?;
        let mut reader = Reader::new(root);
        let (mut reason, folder) = reader.text(&start, step, None)?;
        // The command would run in another folder than the step.
        reason.check = reason.check.filter(|_| folder == start);
        Some(reason)
    };
    let key = (dir.unwrap_or(".").to_string(), step.to_string());
    known(root, |k| &mut k.held, key, find)
}

/// Every command that a step runs, also in the scripts that it starts.
pub(crate) fn commands_of(root: &Path, dir: Option<&str>, step: &str) -> Vec<String> {
    let find = || {
        let mut reader = Reader::new(root);
        if let Some(start) = enter(&vec![], dir.unwrap_or(".")) {
            reader.text(&start, step, None);
        }
        reader.commands
    };
    let key = (dir.unwrap_or(".").to_string(), step.to_string());
    known(root, |k| &mut k.commands, key, find)
}

/// Whether a package of the workspace has this script.
pub(crate) fn a_package_has(root: &Path, script: &str) -> bool {
    let all = all_packages(root);
    all.iter()
        .any(|p| p.scripts.iter().any(|(s, _)| s == script))
}

/// The folder `to`, seen from `from`. `None` if it isn't inside the repo or not known.
fn enter(from: &Folder, to: &str) -> Option<Folder> {
    if to.starts_with(['/', '-', '~']) || to.contains(['\\', ':', '$']) {
        return None;
    }
    let mut out = from.clone();
    for part in to.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            part => out.push(part.to_string()),
        }
    }
    Some(out)
}

fn path_in(folder: &Folder, file: &str) -> String {
    match folder.is_empty() {
        true => file.to_string(),
        false => format!("{}/{file}", folder.join("/")),
    }
}

/// The script whose commands are read.
#[derive(Clone, Copy)]
struct Inside<'a> {
    name: &'a str,
    /// The package manager that starts it.
    manager: &'a str,
}

/// What one discovery has read and judged. The workflows of a big workspace have hundreds of steps,
/// and each `turbo run test` reads the scripts of hundreds of packages.
#[derive(Default)]
struct Known {
    root: PathBuf,
    packages: HashMap<(), Rc<Vec<Package>>>,
    scripts: HashMap<Folder, Option<Rc<Scripts>>>,
    /// Why a command stays in hosted CI, by whether a script runs it, and its words.
    reasons: HashMap<(bool, String), Option<Why>>,
    /// The answers of `held_back` and `commands_of`, by folder and step.
    held: HashMap<(String, String), Option<NotHere>>,
    commands: HashMap<(String, String), Vec<String>>,
}

thread_local! {
    static KNOWN: RefCell<Known> = RefCell::default();
}

/// Has to be called before files that may have changed are read again.
pub(crate) fn forget() {
    KNOWN.take();
}

/// The answer that `of` keeps for `key`, or the one that `find` gives now. `find` may ask for others.
fn known<K: Eq + Hash, V: Clone>(
    root: &Path,
    of: fn(&mut Known) -> &mut HashMap<K, V>,
    key: K,
    find: impl FnOnce() -> V,
) -> V {
    let there = KNOWN.with_borrow_mut(|known| {
        if known.root != root {
            *known = Known {
                root: root.to_path_buf(),
                ..Known::default()
            };
        }
        of(known).get(&key).cloned()
    });
    there.unwrap_or_else(|| {
        let value = find();
        KNOWN.with_borrow_mut(|known| of(known).insert(key, value.clone()));
        value
    })
}

fn all_packages(root: &Path) -> Rc<Vec<Package>> {
    known(root, |k| &mut k.packages, (), || Rc::new(packages(root)))
}

type Scripts = Vec<(String, String)>;

type Found = Option<(NotHere, Folder)>;

struct Package {
    folder: Folder,
    name: String,
    scripts: Vec<(String, String)>,
}

struct Reader<'r> {
    root: &'r Path,
    seen: HashSet<String>,
    packages: Option<Rc<Vec<Package>>>,
    /// Those that were read.
    commands: Vec<String>,
}

impl<'r> Reader<'r> {
    fn new(root: &'r Path) -> Reader<'r> {
        Reader {
            root,
            seen: HashSet::new(),
            packages: None,
            commands: vec![],
        }
    }

    /// Every command of a step or script.
    fn text(&mut self, start: &Folder, text: &str, inside: Option<Inside>) -> Found {
        let mut now = Some(start.clone());
        let mut outer = vec![];
        for command in shell::commands(text)? {
            // A `cd` in a subshell ends with it.
            match command.scope {
                1 => outer.push(now.clone()),
                -1 => now = outer.pop().unwrap_or(now),
                _ => {}
            }
            let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
            let words = verdict::without_keywords(&words);
            if let ["cd" | "pushd", to] = words {
                now = now.and_then(|n| enter(&n, to));
                continue;
            }
            let folder = now.clone();
            if let Some(found) = self.command(folder.as_ref(), words, inside) {
                return Some(found);
            }
        }
        None
    }

    fn command(
        &mut self,
        folder: Option<&Folder>,
        words: &[&str],
        inside: Option<Inside>,
    ) -> Found {
        let nowhere = vec![];
        self.commands.push(words.join(" "));
        // The words of the step itself are judged in `verdict`.
        let judge = || {
            let harm = inside.and_then(|_| verdict::script_harm(words));
            harm.or_else(|| needs::of(words))
        };
        // Words can hold spaces, so they are not joined with one.
        let key = (inside.is_some(), words.join("\0"));
        let reason = known(self.root, |k| &mut k.reasons, key, judge);
        let line = || match inside {
            Some(inside) => format!("{}: {}", inside.name, words.join(" ")),
            None => words.join(" "),
        };
        if let Some(why) = reason {
            let form = (why == Why::Rewrites)
                .then(|| verdict::checking_form(verdict::started(words)))
                .flatten();
            let manager = inside.map_or("npm", |i| i.manager);
            return Some((
                NotHere {
                    why,
                    line: line(),
                    check: form.map(|f| startable(manager, &f)),
                    is_check: true,
                },
                folder.cloned().unwrap_or(nowhere),
            ));
        }
        let folder = folder?;
        if let Some(why) = self.hooks(words) {
            return Some((why, folder.clone()));
        }
        if let Some(file) = self.database_of(folder, words) {
            let why = NotHere {
                why: Why::Services,
                line: format!("{} ({file})", line()),
                check: None,
                is_check: true,
            };
            return Some((why, folder.clone()));
        }
        if let Some(call) = script_call(words) {
            let folder = match call.folder {
                Some(to) => enter(folder, to)?,
                None => folder.clone(),
            };
            return match &call.pick {
                Some(pick) => self.in_packages(&[call.script], pick, call.manager),
                None => self.script(&folder, call.script, call.manager),
            };
        }
        let [program, args @ ..] = verdict::started(words) else {
            return None;
        };
        let names: Vec<&str> = args
            .iter()
            .copied()
            .filter(|a| !a.starts_with('-'))
            .collect();
        match tool_name(program) {
            "turbo" | "nx" | "lerna" | "moon" => {
                let tasks = tasks_of(args);
                let tasks: Vec<&str> = tasks.iter().map(String::as_str).collect();
                self.in_packages(&tasks, &pick_of(args), "npm")
            }
            "run-s" | "run-p" | "npm-run-all" | "npm-run-all2" => {
                let manager = inside.map_or("npm", |i| i.manager);
                names
                    .iter()
                    .find_map(|name| self.some(folder, name, manager))
            }
            // Each argument is a command: `concurrently "npm:lint" "tsc --noEmit"`.
            "concurrently" => names
                .iter()
                .find_map(|name| match name.strip_prefix("npm:") {
                    Some(name) => self.some(folder, name, "npm"),
                    None if name.contains(' ') => self.text(folder, name, inside),
                    None => None,
                }),
            "make" | "gmake" => {
                let at = args
                    .iter()
                    .position(|a| *a == "-C")
                    .and_then(|i| args.get(i + 1));
                let folder = at.map_or(Some(folder.clone()), |to| enter(folder, to))?;
                let targets = names.iter().filter(|n| Some(*n) != at && !n.contains('='));
                let targets: Vec<&str> = targets.copied().collect();
                self.recipes(&folder, "make", &targets)
            }
            tool @ ("just" | "task" | "mise") => {
                let skip = usize::from(tool == "mise" && names.first() == Some(&"run"));
                self.recipes(folder, tool, &names[skip..])
            }
            "composer" => {
                let run = ["run", "run-script"].contains(names.first()?);
                self.recipes(folder, "composer", names.get(usize::from(run)..)?.get(..1)?)
            }
            "bash" | "sh" => self.file(folder, args.iter().find(|a| !a.starts_with('-'))?),
            _ if program.contains('/') => self.file(folder, program),
            _ => None,
        }
    }

    /// `lint:*` is each script that starts so.
    fn some(&mut self, folder: &Folder, pattern: &str, manager: &str) -> Found {
        let names = match pattern.split_once('*') {
            None => vec![pattern.to_string()],
            Some((start, _)) => {
                let scripts = self.scripts(folder)?;
                let names = scripts.iter().map(|(name, _)| name);
                names.filter(|n| n.starts_with(start)).cloned().collect()
            }
        };
        names
            .iter()
            .find_map(|name| self.script(folder, name, manager))
    }

    fn scripts(&self, folder: &Folder) -> Option<Rc<Scripts>> {
        // A file that can't be read says nothing, so the name has to do.
        let find = || {
            let file = path_in(folder, "package.json");
            let text = read_optional(self.root, &file).ok()??;
            let scripts = crate::scripts::package_scripts(&text, &file).ok()?;
            Some(Rc::new(scripts))
        };
        known(self.root, |k| &mut k.scripts, folder.clone(), find)
    }

    /// Whether this is read for the first time.
    fn enters(&mut self, folder: &Folder, tool: &str, name: &str) -> bool {
        self.seen.len() < MOST_SCRIPTS
            && self
                .seen
                .insert(format!("{}:{tool}:{name}", folder.join("/")))
    }

    /// Reads a script with its `pre` and `post` scripts, and the scripts that these run.
    fn script(&mut self, folder: &Folder, name: &str, manager: &str) -> Found {
        if !self.enters(folder, "package", name) {
            return None;
        }
        let Some(scripts) = self.scripts(folder) else {
            return self.named(folder, name);
        };
        let of = |name: &str| {
            scripts
                .iter()
                .find(|(s, _)| s == name)
                .map(|(_, text)| text)
        };
        if of(name).is_none() {
            return self.named(folder, name);
        }
        for name in [
            format!("pre{name}"),
            name.to_string(),
            format!("post{name}"),
        ] {
            let Some(text) = of(&name) else { continue };
            let inside = Inside {
                name: &name,
                manager,
            };
            if let Some(found) = self.text(folder, text, Some(inside)) {
                return Some(found);
            }
        }
        self.named(folder, name)
    }

    /// `test:e2e` may start a program of its own that no list knows.
    fn named(&self, folder: &Folder, name: &str) -> Found {
        needs::names_the_app(name).then(|| {
            let why = NotHere {
                why: Why::EndToEnd,
                line: name.to_string(),
                check: None,
                is_check: true,
            };
            (why, folder.clone())
        })
    }

    /// The scripts that `turbo run test` or `pnpm -r test` starts.
    fn in_packages(&mut self, names: &[&str], pick: &[String], manager: &str) -> Found {
        if self.packages.is_none() {
            self.packages = Some(all_packages(self.root));
        }
        let all = self.packages.as_ref().map_or(&[][..], |all| &all[..]);
        let picked = |p: &&Package| pick.iter().any(|pick| p.is(pick));
        let mut chosen: Vec<&Package> = all.iter().filter(picked).collect();
        if chosen.is_empty() {
            chosen = all.iter().collect();
        }
        let mut calls: Vec<(Folder, &str)> = vec![];
        for package in chosen {
            let has = |name: &str| package.scripts.iter().any(|(s, _)| s == name);
            let names = names.iter().copied().filter(|name| has(name));
            calls.extend(names.map(|name| (package.folder.clone(), name)));
        }
        let found = calls
            .iter()
            .find_map(|(folder, name)| self.script(folder, name, manager));
        found.or_else(|| names.iter().find_map(|name| self.named(&vec![], name)))
    }

    /// The recipes of a Makefile and the like, with those that they need.
    fn recipes(&mut self, folder: &Folder, tool: &str, names: &[&str]) -> Found {
        for name in names {
            if !self.enters(folder, tool, name) {
                continue;
            }
            let Some(recipe) = recipe(self.root, folder, tool, name) else {
                continue;
            };
            let needs: Vec<&str> = recipe.needs.iter().map(String::as_str).collect();
            if let Some(found) = self.recipes(folder, tool, &needs) {
                return Some(found);
            }
            let inside = Inside {
                name,
                manager: "npm",
            };
            for line in &recipe.lines {
                if let Some(found) = self.text(folder, line, Some(inside)) {
                    return Some(found);
                }
            }
        }
        None
    }

    /// A script file of the repo, such as `bin/setup`.
    fn file(&mut self, folder: &Folder, path: &str) -> Found {
        let at = enter(folder, path)?;
        let file = at.join("/");
        if !is_file(self.root, &file) || !self.enters(&at, "file", "") {
            return None;
        }
        let text = read_optional(self.root, &file).ok()??;
        let first = text.lines().next().unwrap_or("");
        let inside = Some(Inside {
            name: path,
            manager: "npm",
        });
        if !first.starts_with("#!") || first.contains("sh") {
            if shell::commands(&text).is_some() {
                return self.text(folder, &text, inside);
            }
            // Such as a function. Each line may be a command.
            let mut lines = text.lines().map(str::trim).filter(|l| !l.starts_with('#'));
            return lines.find_map(|line| self.text(folder, line, inside));
        }
        // Another language starts its commands from texts: `system! "bin/rails db:prepare"`.
        let mut texts = text.lines().flat_map(|l| l.split('"').skip(1).step_by(2));
        texts.find_map(|line| self.text(folder, line, inside))
    }

    /// Hooks that repair what they find. `pre-commit` has no way to only look.
    fn hooks(&self, words: &[&str]) -> Option<NotHere> {
        const REPAIR: &str = "\
            black isort ruff-format prettier end-of-file-fixer trailing-whitespace pretty-format-json \
            mixed-line-ending double-quote-string-fixer fix-byte-order-marker gofmt go-fmt \
            terraform_fmt nixfmt shfmt clang-format autoflake pyupgrade add-trailing-comma \
            requirements-txt-fixer file-contents-sorter rustfmt cargo-fmt fmt taplo-format";
        if !words
            .windows(2)
            .any(|w| tool_name(w[0]) == "pre-commit" && w[1] == "run")
        {
            return None;
        }
        let file = ".pre-commit-config.yaml";
        let text = read_optional(self.root, file).ok()??;
        let doc: Value = serde_norway::from_str(&text).ok()?;
        let repos = doc.get("repos")?.as_sequence()?.iter();
        let hooks = repos
            .filter_map(|r| r.get("hooks")?.as_sequence())
            .flatten();
        let mut hooks = hooks.filter_map(|hook| {
            let id = hook.get("id")?.as_str()?;
            let args = hook.get("args").and_then(Value::as_sequence);
            let args = args.into_iter().flatten().filter_map(Value::as_str);
            let args: Vec<&str> = args.collect();
            let looks = args.iter().any(|a| ["--check", "--diff"].contains(a));
            let fixes = args
                .iter()
                .any(|a| a.starts_with("--fix") || *a == "--write" || *a == "-w");
            ((verdict::listed(REPAIR, id) && !looks) || fixes).then(|| id.to_string())
        });
        hooks.next().map(|id| NotHere {
            why: Why::Rewrites,
            line: format!("{file}: {id}"),
            check: None,
            is_check: true,
        })
    }

    /// The file that says that the tests of a web app use a database on a server.
    fn database_of(&self, folder: &Folder, words: &[&str]) -> Option<String> {
        let read = |file: &str| {
            let file = path_in(folder, file);
            let text = read_optional(self.root, &file).ok()??;
            Some((file, text))
        };
        let tests = |name: &str| words.iter().any(|w| tool_name(w) == name);
        let says = |list: &[&str]| words.iter().any(|w| list.contains(w));
        if tests("rspec") || ((tests("rails") || tests("rake")) && says(&["test", "spec"])) {
            let (file, text) = read("config/database.yml")?;
            return (!text.contains("sqlite")).then_some(file);
        }
        let laravel = tests("phpunit") || tests("pest") || (tests("artisan") && says(&["test"]));
        if laravel && is_file(self.root, &path_in(folder, "artisan")) {
            let set = ["phpunit.xml", "phpunit.xml.dist", ".env.testing"];
            let memory = set.iter().filter_map(|f| read(f)).any(|(_, text)| {
                let lines = text.lines().map(str::trim);
                let mut set = lines.filter(|l| !l.starts_with("<!--") && !l.starts_with('#'));
                set.any(|l| l.contains("DB_") && (l.contains("sqlite") || l.contains(":memory:")))
            });
            return (!memory).then(|| path_in(folder, "phpunit.xml"));
        }
        if tests("mix") && says(&["test"]) {
            let (file, text) = read("mix.exs")?;
            return text.contains(":ecto_sql").then_some(file);
        }
        None
    }
}

impl Package {
    /// `web`, `@acme/web`, `./apps/web`, `@acme/*`, `web...`
    fn is(&self, pick: &str) -> bool {
        let pick = pick.trim_start_matches("./").trim_matches('.');
        let folder = self.folder.join("/");
        let matches = |text: &str| match pick.split_once('*') {
            Some((start, end)) => text.starts_with(start) && text.ends_with(end.trim_matches('*')),
            None => text == pick,
        };
        matches(&self.name) || matches(&folder) || self.name.rsplit('/').next() == Some(pick)
    }
}

/// The packages of the workspace at the root.
fn packages(root: &Path) -> Vec<Package> {
    let read = |file: &str| read_optional(root, file).ok().flatten();
    let list = |value: Option<&Value>| -> Vec<String> {
        let items = value.and_then(Value::as_sequence).into_iter().flatten();
        items
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    };
    let yaml = |file: &str| read(file).and_then(|t| serde_norway::from_str::<Value>(&t).ok());
    let mut globs = vec![];
    for (file, key) in [
        ("package.json", "workspaces"),
        ("pnpm-workspace.yaml", "packages"),
        ("lerna.json", "packages"),
    ] {
        let value = yaml(file);
        let value = value.as_ref().and_then(|v| v.get(key));
        globs.extend(list(value));
        globs.extend(list(value.and_then(|v| v.get("packages"))));
    }
    let mut folders: Vec<Folder> = vec![];
    for glob in globs.iter().filter(|g| !g.starts_with('!')) {
        let Some(glob) = enter(&vec![], glob) else {
            continue;
        };
        matching(root, &vec![], &glob, &mut folders);
    }
    folders.sort();
    folders.dedup();
    let package = |folder: Folder| {
        let file = path_in(&folder, "package.json");
        let text = read(&file)?;
        let scripts = crate::scripts::package_scripts(&text, &file).ok()?;
        let name = serde_json::from_str::<serde_json::Value>(&text).ok()?;
        let name = name.get("name").and_then(|n| n.as_str()).unwrap_or("");
        Some(Package {
            name: name.to_string(),
            folder,
            scripts,
        })
    };
    folders.into_iter().filter_map(package).collect()
}

/// The folders below `at` that `glob` names. `**` goes three folders deep.
fn matching(root: &Path, at: &Folder, glob: &[String], out: &mut Vec<Folder>) {
    if out.len() >= MOST_PACKAGES {
        return;
    }
    let Some((first, rest)) = glob.split_first() else {
        out.push(at.clone());
        return;
    };
    if !first.contains('*') {
        let mut at = at.clone();
        at.push(first.clone());
        return matching(root, &at, rest, out);
    }
    let deep = first == "**";
    if deep {
        matching(root, at, rest, out);
        if at.len() > 3 {
            return;
        }
    }
    for name in subfolders(root, at) {
        let fits = first.split_once('*').is_some_and(|(start, end)| {
            deep || (name.starts_with(start) && name.ends_with(end.trim_matches('*')))
        });
        if fits {
            let mut at = at.clone();
            at.push(name);
            matching(root, &at, if deep { glob } else { rest }, out);
        }
    }
}

/// Folders with source, in the order of their names.
pub(crate) fn subfolders(root: &Path, at: &[String]) -> Vec<String> {
    const OTHERS: [&str; 6] = ["node_modules", "vendor", "target", "dist", "build", "venv"];
    let Ok(entries) = std::fs::read_dir(root.join(at.join("/"))) else {
        return vec![];
    };
    let folders = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok());
    let mut names: Vec<String> = folders
        .filter(|n| !n.starts_with('.') && !OTHERS.contains(&n.as_str()))
        .collect();
    names.sort();
    names
}

struct Recipe {
    needs: Vec<String>,
    lines: Vec<String>,
}

fn recipe(root: &Path, folder: &Folder, tool: &str, name: &str) -> Option<Recipe> {
    let read = |files: &[&str]| {
        let mut texts = files.iter();
        texts.find_map(|f| read_optional(root, &path_in(folder, f)).ok().flatten())
    };
    let texts = |value: Option<&Value>| -> Vec<Value> {
        match value {
            Some(Value::Sequence(items)) => items.clone(),
            Some(value) => vec![value.clone()],
            None => vec![],
        }
    };
    let strings = |value: Option<&Value>| -> Vec<String> {
        let items = texts(value).into_iter();
        items
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    };
    match tool {
        "make" => made(
            &read(&["GNUmakefile", "makefile", "Makefile"])?,
            name,
            false,
        ),
        "just" => made(&read(&["justfile", "Justfile", ".justfile"])?, name, true),
        "task" => {
            let text = read(&["Taskfile.yml", "Taskfile.yaml", "taskfile.yml"])?;
            let doc: Value = serde_norway::from_str(&text).ok()?;
            let task = doc.get("tasks")?.get(name)?;
            let of = |key: &str, items: &[Value]| -> Vec<String> {
                let texts = items.iter().filter_map(|v| match key {
                    "cmd" if v.is_string() => v.as_str(),
                    _ => v.get(key)?.as_str(),
                });
                texts.map(str::to_string).collect()
            };
            let mut items = match task {
                Value::Mapping(_) => texts(task.get("cmds")),
                other => texts(Some(other)),
            };
            items.extend(texts(task.get("cmd")));
            let deps = texts(task.get("deps"));
            let mut needs = strings(task.get("deps"));
            needs.extend(of("task", &deps));
            needs.extend(of("task", &items));
            Some(Recipe {
                needs,
                lines: of("cmd", &items),
            })
        }
        "composer" => {
            let doc: Value = serde_norway::from_str(&read(&["composer.json"])?).ok()?;
            let all = strings(doc.get("scripts")?.get(name));
            let (needs, lines): (Vec<_>, Vec<_>) = all.into_iter().partition(|l| {
                l.starts_with('@') && !l.starts_with("@php") && !l.starts_with("@composer")
            });
            let bare = |l: String| l.trim_start_matches('@').to_string();
            Some(Recipe {
                needs: needs.into_iter().map(bare).collect(),
                lines: lines.into_iter().map(bare).collect(),
            })
        }
        _ => {
            let text = read(&["mise.toml", ".mise.toml"])?;
            let head = format!("[tasks.{name}]");
            let mut lines = text
                .lines()
                .map(str::trim)
                .skip_while(|l| *l != head)
                .skip(1);
            let own: Vec<&str> = lines.by_ref().take_while(|l| !l.starts_with('[')).collect();
            let quoted = |key: &str| -> Vec<String> {
                let mut own = own.iter().filter(|l| l.starts_with(key));
                let line = own.next().copied().unwrap_or("");
                line.split('"')
                    .skip(1)
                    .step_by(2)
                    .map(str::to_string)
                    .collect()
            };
            Some(Recipe {
                needs: quoted("depends"),
                lines: quoted("run"),
            })
        }
    }
}

/// The recipe `name` of a Makefile or justfile.
fn made(text: &str, name: &str, just: bool) -> Option<Recipe> {
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut found: Option<Recipe> = None;
    let mut inside = false;
    for line in joined.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some(recipe) = found.as_mut().filter(|_| inside) {
                let line = line.trim().trim_start_matches(['@', '-', '+']);
                recipe.lines.push(resolved(line, &joined, just));
            }
            continue;
        }
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        inside = false;
        let Some((head, needs)) = line.split_once(':') else {
            continue;
        };
        let head = head.trim_start_matches('@');
        let mut names = head.split_whitespace();
        let named = match just {
            true => names.next() == Some(name),
            false => names.any(|n| n == name),
        };
        if !named || needs.starts_with('=') || needs.starts_with(":=") {
            continue;
        }
        inside = true;
        let needs = needs.split(['#', ';']).next().unwrap_or("");
        let recipe = found.get_or_insert(Recipe {
            needs: vec![],
            lines: vec![],
        });
        let words = needs.split_whitespace().filter(|w| *w != "|" && *w != "&&");
        recipe
            .needs
            .extend(words.map(|w| w.trim_matches(['(', ')', ':']).to_string()));
    }
    found
}

/// A line of a recipe with the plain values of its variables: `$(COMPOSE) up` can start a database.
fn resolved(line: &str, file: &str, just: bool) -> String {
    let (open, close) = if just { ("{{", "}}") } else { ("$(", ")") };
    let line = if just {
        line.to_string()
    } else {
        line.replace("${", "$(").replace('}', ")")
    };
    let mut out = String::new();
    let mut rest = line.as_str();
    while let Some((before, after)) = rest.split_once(open)
        && let Some((name, behind)) = after.split_once(close)
    {
        out.push_str(before);
        let name = name.trim();
        let value = file.lines().find_map(|l| {
            let (key, value) = l.split_once('=')?;
            let key = key.trim_end_matches([':', '?', '+', ' ', '\t']);
            (key.trim_start_matches("export ").trim() == name && !l.starts_with([' ', '\t']))
                .then(|| value.trim().trim_matches(['"', '\'']))
        });
        let value = value.filter(|v| !v.contains(open));
        // The program itself: `$(MAKE) lint`, `$(GO) test`. Any other is only not known.
        let known = || name.to_ascii_lowercase();
        out.push_str(&value.map_or_else(known, str::to_string));
        rest = behind;
    }
    (out + rest).replace("$$", "$")
}

struct Call<'a> {
    manager: &'a str,
    script: &'a str,
    folder: Option<&'a str>,
    /// The packages of the workspace that are meant. Empty for all of them.
    pick: Option<Vec<String>>,
}

/// `npm test`, `pnpm --dir web run lint`, `yarn lint`, also behind `npx c8` or `timeout 60`.
fn script_call<'a>(words: &[&'a str]) -> Option<Call<'a>> {
    const ALL: &[&str] = &["-r", "--recursive", "--workspaces", "-ws"];
    const SOME: &[&str] = &["--filter", "-F", "--workspace", "-w"];
    const FOLDER: &[&str] = &["--prefix", "-C", "--dir", "--cwd"];
    let managers = ["npm", "pnpm", "yarn", "bun"];
    let at = words
        .iter()
        .position(|w| managers.contains(&tool_name(w)))?;
    let manager = tool_name(words[at]);
    let mut folder = None;
    let mut run = false;
    let mut pick: Option<Vec<String>> = None;
    let mut args = words[at + 1..].iter().copied();
    while let Some(arg) = args.next() {
        let (option, value) = match arg.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (arg, None),
        };
        if ALL.contains(&option) {
            pick.get_or_insert_default();
        // `yarn -w` and `pnpm -w` mean the root.
        } else if SOME.contains(&option) && !(option == "-w" && manager != "npm") {
            let name = value.or_else(|| args.next())?;
            pick.get_or_insert_default().push(name.to_string());
        } else if FOLDER.contains(&option) {
            folder = value.or_else(|| args.next());
        } else if arg.starts_with('-') {
        } else if !run && ["run", "run-script"].contains(&arg) {
            run = true;
        } else if !run && manager == "yarn" && arg == "workspace" {
            pick.get_or_insert_default().push(args.next()?.to_string());
        } else if !run && manager == "yarn" && arg == "workspaces" {
            pick.get_or_insert_default();
        } else if pick.is_some() && !run && arg == "foreach" {
        } else {
            let script = match arg {
                _ if run => arg,
                // `bun test` is a test runner of its own.
                "test" | "t" if manager != "bun" => "test",
                // Without `run`, npm has no scripts of other names.
                _ if manager == "npm" => return None,
                "test" | "install" | "add" | "remove" | "exec" | "dlx" | "x" | "audit"
                | "publish" | "pack" | "version" | "build"
                    if manager == "bun" || arg != "build" =>
                {
                    return None;
                }
                _ => arg,
            };
            return Some(Call {
                manager,
                script,
                folder,
                pick,
            });
        }
    }
    None
}

/// The tasks of `turbo run lint test`, `nx run-many -t test`, `nx test web` and `lerna run test`.
fn tasks_of(args: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut args = args.iter().copied().peekable();
    while let Some(arg) = args.next() {
        let (option, value) = match arg.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (arg, None),
        };
        match option {
            "--" => break,
            "-t" | "--target" | "--targets" => {
                let given = value.or_else(|| args.next()).unwrap_or("");
                out.extend(given.split(',').map(str::to_string));
            }
            "--filter" | "-F" | "--scope" | "--projects" | "-p" if value.is_none() => {
                args.next();
            }
            _ if arg.starts_with('-') => {}
            "run" | "run-many" | "affected" => {}
            // `nx run web:test`
            _ => {
                let task = arg.split_once(':').filter(|(_, t)| !t.is_empty());
                out.push(arg.to_string());
                out.extend(task.map(|(_, task)| task.to_string()));
            }
        }
    }
    out
}

/// The packages that `--filter` names.
fn pick_of(args: &[&str]) -> Vec<String> {
    let mut out = vec![];
    for (i, arg) in args.iter().enumerate() {
        let (option, value) = arg.split_once('=').unwrap_or((arg, ""));
        if ["--filter", "-F", "--scope", "--projects", "-p"].contains(&option) {
            let value = match value {
                "" => args.get(i + 1).copied().unwrap_or(""),
                value => value,
            };
            out.extend(value.split(',').map(str::to_string));
        }
    }
    out
}

/// In a script `eslint` is found in `node_modules`. Elsewhere it needs `npx` in front.
fn startable(manager: &str, command: &str) -> String {
    const PACKAGES: [&str; 11] = [
        "prettier",
        "eslint",
        "biome",
        "oxlint",
        "stylelint",
        "xo",
        "standard",
        "jest",
        "vitest",
        "playwright",
        "markdownlint-cli2",
    ];
    let first = command.split(' ').next().unwrap_or("");
    if !PACKAGES.contains(&first) {
        return command.to_string();
    }
    let start = match manager {
        "yarn" => "yarn",
        "pnpm" => "pnpm exec",
        "bun" => "bunx",
        _ => "npx",
    };
    format!("{start} {command}")
}
