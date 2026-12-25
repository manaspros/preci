//! What the scripts of a repo do: those in a `package.json`, also in the packages of a workspace, the
//! recipes of `make`, `just`, `task`, `mise` and `composer`, hooks, and files such as `bin/ci`.
//!
//! `npm run lint` is a check by its name. In many projects it is `eslint . --fix`, and that changes
//! the user's files. So every script is read, through every level, and each of its commands has to
//! follow the same rule as a step of a workflow ([`verdict::command`]). The answer is one of three:
//!
//! * Safe: preci knows every command, and each one is a check or does no harm. [`Read::held`] is `None`.
//! * Harmful ([`Why::does_harm`]): one of them publishes, installs, deletes data and the like.
//! * Unknown: everything else. A script that isn't there, a text or a file that preci can't read, a
//!   program or an option that no list has.
//!
//! All of a script is read, and the heaviest reason counts.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_norway::Value;

use crate::recipes::{self, Recipes};
use crate::shell::{self, Command};
use crate::verdict::{self, Inner, innermost, launched, program_name, tool_name};
use crate::{NotHere, Why, is_file, needs, read_optional, text_of};

/// Scripts of one step that are read. More than this is nothing to decide by reading.
const MOST_SCRIPTS: usize = 2000;
/// Folders of a workspace that are looked at.
const MOST_PACKAGES: usize = 1000;
/// Folders that are opened to find these.
const MOST_FOLDERS: usize = 5000;
/// Commands of one step that are looked at, with those of its scripts.
const MOST_COMMANDS: usize = 5000;
/// How deep scripts start each other.
const MOST_DEEP: usize = 40;
/// Scripts whose text is kept to show it.
const MOST_SHOWN: usize = 30;

type Folder = Vec<String>;

/// What is known about a step after reading it and all scripts that it runs.
#[derive(Default)]
pub(crate) struct Read {
    /// Why it doesn't run here unasked.
    pub held: Option<NotHere>,
    /// The scripts that it runs, each as `name: text`.
    pub script: Vec<String>,
    /// Every command that it runs, also in the scripts that it starts.
    pub commands: Vec<String>,
    /// All of them only read the source, as linters and type checks do.
    only_reads: bool,
}

/// Reads a step. `dir` is the folder that it starts in.
pub(crate) fn read(root: &Path, dir: Option<&str>, step: &str) -> Rc<Read> {
    let find = || {
        let mut reader = Reader::new(root);
        let start = enter(&vec![], dir.unwrap_or("."));
        match &start {
            Some(start) => reader.text(start, step, None),
            None => reader.unknown(dir.unwrap_or(".")),
        }
        let held = reader.worst.map(|(mut reason, folder)| {
            // The command would run in another folder than the step.
            reason.check = reason.check.filter(|_| Some(&folder) == start.as_ref());
            reason.script.clone_from(&reader.script);
            reason
        });
        Rc::new(Read {
            only_reads: held.is_none() && reader.reads && !reader.others,
            held,
            script: reader.script,
            commands: reader.commands,
        })
    };
    let key = (dir.unwrap_or(".").to_string(), step.to_string());
    known(root, |k| &mut k.read, key, find)
}

/// The reason why a step, or a script that it runs, has to stay in hosted CI or be picked by a
/// person.
pub(crate) fn held_back(root: &Path, dir: Option<&str>, step: &str) -> Option<NotHere> {
    read(root, dir, step).held.clone()
}

/// Whether a step only reads the source, by all commands of the scripts that it runs.
pub(crate) fn only_reads(root: &Path, dir: Option<&str>, step: &str) -> bool {
    read(root, dir, step).only_reads
}

/// Whether a package of the workspace has this script.
pub(crate) fn a_package_has(root: &Path, script: &str) -> bool {
    let all = all_packages(root);
    let mut all = all.list.iter();
    all.any(|p| p.scripts.iter().any(|(s, _)| s == script))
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

/// The reason for a command: by its folder, its words and what it writes.
type Judged = HashMap<(usize, String), Option<Why>>;

/// What one discovery has read and judged. The workflows of a big workspace have hundreds of steps,
/// and each `turbo run test` reads the scripts of hundreds of packages.
#[derive(Default)]
struct Known {
    root: PathBuf,
    packages: HashMap<(), Rc<Packages>>,
    scripts: HashMap<Folder, Option<Rc<Scripts>>>,
    recipes: HashMap<(Folder, String), Option<Rc<Recipes>>>,
    reasons: Judged,
    /// The answers of [`read`], by folder and step.
    read: HashMap<(String, String), Rc<Read>>,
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

fn all_packages(root: &Path) -> Rc<Packages> {
    known(root, |k| &mut k.packages, (), || Rc::new(packages(root)))
}

type Scripts = Vec<(String, String)>;

struct Package {
    folder: Folder,
    name: String,
    scripts: Vec<(String, String)>,
}

struct Packages {
    list: Vec<Package>,
    /// The part of the workspace that couldn't be read.
    unknown: Option<String>,
}

struct Reader<'r> {
    root: &'r Path,
    seen: HashSet<String>,
    /// The scripts that led to the one that is read.
    deep: usize,
    worst: Option<(NotHere, Folder)>,
    script: Vec<String>,
    commands: Vec<String>,
    /// Whether a command reads the source, and whether one does something else.
    reads: bool,
    others: bool,
}

impl<'r> Reader<'r> {
    fn new(root: &'r Path) -> Reader<'r> {
        Reader {
            root,
            seen: HashSet::new(),
            deep: 0,
            worst: None,
            script: vec![],
            commands: vec![],
            reads: false,
            others: false,
        }
    }

    /// Keeps the heaviest reason, and of equal ones the first.
    fn hold(&mut self, reason: NotHere, folder: &Folder) {
        let worse = |(old, _): &(NotHere, Folder)| reason.why.weight() > old.why.weight();
        if self.worst.as_ref().is_none_or(worse) {
            self.worst = Some((reason, folder.clone()));
        }
    }

    fn held(&mut self, why: Why, line: impl Into<String>) {
        let reason = NotHere {
            is_check: true,
            ..NotHere::new(why, one_line(&line.into()))
        };
        self.hold(reason, &vec![]);
    }

    fn unknown(&mut self, part: impl Into<String>) {
        self.held(Why::Unclear, part);
    }

    /// Every command of a step or script.
    fn text(&mut self, start: &Folder, text: &str, inside: Option<Inside>) {
        if self.deep > MOST_DEEP || self.commands.len() > MOST_COMMANDS {
            return self.unknown(text);
        }
        let named = |line: &str| match inside {
            Some(inside) => format!("{}: {line}", inside.name),
            None => line.to_string(),
        };
        let Some(commands) = shell::commands(text) else {
            self.unknown(named(one_line(text).as_str()));
            // A part of it can still say that it does harm.
            let lines: Vec<&str> = text.lines().filter(|l| !is_comment(l)).collect();
            for piece in verdict::pieces(&lines.join("\n")).take(MOST_COMMANDS) {
                let words: Vec<String> = piece.split_whitespace().map(str::to_string).collect();
                let command = Command {
                    words,
                    ..Command::default()
                };
                if let Some(why) = self
                    .reason(start, &command, false)
                    .filter(|w| w.does_harm())
                {
                    self.held(why, named(piece));
                }
            }
            return;
        };
        if inside.is_some_and(|i| MANAGERS.contains(&i.manager))
            && let Some(line) = shell::differs_in_cmd(text)
        {
            // npm starts its scripts with `cmd` on Windows.
            self.unknown(named(line.trim()));
        }
        if let Some(reason) = verdict::production(text, &Default::default()) {
            self.held(reason.why, named(&reason.line));
        }
        let compares = commands
            .iter()
            .any(|c| c.words.starts_with(&["git".into(), "diff".into()]));
        let mut now = Some(start.clone());
        let mut outer = vec![];
        for command in &commands {
            // A `cd` in a subshell ends with it.
            match command.scope {
                1 => outer.push(now.clone()),
                -1 => now = outer.pop().unwrap_or(now),
                _ => {}
            }
            if command.scope != 0 {
                continue;
            }
            let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
            let words = verdict::without_keywords(&words);
            self.judge(
                now.as_ref().unwrap_or(start),
                command,
                words,
                compares,
                inside,
            );
            match (words, now.clone()) {
                (["cd" | "pushd", to], Some(folder)) => now = enter(&folder, to),
                (["popd"], _) => now = None,
                ([], _) => {}
                (words, folder) => {
                    self.commands.push(words.join(" "));
                    let read_it = self.starts(folder.as_ref(), words, inside);
                    if !read_it {
                        match verdict::source_only(words) {
                            Some(true) => self.reads = true,
                            Some(false) => self.others = true,
                            None => {}
                        }
                    }
                }
            }
        }
    }

    /// Why one command doesn't run here, by its own words.
    fn reason(&self, folder: &Folder, command: &Command, compares: bool) -> Option<Why> {
        let find = || {
            let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
            let words = verdict::without_keywords(&words);
            let own = verdict::command(command, folder.len(), compares).err();
            let more = match command.writes.iter().any(|w| needs::own_settings(w)) {
                true => Some(Why::Data),
                false => needs::of(words),
            };
            // How it only looks is known, whatever else isn't.
            let own = own.map(|why| match why {
                Why::Unclear if verdict::checking_form(innermost(words)).is_some() => Why::Rewrites,
                why => why,
            });
            match (own, more) {
                (Some(own), Some(more)) if more.weight() > own.weight() => Some(more),
                (own, more) => own.or(more),
            }
        };
        // Words can hold spaces, so they are not joined with one.
        let key = [command.words.join("\0"), command.writes.join("\0")].join("\0>");
        let key = format!("{compares}{key}");
        known(self.root, |k| &mut k.reasons, (folder.len(), key), find)
    }

    fn judge(
        &mut self,
        folder: &Folder,
        command: &Command,
        words: &[&str],
        compares: bool,
        inside: Option<Inside>,
    ) {
        let mut line = command.words.join(" ");
        for file in &command.writes {
            line.push_str(&format!(" > {file}"));
        }
        let line = match inside {
            Some(inside) => format!("{}: {line}", inside.name),
            None => line,
        };
        if let Some(why) = self.reason(folder, command, compares) {
            let form = (why == Why::Rewrites)
                .then(|| verdict::checking_form(innermost(words)))
                .flatten();
            let manager = inside.map_or("npm", |i| i.manager);
            let reason = NotHere {
                check: form.map(|f| startable(manager, &f)),
                is_check: true,
                ..NotHere::new(why, one_line(&line))
            };
            self.hold(reason, folder);
        }
        if let Some(file) = self.database_of(folder, words) {
            self.held(Why::Services, format!("{line} ({file})"));
        }
    }

    /// Reads the scripts that a command starts. `false` when it is a program and no script.
    fn starts(&mut self, folder: Option<&Folder>, words: &[&str], inside: Option<Inside>) -> bool {
        let mut words = words;
        let mut folder = folder.cloned();
        // `npx @acme/lint` and `docker run acme/lint` name a package and an image, no file.
        let mut fetched = false;
        for _ in 0..MOST_DEEP {
            match self.call(folder.as_ref(), words) {
                Called::Yes => return true,
                Called::No => {}
            }
            let Some((inner, moved)) = launched(words) else {
                break;
            };
            if moved {
                folder = None;
            }
            fetched |= NAMES_NO_FILE.contains(&tool_name(words[0]));
            match inner {
                Inner::Words(rest) => words = verdict::without_keywords(rest),
                Inner::Text(text) => {
                    match &folder {
                        Some(folder) => {
                            self.deep += 1;
                            self.text(folder, text, inside);
                            self.deep -= 1;
                        }
                        None => self.unknown(text),
                    }
                    return true;
                }
            }
        }
        let [program, args @ ..] = words else {
            return false;
        };
        let names: Vec<&str> = args
            .iter()
            .copied()
            .filter(|a| !a.starts_with('-'))
            .collect();
        let name = program_name(program);
        let starts_scripts = [
            "turbo",
            "lerna",
            "nx",
            "moon",
            "run-s",
            "run-p",
            "npm-run-all",
            "npm-run-all2",
            "concurrently",
            "make",
            "gmake",
            "just",
            "task",
            "mise",
            "composer",
            "deno",
            "lefthook",
            "pre-commit",
            "npm",
            "pnpm",
            "yarn",
            "bun",
        ];
        let own_file = tool_name(program).contains('/') && (!fetched || program.starts_with('.'));
        let is_file = own_file || INTERPRETERS.contains(&name);
        let Some(folder) = folder else {
            // It runs in a folder that nobody here knows.
            if starts_scripts.contains(&name) || is_file {
                self.unknown(words.join(" "));
            }
            return false;
        };
        match name {
            "turbo" | "lerna" => {
                let tasks = tasks_of(args);
                let tasks = match (name, text_of(self.root, "turbo.json")) {
                    ("turbo", Some(text)) => match recipes::turbo_needs(&text, &tasks) {
                        Some(tasks) => tasks,
                        None => {
                            self.unknown("turbo.json");
                            tasks
                        }
                    },
                    _ => tasks,
                };
                let tasks: Vec<&str> = tasks.iter().map(String::as_str).collect();
                self.in_packages(&tasks, &pick_of(args), "npm", false);
            }
            // Its targets come from plugins and `project.json`, too, and these aren't read.
            "nx" | "moon" => {
                let tasks = tasks_of(args);
                let tasks: Vec<&str> = tasks.iter().map(String::as_str).collect();
                self.in_packages(&tasks, &pick_of(args), "npm", true);
                self.unknown(words.join(" "));
            }
            "run-s" | "run-p" | "npm-run-all" | "npm-run-all2" => {
                let manager = inside.map_or("npm", |i| i.manager);
                for pattern in verdict::several(name, args).unwrap_or(names) {
                    self.some(&folder, pattern, manager);
                }
            }
            // Each argument is a command: `concurrently "npm:lint" "tsc --noEmit"`.
            "concurrently" => {
                for text in verdict::several(name, args).unwrap_or(names) {
                    let script = MANAGERS.iter().find_map(|manager| {
                        Some((*manager, text.strip_prefix(manager)?.strip_prefix(':')?))
                    });
                    match script {
                        Some((manager, pattern)) => self.some(&folder, pattern, manager),
                        None => self.text(&folder, text, inside),
                    }
                }
            }
            "make" | "gmake" => {
                let at = args.iter().position(|a| *a == "-C");
                let at = at.and_then(|i| args.get(i + 1)).copied();
                if args
                    .iter()
                    .any(|a| a.starts_with("-f") || a.starts_with("--file"))
                {
                    self.unknown(words.join(" "));
                }
                let number = |n: &str| n.chars().all(|c| c.is_ascii_digit());
                let targets = names.iter().filter(|n| !n.contains('=') && **n != "$()");
                let targets = targets.filter(|n| Some(**n) != at && !number(n));
                let targets: Vec<&str> = targets.copied().collect();
                match at.map_or(Some(folder.clone()), |to| enter(&folder, to)) {
                    Some(folder) => self.recipes(&folder, "make", &targets),
                    None => self.unknown(words.join(" ")),
                }
            }
            "just" | "task" => {
                let other = ["-f", "--justfile", "-d", "--dir", "-t", "--taskfile", "-g"];
                if args
                    .iter()
                    .any(|a| other.contains(&a.split('=').next().unwrap_or(a)))
                {
                    self.unknown(words.join(" "));
                }
                self.recipes(&folder, name, &names);
            }
            "mise" => self.recipes(&folder, "mise", names.get(1..).unwrap_or_default()),
            "composer" => match names[..] {
                ["install" | "validate" | "audit" | "check-platform-reqs", ..] => return false,
                ["run" | "run-script", script, ..] | [script, ..] => {
                    self.recipes(&folder, "composer", &[script]);
                }
                [] => return false,
            },
            "deno" => match names[..] {
                ["task", task, ..] => self.recipes(&folder, "deno", &[task]),
                ["run", ..] => self.unknown(words.join(" ")),
                _ => return false,
            },
            "lefthook" => match names[..] {
                ["run", hook, ..] => self.lefthook(hook),
                _ => return false,
            },
            "pre-commit" => {
                self.hooks();
                return false;
            }
            "bash" | "sh" | "zsh" | "dash" | "source" | "." => {
                let options = ["-o", "-eo", "-euo", "-exo", "-euxo"];
                let mut args = args.iter();
                let mut file = None;
                while let Some(arg) = args.next() {
                    if options.contains(arg) {
                        args.next();
                    } else if !arg.starts_with('-') {
                        file = Some(*arg);
                        break;
                    }
                }
                match file {
                    // The environment of a Python project.
                    Some(file) if file.ends_with("/activate") => return false,
                    Some(file) => self.file(&folder, file, true),
                    None => return false,
                }
            }
            _ if INTERPRETERS.contains(&name) => {
                let file = names.first().filter(|f| f.contains(['.', '/']));
                // What follows the file is for the file: `tsx generate.ts --check` runs it.
                let own = args.iter().take_while(|a| Some(*a) != file);
                let runs = !own
                    .clone()
                    .any(|a| ["-m", "--check", "-c", "-l", "--test"].contains(a));
                match file.filter(|_| runs) {
                    Some(file) => self.file(&folder, file, false),
                    None => return false,
                }
            }
            _ if own_file => self.file(&folder, program, false),
            _ => return false,
        }
        true
    }

    /// The script of a `package.json` that these words start, or what an install runs.
    fn call(&mut self, folder: Option<&Folder>, words: &[&str]) -> Called {
        let installs = matches!(
            words,
            ["npm", "ci" | "install" | "i" | "clean-install", ..]
                | ["pnpm" | "bun" | "yarn", "install" | "i", ..]
                | ["yarn"]
        );
        if installs {
            if let Some(folder) = folder
                && !words.contains(&"--ignore-scripts")
            {
                self.installs(folder, words[0]);
            }
            return Called::No;
        }
        let Some(call) = script_call(words) else {
            return Called::No;
        };
        if let Some(pick) = &call.pick {
            self.in_packages(&[call.script], pick, call.manager, call.if_present);
            // `pnpm -r test` runs it at the root, too.
            if pick.is_empty() && call.manager == "pnpm" {
                self.if_there(&vec![], call.script, call.manager);
            }
            return Called::Yes;
        }
        let folder = match (folder, call.folder) {
            (Some(folder), Some(to)) => enter(folder, to),
            (folder, None) => folder.cloned(),
            (None, Some(_)) => None,
        };
        let Some(folder) = folder else {
            if call.bare {
                return Called::No;
            }
            self.unknown(words.join(" "));
            return Called::Yes;
        };
        let there = self
            .near(&folder)
            .is_some_and(|(_, scripts)| scripts.iter().any(|(name, _)| name == call.script));
        // `yarn jest` is the program, unless a script has its name.
        if !there && call.bare {
            return Called::No;
        }
        if there || !call.if_present {
            self.script(&folder, call.script, call.manager);
        }
        Called::Yes
    }

    /// What a package manager runs after an install. It has run here before, when the person
    /// installed the project, so a script that formats files is fine.
    fn installs(&mut self, folder: &Folder, manager: &str) {
        let before = self.worst.take();
        let commands = self.commands.len();
        let (reads, others) = (self.reads, self.others);
        for name in ["preinstall", "install", "postinstall", "prepare"] {
            self.if_there(folder, name, manager);
        }
        self.commands.truncate(commands);
        (self.reads, self.others) = (reads, others);
        let own = std::mem::replace(&mut self.worst, before);
        if let Some((reason, folder)) = own.filter(|(r, _)| r.why != Why::Rewrites) {
            self.hold(reason, &folder);
        }
    }

    fn if_there(&mut self, folder: &Folder, name: &str, manager: &str) {
        let scripts = self.scripts(folder);
        if scripts.is_some_and(|all| all.iter().any(|(script, _)| script == name)) {
            self.script(folder, name, manager);
        }
    }

    /// `lint:*` is each script that starts so. Words after it are its arguments.
    fn some(&mut self, folder: &Folder, pattern: &str, manager: &str) {
        let mut words = pattern.split_whitespace();
        let name = words.next().unwrap_or("");
        let rest: Vec<&str> = words.collect();
        if !rest.is_empty() {
            // The same as `npm run db:reset -- --force`.
            let command = [&["npm", "run", name], &rest[..]].concat();
            let command = Command {
                words: command.iter().map(|w| (*w).to_string()).collect(),
                ..Command::default()
            };
            if let Some(why) = self.reason(folder, &command, false) {
                self.held(why, pattern);
            }
        }
        let Some((start, _)) = name.split_once('*') else {
            return self.script(folder, name, manager);
        };
        let scripts = self.near(folder).map(|(_, scripts)| scripts);
        let names = scripts.iter().flat_map(|s| s.iter().map(|(name, _)| name));
        let names: Vec<String> = names.filter(|n| n.starts_with(start)).cloned().collect();
        if names.is_empty() {
            self.unknown(pattern);
        }
        for name in names {
            self.script(folder, &name, manager);
        }
    }

    fn scripts(&self, folder: &Folder) -> Option<Rc<Scripts>> {
        let find = || {
            let file = path_in(folder, "package.json");
            let text = text_of(self.root, &file)?;
            let scripts = crate::scripts::package_scripts(&text, &file).ok()?;
            Some(Rc::new(scripts))
        };
        known(self.root, |k| &mut k.scripts, folder.clone(), find)
    }

    /// The scripts of the `package.json` in this folder, or in the next one above that has the file.
    fn near(&self, folder: &Folder) -> Option<(Folder, Rc<Scripts>)> {
        let mut folder = folder.clone();
        loop {
            if self.root.join(path_in(&folder, "package.json")).exists() {
                let scripts = self.scripts(&folder)?;
                return Some((folder, scripts));
            }
            folder.pop()?;
        }
    }

    /// Whether this is read for the first time. A circle ends here.
    fn enters(&mut self, folder: &Folder, tool: &str, name: &str) -> bool {
        if self.seen.len() >= MOST_SCRIPTS || self.deep > MOST_DEEP {
            self.unknown(name);
            return false;
        }
        self.seen
            .insert(format!("{}:{tool}:{name}", folder.join("/")))
    }

    fn show(&mut self, name: &str, text: &str) {
        if self.script.len() < MOST_SHOWN {
            let lines: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !is_comment(l))
                .collect();
            let text = crate::without_keys(&lines.join("; "));
            let text: String = text.chars().take(1000).collect();
            self.script.push(format!("{name}: {text}"));
        }
    }

    /// Reads a script with its `pre` and `post` scripts, and the scripts that these run.
    fn script(&mut self, folder: &Folder, name: &str, manager: &str) {
        let Some((folder, scripts)) = self.near(folder) else {
            return self.unknown(format!("{name}: package.json not found"));
        };
        if !self.enters(&folder, "package", name) {
            return;
        }
        let of = |name: &str| {
            let mut all = scripts.iter();
            all.find(|(s, _)| s == name).map(|(_, text)| text)
        };
        if of(name).is_none() {
            self.not_found(name);
        }
        for name in [
            format!("pre{name}"),
            name.to_string(),
            format!("post{name}"),
        ] {
            let Some(text) = of(&name) else { continue };
            self.show(&name, text);
            let inside = Inside {
                name: &name,
                manager,
            };
            self.deep += 1;
            self.text(&folder, text, Some(inside));
            self.deep -= 1;
        }
        self.named(name);
    }

    /// Nothing says what it does but its name.
    fn not_found(&mut self, name: &str) {
        match verdict::resets_data(name) {
            true => self.held(Why::Data, name),
            false => self.unknown(format!("{name}: not found")),
        }
    }

    /// `test:e2e` may start a program of its own that no list knows.
    fn named(&mut self, name: &str) {
        if needs::names_the_app(name) {
            self.held(Why::EndToEnd, name);
        }
    }

    /// The scripts that `turbo run test` or `pnpm -r test` starts.
    fn in_packages(&mut self, names: &[&str], pick: &[String], manager: &str, if_present: bool) {
        let all = all_packages(self.root);
        if let Some(part) = &all.unknown {
            self.unknown(part);
        }
        let picked = |p: &&Package| pick.iter().any(|pick| p.is(pick));
        let mut chosen: Vec<&Package> = all.list.iter().filter(picked).collect();
        if chosen.is_empty() {
            // Such as `...[origin/main]`: it could be any of them.
            chosen = all.list.iter().collect();
        }
        let mut found = false;
        for package in chosen {
            for name in names {
                if package.scripts.iter().any(|(s, _)| s == name) {
                    found = true;
                    self.script(&package.folder, name, manager);
                }
            }
        }
        if !found && !if_present {
            self.not_found(names.first().unwrap_or(&""));
        }
        for name in names {
            self.named(name);
        }
    }

    /// The recipes of a Makefile and the like, with those that they need.
    fn recipes(&mut self, folder: &Folder, tool: &str, names: &[&str]) {
        let key = (folder.clone(), tool.to_string());
        let find = || Recipes::read(self.root, &folder.join("/"), tool).map(Rc::new);
        let Some(all) = known(self.root, |k| &mut k.recipes, key, find) else {
            return self.unknown(format!("{tool} {}: no file for it", names.join(" ")));
        };
        let mut next: Vec<String> = names.iter().map(|n| (*n).to_string()).collect();
        if next.is_empty() {
            match all.first() {
                Some(name) => next.push(name),
                None => return self.unknown(tool),
            }
        }
        while let Some(name) = next.pop() {
            if !self.enters(folder, tool, &name) {
                continue;
            }
            let recipe = all.get(&name);
            // `test: node_modules` is about a file that is there.
            if recipe.unknown.is_some()
                && !names.contains(&&*name)
                && tool == "make"
                && recipe.lines.is_empty()
                && name != "."
                && self.root.join(path_in(folder, &name)).exists()
            {
                continue;
            }
            if let Some(part) = &recipe.unknown {
                match verdict::resets_data(&name) && recipe.lines.is_empty() {
                    true => self.held(Why::Data, name.as_str()),
                    false => self.unknown(format!("{name}: {part}")),
                }
            }
            if let Err(reason) = verdict::judge_env(&recipe.env.iter().cloned().collect()) {
                self.held(reason.why, format!("{name}: {}", reason.line));
            }
            let production = recipe
                .env
                .iter()
                .any(|(name, value)| name == "NODE_ENV" && value == "production");
            if production {
                self.held(Why::RealUsers, format!("{name}: NODE_ENV=production"));
            }
            let at = match &recipe.folder {
                Some(to) => enter(folder, to),
                None => Some(folder.clone()),
            };
            if !recipe.lines.is_empty() {
                self.show(&name, &recipe.lines.join("\n"));
            }
            for line in &recipe.lines {
                let inside = Inside {
                    name: &name,
                    manager: tool,
                };
                match &at {
                    Some(at) => {
                        self.deep += 1;
                        self.text(at, line, Some(inside));
                        self.deep -= 1;
                    }
                    None => self.unknown(format!("{name}: {line}")),
                }
            }
            self.named(&name);
            next.extend(recipe.needs);
        }
    }

    /// A script file of the repo, such as `bin/setup`. `shell`: a shell reads it, whatever it is.
    fn file(&mut self, folder: &Folder, path: &str, shell: bool) {
        let Some(at) = enter(folder, path) else {
            return self.unknown(path);
        };
        if !self.enters(&at, "file", "") {
            return;
        }
        let file = at.join("/");
        let Some(text) = text_of(self.root, &file) else {
            return self.unknown(format!("{path}: not found, or no text that preci can read"));
        };
        let first = text.lines().next().unwrap_or("");
        let language = path.rsplit('/').next().and_then(|f| f.rsplit_once('.'));
        let other = language.is_some_and(|(_, end)| !["sh", "bash", "zsh"].contains(&end));
        let is_shell = shell
            || match first.strip_prefix("#!") {
                Some(program) => program
                    .split([' ', '/'])
                    .any(|w| ["sh", "bash", "zsh", "dash"].contains(&w.trim())),
                None => !other,
            };
        let inside = Some(Inside {
            name: path,
            manager: "npm",
        });
        if is_shell {
            self.show(path, &text);
            self.deep += 1;
            // The scripts of npm are for `cmd` on Windows, but this one is for a shell.
            let inside = inside.map(|i| Inside { manager: "sh", ..i });
            self.text(folder, &text, inside);
            self.deep -= 1;
            return;
        }
        // Nobody here reads another language, so its name has to say that it checks something, as in
        // a workflow. A text in it can still say that it does harm: `system! "bin/rails db:reset"`.
        if let Err(why) = verdict::names_a_check_file(path) {
            self.held(why, path);
        }
        let texts = text.lines().flat_map(|l| {
            let mut out: Vec<&str> = vec![];
            for quote in ['"', '\'', '`'] {
                out.extend(l.split(quote).skip(1).step_by(2));
            }
            out
        });
        let texts = texts.filter(|t| t.trim().contains(' ')).take(MOST_COMMANDS);
        for text in texts {
            for command in shell::commands(text).unwrap_or_default() {
                let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
                let words = verdict::without_keywords(&words);
                let why = verdict::surely_harmful(words).or_else(|| needs::of(words));
                if let Some(why) = why {
                    self.held(why, format!("{path}: {}", words.join(" ")));
                }
            }
        }
    }

    /// Hooks that repair what they find, and those of the repo itself. `pre-commit` has no way to
    /// only look.
    fn hooks(&mut self) {
        const REPAIR: &str = "\
            black isort ruff-format prettier end-of-file-fixer trailing-whitespace pretty-format-json \
            mixed-line-ending double-quote-string-fixer fix-byte-order-marker gofmt go-fmt \
            terraform_fmt nixfmt shfmt clang-format autoflake pyupgrade add-trailing-comma \
            requirements-txt-fixer file-contents-sorter rustfmt cargo-fmt fmt taplo-format";
        const FILE: &str = ".pre-commit-config.yaml";
        let doc = text_of(self.root, FILE).and_then(|t| serde_norway::from_str::<Value>(&t).ok());
        let repos = doc.as_ref().and_then(|d| d.get("repos")?.as_sequence());
        let Some(repos) = repos else {
            return self.unknown(FILE);
        };
        for repo in repos {
            let own = repo.get("repo").and_then(Value::as_str) == Some("local");
            let hooks = repo.get("hooks").and_then(Value::as_sequence);
            for hook in hooks.into_iter().flatten() {
                let of = |key: &str| hook.get(key).and_then(Value::as_str);
                let id = of("id").unwrap_or("");
                let args = hook.get("args").and_then(Value::as_sequence);
                let args = args.into_iter().flatten().filter_map(Value::as_str);
                let args: Vec<&str> = args.collect();
                let looks = args.iter().any(|a| ["--check", "--diff"].contains(a));
                let fixes = args
                    .iter()
                    .any(|a| a.starts_with("--fix") || *a == "--write" || *a == "-w");
                if (verdict::listed(REPAIR, id) && !looks) || fixes {
                    self.held(Why::Rewrites, format!("{FILE}: {id}"));
                }
                let language = of("language").unwrap_or("");
                // These only search the files, or say no.
                if !own || ["pygrep", "fail"].contains(&language) {
                    continue;
                }
                let entry = format!("{} {}", of("entry").unwrap_or(""), args.join(" "));
                if language.starts_with("docker") || entry.trim().is_empty() {
                    self.unknown(format!("{FILE}: {id}"));
                    continue;
                }
                self.hook(id, entry.trim());
            }
        }
    }

    fn hook(&mut self, name: &str, text: &str) {
        self.show(name, text);
        let inside = Inside {
            name,
            manager: "sh",
        };
        self.deep += 1;
        self.text(&vec![], text, Some(inside));
        self.deep -= 1;
    }

    /// The commands of a hook of lefthook.
    fn lefthook(&mut self, hook: &str) {
        let files = [
            "lefthook.yml",
            "lefthook.yaml",
            ".lefthook.yml",
            ".lefthook.yaml",
        ];
        let doc = files.iter().find_map(|f| text_of(self.root, f));
        let doc = doc.and_then(|t| serde_norway::from_str::<Value>(&t).ok());
        let Some(doc) = doc else {
            return self.unknown("lefthook.yml");
        };
        // More commands from other files and other repos.
        for key in ["extends", "remotes", "remote", "rc"] {
            if doc.get(key).is_some() {
                self.unknown(format!("lefthook.yml: {key}"));
            }
        }
        let local = ["lefthook-local.yml", ".lefthook-local.yml"];
        if local.iter().any(|f| is_file(self.root, f)) {
            self.unknown("lefthook-local.yml");
        }
        let Some(own) = doc.get(hook) else {
            return self.not_found(hook);
        };
        if own.get("scripts").is_some() {
            self.unknown(format!("{hook}: scripts"));
        }
        let commands = own.get("commands").and_then(Value::as_mapping);
        let commands = commands.into_iter().flatten().map(|(_, command)| command);
        let jobs = own.get("jobs").and_then(Value::as_sequence);
        for job in commands.chain(jobs.into_iter().flatten()) {
            match job.get("run").and_then(Value::as_str) {
                Some(run) => {
                    let mut run = run.to_string();
                    // The names of files.
                    for files in ["{staged_files}", "{push_files}", "{all_files}", "{files}"] {
                        run = run.replace(files, ".");
                    }
                    self.hook(hook, &run);
                }
                None => self.unknown(format!("{hook}: a job without `run`")),
            }
        }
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

/// Whether the scripts that a command starts are read.
enum Called {
    Yes,
    No,
}

/// A line of a shell script that does nothing. One with a command in it may be part of a longer text.
fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with('#') && !line.contains("$(") && !line.contains('`')
}

const MANAGERS: [&str; 4] = ["npm", "pnpm", "yarn", "bun"];

const NAMES_NO_FILE: [&str; 9] = [
    "npx", "bunx", "pnpx", "uvx", "npm", "pnpm", "yarn", "docker", "podman",
];

/// They run a file of the repo in another language.
const INTERPRETERS: [&str; 9] = [
    "node", "tsx", "ts-node", "bun", "python", "python3", "py", "ruby", "php",
];

/// The first line of a text, with `…` for the others.
fn one_line(text: &str) -> String {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first: String = lines.next().unwrap_or("").chars().take(300).collect();
    match lines.next() {
        Some(_) => first + " …",
        None => first,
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
fn packages(root: &Path) -> Packages {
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
    let mut found = Folders {
        opened: 0,
        out: vec![],
        seen: HashSet::new(),
        full: false,
    };
    let mut unknown = None;
    for glob in globs.iter().filter(|g| !g.starts_with('!')) {
        let Some(glob) = enter(&vec![], glob) else {
            unknown.get_or_insert(glob.clone());
            continue;
        };
        found.matching(root, &vec![], &glob);
    }
    if found.full {
        unknown.get_or_insert("the workspace has too many folders".to_string());
    }
    let mut folders = found.out;
    folders.sort();
    folders.dedup();
    folders.retain(|f| root.join(path_in(f, "package.json")).exists());
    let count = folders.len();
    let package = |folder: Folder| {
        let file = path_in(&folder, "package.json");
        let text = text_of(root, &file)?;
        let scripts = crate::scripts::package_scripts(&text, &file).ok()?;
        let name = serde_json::from_str::<serde_json::Value>(&text).ok()?;
        let name = name.get("name").and_then(|n| n.as_str()).unwrap_or("");
        Some(Package {
            name: name.to_string(),
            folder,
            scripts,
        })
    };
    let list: Vec<Package> = folders.into_iter().filter_map(package).collect();
    if list.len() < count {
        unknown.get_or_insert("a package.json that preci can't read".to_string());
    }
    Packages { list, unknown }
}

/// The search for the folders of a workspace.
struct Folders {
    opened: usize,
    out: Vec<Folder>,
    /// What was searched already: a folder, with what is left of the pattern.
    seen: HashSet<(Folder, Vec<String>)>,
    /// There were more than anybody looks at.
    full: bool,
}

impl Folders {
    /// The folders below `at` that `glob` names. `**` goes three folders deep.
    fn matching(&mut self, root: &Path, at: &Folder, glob: &[String]) {
        // Several `**` in a row are one.
        let more = glob.windows(2).take_while(|w| w[0] == "**" && w[1] == "**");
        let glob = &glob[more.count()..];
        if self.out.len() >= MOST_PACKAGES || self.opened >= MOST_FOLDERS {
            self.full = true;
            return;
        }
        if !self.seen.insert((at.clone(), glob.to_vec())) {
            return;
        }
        let Some((first, rest)) = glob.split_first() else {
            self.out.push(at.clone());
            return;
        };
        if !first.contains('*') {
            let mut at = at.clone();
            at.push(first.clone());
            return self.matching(root, &at, rest);
        }
        let deep = first == "**";
        if deep {
            self.matching(root, at, rest);
            if at.len() > 3 {
                // Packages further below are not seen.
                self.full |= !subfolders(root, at).is_empty();
                return;
            }
        }
        self.opened += 1;
        for name in subfolders(root, at) {
            let fits = first.split_once('*').is_some_and(|(start, end)| {
                deep || (name.starts_with(start) && name.ends_with(end.trim_matches('*')))
            });
            if fits {
                let mut at = at.clone();
                at.push(name);
                self.matching(root, &at, if deep { glob } else { rest });
            }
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

struct Call<'a> {
    manager: &'a str,
    script: &'a str,
    folder: Option<&'a str>,
    /// The packages of the workspace that are meant. Empty for all of them.
    pick: Option<Vec<String>>,
    if_present: bool,
    /// Without `run`, it may be a program as well: `yarn jest`.
    bare: bool,
}

/// `npm test`, `pnpm --dir web run lint`, `yarn lint`.
fn script_call<'a>(words: &[&'a str]) -> Option<Call<'a>> {
    const ALL: &[&str] = &["-r", "--recursive", "--workspaces", "-ws"];
    const SOME: &[&str] = &["--filter", "-F", "--workspace", "-w"];
    const FOLDER: &[&str] = &["--prefix", "-C", "--dir", "--cwd"];
    let manager = tool_name(words.first()?);
    if !MANAGERS.contains(&manager) {
        return None;
    }
    let if_present = words.contains(&"--if-present");
    let mut folder = None;
    let mut run = false;
    let mut pick: Option<Vec<String>> = None;
    let mut args = words[1..].iter().copied();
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
            folder = Some(value.or_else(|| args.next())?);
        } else if arg.starts_with('-') || arg == "$()" {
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
                "start" | "stop" | "restart" if manager == "npm" => arg,
                // Without `run`, npm has no scripts of other names.
                _ if manager == "npm" => return None,
                "test" | "build" if manager == "bun" => return None,
                _ if verdict::is_own_command(arg) => return None,
                _ => arg,
            };
            return Some(Call {
                manager,
                script,
                folder,
                pick,
                if_present,
                bare: !run && !["test", "start", "stop", "restart"].contains(&script),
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
