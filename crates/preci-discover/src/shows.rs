//! What a step runs that preci doesn't know: its text for the person who decides, and whether some
//! word of it says that it does harm. Nothing here lets a step run. That is only up to [`known`].
//!
//! A text of the repo is found by its name: a script of a `package.json`, a recipe of `make`,
//! `just`, `task` or `composer`, a file that is started. What isn't found or is too long is named in
//! [`Read::script`], and then [`Read::whole`] is `false`.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::Value;

use crate::known::{self, enter, file_in};
use crate::needs::names_the_app;
use crate::shell;
use crate::verdict::{self, listed, tool_name};
use crate::{NotHere, Why, needs, text_of};

/// Texts, and lines of all texts together, that a person reads before a yes.
const MOST_TEXTS: usize = 30;
const MOST_LINES: usize = 150;
/// Commands of one step that are looked at, with those of its scripts.
const MOST_COMMANDS: usize = 3000;

/// What is known about a step after reading it and all scripts that it runs.
#[derive(Default)]
pub(crate) struct Read {
    /// Why it doesn't run here unasked. `None` only for what [`known`] matches completely.
    pub held: Option<NotHere>,
    /// The scripts that it runs, each as `name: text`.
    pub script: Vec<String>,
    /// Whether nothing is started that isn't in `script` or in the step itself. False until each
    /// command turned out to be one that preci can follow to its end.
    pub whole: bool,
    /// Changes with every change of the texts, also of what is too long to show.
    pub sum: u64,
    /// Every command that it runs, also in the scripts that it starts.
    pub commands: Vec<String>,
    /// All of them only read the source, as linters and type checks do.
    only_reads: bool,
}

#[derive(Default)]
struct Cache {
    root: PathBuf,
    /// The answers of [`read`], by folder and step.
    read: HashMap<(String, String), Rc<Read>>,
    /// The reasons in one text, by folder, manager and text. Many steps start the same scripts.
    reasons: HashMap<[String; 3], Rc<Vec<NotHere>>>,
    /// The answers of [`judge`], by folder and text.
    judged: HashMap<(Option<String>, String), Result<(), NotHere>>,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
}

/// Has to be called before files that may have changed are read again.
pub(crate) fn forget() {
    CACHE.take();
    known::forget();
}

/// [`verdict::judge`], once for each text.
pub(crate) fn judge(text: &str, dir: Option<&str>) -> Result<(), NotHere> {
    let key = (dir.map(str::to_string), text.to_string());
    let there = CACHE.with_borrow(|c| c.judged.get(&key).cloned());
    there.unwrap_or_else(|| {
        let answer = verdict::judge(text, dir);
        CACHE.with_borrow_mut(|c| c.judged.insert(key, answer.clone()));
        answer
    })
}

/// Reads a step. `dir` is the folder that it starts in.
pub(crate) fn read(root: &Path, dir: Option<&str>, step: &str) -> Rc<Read> {
    let key = (dir.unwrap_or(".").to_string(), step.to_string());
    let there = CACHE.with_borrow_mut(|c| {
        if c.root != root {
            *c = Cache {
                root: root.to_path_buf(),
                ..Cache::default()
            };
        }
        c.read.get(&key).cloned()
    });
    there.unwrap_or_else(|| {
        let read = Rc::new(find(root, dir, step));
        CACHE.with_borrow_mut(|c| c.read.insert(key, read.clone()));
        read
    })
}

fn find(root: &Path, dir: Option<&str>, step: &str) -> Read {
    let only_reads = |commands: &[String]| {
        let kinds = commands.iter().map(|c| {
            let words: Vec<&str> = c.split_whitespace().collect();
            verdict::source_only(&words)
        });
        let kinds: Vec<bool> = kinds.flatten().collect();
        !kinds.is_empty() && kinds.iter().all(|k| *k)
    };
    if let Some(commands) = known::step(root, dir, step) {
        return Read {
            only_reads: only_reads(&commands),
            commands,
            whole: true,
            ..Read::default()
        };
    }
    let mut read = look_through(root, dir, step);
    read.only_reads = only_reads(&read.commands);
    read
}

/// The reason that the scripts of a step give against it on a machine that is thrown away. `fine`
/// is no harm there, unless a script does it. The step itself needs [`verdict::judge_but`] too.
pub(crate) fn on_github(
    root: &Path,
    dir: Option<&str>,
    step: &str,
    fine: &'static [Why],
) -> Option<NotHere> {
    let (reader, _) = reader_of(root, dir, step, fine);
    reader.worst.map(|(reason, _)| reason)
}

fn reader_of<'r>(
    root: &'r Path,
    dir: Option<&str>,
    step: &str,
    fine: &'static [Why],
) -> (Reader<'r>, Option<String>) {
    let mut reader = Reader {
        root,
        seen: HashSet::new(),
        lines: 0,
        worst: None,
        fine,
        blind: false,
        followed: 0,
        read: Read::default(),
    };
    let start = enter("", dir.unwrap_or("."));
    reader.text(start.as_deref().unwrap_or(""), step, "npm");
    (reader, start)
}

/// The texts of a step, also of one that [`known`] matches.
pub(crate) fn look_through(root: &Path, dir: Option<&str>, step: &str) -> Read {
    let (reader, start) = reader_of(root, dir, step, &[]);
    let mut read = reader.read;
    read.whole = !reader.blind && reader.followed > 0;
    let reason = reader.worst.map(|(mut reason, folder)| {
        // The command would run in another folder than the step.
        reason.check = reason.check.filter(|_| Some(&folder) == start.as_ref());
        reason
    });
    let mut reason = reason.unwrap_or_else(|| {
        let mut lines = step.lines().map(str::trim).filter(|l| !l.is_empty());
        NotHere::new(Why::Unclear, lines.next().unwrap_or(""))
    });
    if reason.why.does_harm() {
        // One harmless part doesn't make the script a check that can be offered.
        reason.check = None;
    }
    reason.script.clone_from(&read.script);
    reason.whole = read.whole;
    reason.sum = read.sum;
    read.held = Some(reason);
    read
}

/// The reason why a step has to stay in hosted CI or be picked by a person.
pub(crate) fn held_back(root: &Path, dir: Option<&str>, step: &str) -> Option<NotHere> {
    read(root, dir, step).held.clone()
}

/// Whether a step only reads the source, by all commands of the scripts that it runs.
pub(crate) fn only_reads(root: &Path, dir: Option<&str>, step: &str) -> bool {
    read(root, dir, step).only_reads
}

/// Whether a package below the root has this script.
pub(crate) fn a_package_has(root: &Path, script: &str) -> bool {
    let all = known::walked(root);
    let mut all = all.packages.iter().filter(|(folder, _)| !folder.is_empty());
    all.any(|(_, package)| script_of(package, script).is_some())
}

fn script_of<'v>(package: &'v Value, name: &str) -> Option<&'v str> {
    package.get("scripts")?.get(name)?.as_str()
}

struct Reader<'r> {
    root: &'r Path,
    seen: HashSet<String>,
    lines: usize,
    /// The heaviest reason, and the folder of its command.
    worst: Option<(NotHere, String)>,
    /// What is no harm in the step itself. In the scripts that it starts it still is.
    fine: &'static [Why],
    /// Something is started or read that is not shown.
    blind: bool,
    /// The commands that preci could follow.
    followed: usize,
    read: Read,
}

const MANAGERS: &str = "npm pnpm yarn bun";
/// They start scripts of a `package.json` by name, in one package or in all of them.
const STARTERS: &str =
    "npm pnpm yarn bun turbo lerna nx run-s run-p npm-run-all npm-run-all2 concurrently";
const SHELLS: &str = "bash sh zsh dash";
const INTERPRETERS: &str = "node tsx ts-node bun python python3 ruby php deno";

impl Reader<'_> {
    /// A step or a script. `manager` is the one that started it.
    fn text(&mut self, folder: &str, text: &str, manager: &str) {
        self.judge(folder, text, manager);
        self.follow(folder, text);
        let mut folder = folder.to_string();
        // The folders to go back to where a `(` ends.
        let mut folders: Vec<String> = vec![];
        let ends = ['\n', ';', '&', '|', ')', '(', '`'];
        let mut before = None;
        for part in text.split_inclusive(ends) {
            match before {
                Some('(') => folders.push(folder.clone()),
                Some(')') => folder = folders.pop().unwrap_or(folder),
                _ => {}
            }
            before = part.chars().last();
            let piece = part.trim_end_matches(ends).trim();
            if self.read.commands.len() >= MOST_COMMANDS {
                self.blind = true;
                return;
            }
            let words = words_in(piece);
            if let ["cd", to, ..] = words[..]
                && let Some(to) = enter(&folder, to)
            {
                folder = to;
                continue;
            }
            self.read.commands.push(words.join(" "));
            for (at, word) in words.iter().enumerate() {
                self.started(
                    &folder,
                    tool_name(word),
                    word,
                    &words[at + 1..],
                    at,
                    manager,
                );
            }
        }
    }

    /// Looks whether preci can follow each command of a text to its end. The scripts that it starts
    /// are shown, and go through this on their own.
    fn follow(&mut self, folder: &str, text: &str) {
        let Some(commands) = shell::commands(text) else {
            self.blind = true;
            return;
        };
        let mut folder = folder.to_string();
        let mut folders = vec![];
        for command in &commands {
            // One that isn't followed is enough.
            if self.blind {
                return;
            }
            match command.scope {
                1 => folders.push(folder.clone()),
                -1 => folder = folders.pop().unwrap_or(folder),
                _ => {}
            }
            let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
            let words = harmless_start(&words);
            let quiet = ["/dev/null", "/dev/stdout", "/dev/stderr"];
            let writes = command.writes.iter().any(|w| !quiet.contains(&w.as_str()));
            if let ["cd", to] = words
                && let Some(to) = enter(&folder, to)
            {
                folder = to;
                continue;
            }
            self.blind |= writes || !self.follows(&folder, words);
            self.followed += usize::from(!words.is_empty());
        }
    }

    fn follows(&self, folder: &str, words: &[&str]) -> bool {
        // An option that names a file is one more thing to read.
        let plain = |args: &[&str]| {
            let plain = |a: &&str| a.starts_with('-') && !a.contains(['/', '\\', '.', '$']);
            args.iter().all(plain)
        };
        match words {
            [] => true,
            [name, ..] if verdict::is_glue(&[name]) && !listed("cd pushd popd", name) => true,
            _ if !words.iter().any(|w| w.contains(['$', '`']))
                && known::again(self.root, folder, words).is_some() =>
            {
                true
            }
            _ if !words.iter().any(|w| w.contains(['$', '`']))
                && known::launches(self.root, folder, words) =>
            {
                true
            }
            ["make" | "gmake", names @ ..] => {
                let name = |n: &&str| !n.starts_with('-') && !n.contains(['=', '$', '%']);
                !names.is_empty() && names.iter().all(name)
            }
            ["run-s" | "run-p" | "npm-run-all", names @ ..] => {
                let there = |n: &&str| self.has_script(folder, n, false);
                !names.is_empty() && names.iter().all(there)
            }
            ["composer", "run" | "run-script", name] | ["composer", name] => {
                let text = text_of(self.root, &file_in(folder, "composer.json"));
                let doc = text.and_then(|t| serde_json::from_str::<Value>(&t).ok());
                doc.is_some_and(|d| d.get("scripts").and_then(|s| s.get(name)).is_some())
            }
            [manager, args @ ..] if listed(MANAGERS, manager) => {
                self.follows_script(folder, manager, args)
            }
            [shell, file, args @ ..] if listed(SHELLS, shell) || listed(INTERPRETERS, shell) => {
                file.contains(['/', '.']) && !file.starts_with('-') && plain(args)
            }
            [file, args @ ..] => file.contains('/') && !file.starts_with('@') && plain(args),
        }
    }

    /// `npm test`, `pnpm -r run lint`, and nothing behind the name of the script.
    fn follows_script(&self, folder: &str, manager: &str, args: &[&str]) -> bool {
        let mut folder = folder.to_string();
        let mut everywhere = false;
        let mut run = false;
        let mut args = args.iter().copied();
        while let Some(arg) = args.next() {
            let (option, value) = match arg.split_once('=') {
                Some((option, value)) => (option, Some(value)),
                None => (arg, None),
            };
            match option {
                "--prefix" | "-C" | "--dir" | "--cwd" => {
                    let to = value.or_else(|| args.next());
                    let Some(to) = to.and_then(|to| enter(&folder, to)) else {
                        return false;
                    };
                    folder = to;
                }
                "--filter" | "-F" | "--workspace" | "-w" => {
                    everywhere = true;
                    // For pnpm and yarn `-w` is the root and has no value.
                    if value.is_none() && (option != "-w" || manager == "npm") {
                        args.next();
                    }
                }
                "-r" | "--recursive" | "--workspaces" | "-ws" => everywhere = true,
                "-s" | "--silent" | "--if-present" => {}
                "run" | "run-script" if !run => run = true,
                _ => {
                    let known = run || *option == *"test" || manager != "npm";
                    let own = !run && option != "test" && verdict::is_own_command(option);
                    let there = known && !own && self.has_script(&folder, arg, everywhere);
                    return there && args.next().is_none();
                }
            }
        }
        false
    }

    fn has_script(&self, folder: &str, name: &str, everywhere: bool) -> bool {
        everywhere && a_package_has(self.root, name)
            || self
                .package_json(folder)
                .is_some_and(|package| script_of(&package, name).is_some())
    }

    fn judge(&mut self, folder: &str, text: &str, manager: &str) {
        let key = [folder, manager, text].map(str::to_string);
        let there = CACHE.with_borrow(|c| c.reasons.get(&key).cloned());
        let found = there.unwrap_or_else(|| {
            let found = Rc::new(reasons_in(folder, text, manager));
            CACHE.with_borrow_mut(|c| c.reasons.insert(key, found.clone()));
            found
        });
        let fine = std::mem::take(&mut self.fine);
        for reason in found.iter().filter(|r| !fine.contains(&r.why)) {
            self.held(folder, reason.clone());
        }
    }

    fn held(&mut self, folder: &str, reason: NotHere) {
        let weight = |n: &NotHere| n.why.weight();
        if self
            .worst
            .as_ref()
            .is_none_or(|(w, _)| weight(w) < weight(&reason))
        {
            self.worst = Some((reason, folder.to_string()));
        }
    }

    /// The scripts, recipes and files that a word of a command can stand for.
    fn started(
        &mut self,
        folder: &str,
        name: &str,
        word: &str,
        args: &[&str],
        at: usize,
        manager: &str,
    ) {
        if listed(STARTERS, name) {
            return self.scripts(folder, name, args, manager);
        }
        match name {
            "make" | "gmake" => {
                self.recipes(folder, &["Makefile", "makefile", "GNUmakefile"], args)
            }
            "just" => self.recipes(folder, &["justfile", "Justfile", ".justfile"], args),
            "task" if at == 0 => self.recipes(
                folder,
                &["Taskfile.yml", "Taskfile.yaml", "taskfile.yml"],
                args,
            ),
            "composer" => self.of_json(folder, "composer.json", "scripts", args),
            "tox" => self.settings(folder, &["tox.ini"]),
            "pre-commit" => self.settings(folder, &[".pre-commit-config.yaml"]),
            "lefthook" => self.settings(
                folder,
                &[
                    "lefthook.yml",
                    "lefthook.yaml",
                    ".lefthook.yml",
                    ".lefthook.yaml",
                ],
            ),
            _ if listed(SHELLS, name) || listed(INTERPRETERS, name) => {
                let file = args.iter().find(|a| !a.starts_with('-'));
                if let ("deno", Some(_)) = (name, args.iter().position(|a| *a == "task")) {
                    self.of_json(folder, "deno.json", "tasks", args);
                } else if let Some(file) = file.filter(|f| f.contains(['/', '.'])) {
                    self.file(folder, file);
                }
            }
            // `./scripts/ci.sh`, `bin/ci`
            _ if at == 0 && word.contains('/') && !word.starts_with('@') && name == word => {
                self.file(folder, word);
            }
            _ => {}
        }
    }

    /// Whether this text is shown for the first time and there is room for it.
    fn show(&mut self, name: &str, text: &str) -> bool {
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if !self.seen.insert(format!("{name}\0{text}")) {
            return false;
        }
        self.read.sum = sum_of(self.read.sum, name);
        self.read.sum = sum_of(self.read.sum, text);
        if self.read.script.len() >= MOST_TEXTS || self.lines + lines.len() > MOST_LINES {
            self.blind = true;
            // It is still looked through for what does harm.
            if self.read.script.len() < MOST_TEXTS {
                self.read
                    .script
                    .push(format!("{name}: too long to show here"));
            }
            return true;
        }
        self.lines += lines.len().max(text.len() / 200);
        let lines = match lines.len() {
            0 => String::new(),
            1 => lines[0].to_string(),
            _ => format!("\n{}", text.trim_matches('\n').trim_end()),
        };
        self.read
            .script
            .push(crate::without_keys(&format!("{name}: {lines}")));
        true
    }

    fn missing(&mut self, name: &str) {
        self.blind = true;
        let text = format!("{name}: not found, so preci can't show what it does");
        if self.seen.insert(text.clone()) && self.read.script.len() < MOST_TEXTS {
            self.read.script.push(text);
        }
    }

    fn package_json(&self, folder: &str) -> Option<Value> {
        let text = text_of(self.root, &file_in(folder, "package.json"))?;
        serde_json::from_str(&text).ok()
    }

    /// Every script that a word of `npm run`, `turbo run` and the like can mean.
    fn scripts(&mut self, folder: &str, name: &str, args: &[&str], before: &str) {
        const MOVES: &str = "--prefix -C --dir --cwd";
        const MANY: &str = "\
            -r --recursive --filter -F --workspace --workspaces -w -ws workspace workspaces foreach";
        let manager = if listed(MANAGERS, name) { name } else { before };
        let option = |a: &str, list: &str| listed(list, a.split('=').next().unwrap_or(a));
        let mut folder = folder.to_string();
        if let Some(i) = args.iter().position(|a| option(a, MOVES)) {
            let to = args[i].split_once('=').map(|(_, to)| to);
            let to = to.or(args.get(i + 1).copied()).unwrap_or(".");
            folder = enter(&folder, to).unwrap_or(folder);
        }
        let everywhere = listed("turbo lerna nx", name) || args.iter().any(|a| option(a, MANY));
        let mut names: Vec<String> = args
            .iter()
            .map(|a| a.trim_start_matches("npm:").to_string())
            .collect();
        if name == "turbo" {
            self.before_with_turbo(&mut names);
        }
        // Without `run`, npm knows only these.
        if name == "npm"
            && !args
                .iter()
                .any(|a| listed("run run-script test t tst exec x", a))
        {
            return;
        }
        let own = self.package_json(&folder);
        let all = everywhere.then(|| known::walked(self.root));
        self.blind |= all.is_some() && known::packages(self.root).is_none();
        let own = own.map(|p| (folder.clone(), p));
        let places = all.iter().flat_map(|a| &a.packages).chain(&own);
        let mut found = false;
        for (folder, package) in places {
            let scripts = package.get("scripts").and_then(Value::as_object);
            for script in scripts.into_iter().flat_map(|s| s.keys()) {
                let meant = names.iter().any(|n| match n.split_once('*') {
                    Some((start, _)) => !start.is_empty() && script.starts_with(start),
                    None => n == script,
                });
                if meant {
                    found = true;
                    self.script(folder, package, script, manager);
                }
            }
        }
        let run = args.iter().position(|a| listed("run run-script", a));
        // In `pnpm exec vitest run a.test.ts` it is a word of another program.
        let run = run.filter(|i| {
            let mut before = args[..*i].iter().peekable();
            while let Some(word) = before.next() {
                let selects =
                    option(word, MOVES) || listed("--filter -F --workspace -w workspace", word);
                if selects {
                    before.next();
                } else if !word.starts_with('-') && !listed("workspaces foreach", word) {
                    return false;
                }
            }
            true
        });
        if !found
            && let Some(script) = run.and_then(|i| args.get(i + 1))
            && !script.starts_with('-')
        {
            if verdict::resets_data(script) {
                self.held(&folder, NotHere::new(Why::Data, *script));
            }
            self.missing(script);
        }
    }

    fn script(&mut self, folder: &str, package: &Value, name: &str, manager: &str) {
        for part in [
            format!("pre{name}"),
            name.to_string(),
            format!("post{name}"),
        ] {
            let Some(text) = script_of(package, &part) else {
                continue;
            };
            // The same text in many packages is shown once.
            if self.show(&part, text) {
                self.text(folder, text, manager);
            }
        }
        if names_the_app(name) {
            self.held(folder, NotHere::new(Why::EndToEnd, name));
        }
    }

    /// The tasks that `turbo.json` puts before or beside those of `names`.
    fn before_with_turbo(&mut self, names: &mut Vec<String>) {
        let text = text_of(self.root, "turbo.json").or_else(|| text_of(self.root, "turbo.jsonc"));
        let doc = text.and_then(|t| serde_json::from_str::<Value>(&t).ok());
        let tasks = doc
            .as_ref()
            .and_then(|d| d.get("tasks").or_else(|| d.get("pipeline")));
        let Some(tasks) = tasks.and_then(Value::as_object) else {
            // Also with a comment in it: then nobody here knows what comes first.
            self.blind = true;
            return;
        };
        let mut at = 0;
        while at < names.len() && names.len() < MOST_COMMANDS {
            let of = |key: &str| key.rsplit('#').next() == Some(&names[at]);
            let tasks = tasks.iter().filter(|(key, _)| of(key));
            let lists = tasks.flat_map(|(_, t)| [t.get("dependsOn"), t.get("with")]);
            let more = lists.flatten().filter_map(Value::as_array).flatten();
            let more = more.filter_map(Value::as_str);
            let more: Vec<String> = more
                .map(|m| m.trim_start_matches('^'))
                .map(|m| m.rsplit('#').next().unwrap_or(m).to_string())
                .filter(|m| !names.contains(m))
                .collect();
            names.extend(more);
            at += 1;
        }
    }

    /// The recipes of `make`, `just` and `task`: a line with the name, and the lines below it that
    /// stand further in. The lines that run while the file is loaded are shown, too.
    fn recipes(&mut self, folder: &str, files: &[&str], args: &[&str]) {
        let found = files.iter().find_map(|f| {
            let path = file_in(folder, f);
            Some((path.clone(), text_of(self.root, &path)?))
        });
        let Some((file, text)) = found else {
            return self.missing(files[0]);
        };
        let mut names: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        names.retain(|n| !n.starts_with('-') && !n.contains('='));
        if names.is_empty() {
            // The first recipe, whichever it is.
            self.whole_file(folder, &file, &text);
            return;
        }
        let loads = |l: &&str| {
            !l.starts_with('\t')
                && [
                    "$(shell",
                    "!=",
                    "`",
                    "shell(",
                    "sh:",
                    "include",
                    "SHELL",
                    "set shell",
                    "$(eval",
                ]
                .iter()
                .any(|m| l.contains(m))
        };
        let loaded: Vec<&str> = text
            .lines()
            .filter(|l| !is_comment(l))
            .filter(loads)
            .collect();
        let recipes = Recipes::new(&text);
        if files.contains(&"Makefile") {
            // Another file that make takes first, a rule for a pattern, and what is put in later.
            let entries = std::fs::read_dir(self.root.join(folder))
                .into_iter()
                .flatten();
            let files = entries.filter_map(|e| e.ok()?.file_name().into_string().ok());
            let own = |f: &String| listed("makefile gnumakefile", &f.to_ascii_lowercase());
            let pattern = recipes.heads.iter().any(|(_, head)| head.contains('%'));
            self.blind |= files.filter(own).count() != 1 || pattern || !loaded.is_empty();
        }
        let mut at = 0;
        while at < names.len() && names.len() < MOST_COMMANDS {
            let name = names[at].clone();
            at += 1;
            let Some(block) = recipes.block(&name) else {
                if at <= args.len() {
                    self.missing(&format!("{file}#{name}"));
                }
                continue;
            };
            let twice = recipes.rules_for(&name) != 1;
            self.blind |= twice || block.contains("$(") || block.contains("${");
            // Other recipes that it names run before it or in it.
            for word in words_in(&block) {
                let word = word.trim_matches(['@', '&', ':', '-']).to_string();
                if !names.contains(&word) && recipes.block(&word).is_some() {
                    names.push(word);
                }
            }
            if self.show(&format!("{file}#{name}"), &block) {
                let commands: String = block.lines().skip(1).map(recipe_line).collect();
                self.text(folder, &commands, "npm");
            }
        }
        if !loaded.is_empty() {
            let loaded = loaded.join("\n");
            if self.show(&format!("{file}, when it is read"), &loaded) {
                self.judge(folder, &loaded, "npm");
            }
        }
    }

    /// The scripts of a `composer.json` or the tasks of a `deno.json`.
    fn of_json(&mut self, folder: &str, file: &str, key: &str, args: &[&str]) {
        let text = text_of(self.root, &file_in(folder, file));
        let doc = text.and_then(|t| serde_json::from_str::<Value>(&t).ok());
        let Some(all) = doc
            .as_ref()
            .and_then(|d| d.get(key))
            .and_then(Value::as_object)
        else {
            return;
        };
        let installs = args.iter().any(|a| listed("install update", a));
        for (name, value) in all {
            // `post-install-cmd` and its like run with the install.
            let event = installs && (name.contains("install") || name.contains("autoload"));
            if !event && !args.contains(&name.as_str()) {
                continue;
            }
            let texts = match value {
                Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
                value => vec![value.as_str().unwrap_or("")],
            };
            let text = texts
                .join("\n")
                .replace("@php ", "php ")
                .replace("@composer ", "composer ");
            if self.show(name, &text) {
                self.text(folder, &text, "npm");
                let more: Vec<&str> = texts.iter().filter_map(|t| t.strip_prefix('@')).collect();
                self.of_json(folder, file, key, &more);
            }
        }
    }

    /// The file that says what a tool such as `tox` runs.
    fn settings(&mut self, folder: &str, files: &[&str]) {
        let mut texts = files.iter().filter_map(|f| {
            let path = file_in(folder, f);
            Some((path.clone(), text_of(self.root, &path)?))
        });
        if let Some((file, text)) = texts.next() {
            self.whole_file(folder, &file, &text);
        }
    }

    /// A script file of the repo.
    fn file(&mut self, folder: &str, path: &str) {
        let inside = enter(folder, path).filter(|p| self.root.join(p).is_file());
        let Some(path) = inside else {
            return self.missing(path);
        };
        if verdict::resets_data(&path) {
            self.held(folder, NotHere::new(Why::Data, path.as_str()));
        }
        match text_of(self.root, &path) {
            Some(text) => self.whole_file(folder, &path, &text),
            None => self.missing(&path),
        }
        // The steps of the `bin/ci` of Rails.
        if path == "bin/ci" {
            self.settings("", &["config/ci.rb"]);
        }
    }

    fn whole_file(&mut self, folder: &str, path: &str, text: &str) {
        let first = text.lines().next().unwrap_or("");
        // `#!/usr/bin/env ruby`
        let other = first.starts_with("#!") && !first.contains("sh");
        let lines: Vec<&str> = text.lines().filter(|l| !is_comment(l)).collect();
        let text = lines.join("\n");
        if !self.show(path, &text) {
            return;
        }
        let shell = path.ends_with(".sh")
            || (!other
                && !path.rsplit('/').next().unwrap_or(path).contains('.')
                && !path.ends_with("file"));
        if shell {
            self.text(folder, &text, "npm");
        } else if let Some((why, line)) = verdict::harm_anywhere(&text, &[]) {
            self.held(folder, NotHere::new(why, line));
        }
    }
}

/// Why a text would not run unasked, for each reason that is found in it.
fn reasons_in(folder: &str, text: &str, manager: &str) -> Vec<NotHere> {
    let dir = Some(folder).filter(|f| !f.is_empty());
    let mut found = vec![];
    if let Err(mut reason) = judge(text, dir) {
        if reason.why == Why::Shell {
            reason.why = Why::Unclear;
        }
        if reason.why == Why::Rewrites {
            reason.check = reason.check.map(|c| startable(manager, &c));
        }
        found.push(reason);
    }
    found.extend(verdict::production(text, &BTreeMap::new()));
    // A `|` in quotes doesn't end a command.
    for command in shell::commands(text).unwrap_or_default() {
        let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
        if let Some(why) = needs::of(verdict::without_keywords(&words)) {
            found.push(NotHere::new(why, words.join(" ")));
        }
    }
    for piece in verdict::pieces(text) {
        let words = words_in(piece);
        if let Some(why) = needs::of(&words) {
            found.push(NotHere::new(why, piece));
        }
    }
    found
}

/// FNV-1a. It only has to notice a change, not to withstand somebody who wants the same sum.
pub(crate) fn sum_of(before: u64, text: &str) -> u64 {
    let start = before ^ 0xcbf2_9ce4_8422_2325;
    let step = |sum: u64, byte: u8| (sum ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    text.bytes().fold(start, step)
}

/// The words of a command, without quotes and the like.
pub(crate) fn words_in(text: &str) -> Vec<&str> {
    let apart = |c: char| c.is_whitespace() || "\"'`()[]{},;".contains(c);
    text.split(apart).filter(|w| !w.is_empty()).collect()
}

/// Without what may stand in front of a command and starts nothing itself: `if`, `CI=1`,
/// `cross-env NODE_ENV=test`, `c8`.
fn harmless_start<'a, 'b>(mut words: &'a [&'b str]) -> &'a [&'b str] {
    while let [first, rest @ ..] = words {
        let setting = first
            .split_once('=')
            .is_some_and(|(name, value)| known::variable(name, value));
        let wraps =
            listed("cross-env c8 nyc", first) && rest.first().is_some_and(|w| !w.starts_with('-'));
        if !setting && !wraps && !listed("if then else elif fi do done ! time { }", first) {
            break;
        }
        words = rest;
    }
    words
}

fn is_comment(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with('#') || line.starts_with("//")
}

/// A line of a recipe without the marks of `make` in front.
fn recipe_line(line: &str) -> String {
    let line = line.trim().trim_start_matches(['@', '-', '+', ' ']);
    let line = ["cmds:", "cmd:", "run:"]
        .iter()
        .find_map(|k| line.strip_prefix(k))
        .unwrap_or(line);
    format!("{}\n", line.trim())
}

/// The lines of a file with recipes, and those of them that can start one.
struct Recipes<'t> {
    lines: Vec<&'t str>,
    heads: Vec<(usize, &'t str)>,
}

impl<'t> Recipes<'t> {
    fn new(text: &'t str) -> Recipes<'t> {
        let lines: Vec<&str> = text.lines().collect();
        let heads = lines.iter().enumerate();
        let heads = heads.filter(|(_, l)| !l.starts_with('\t') && l.contains(':'));
        let heads = heads.map(|(at, l)| {
            let own = l.trim_start().trim_start_matches('@');
            (at, own.trim_matches(['"', '\'']))
        });
        Recipes {
            heads: heads.collect(),
            lines,
        }
    }

    /// How many rules have `name` among their targets.
    fn rules_for(&self, name: &str) -> usize {
        let targets = |head: &str| {
            let targets = head.split(':').next().unwrap_or("");
            !head.contains(":=") && targets.split_whitespace().any(|t| t == name)
        };
        self.heads.iter().filter(|(_, head)| targets(head)).count()
    }

    fn block(&self, name: &str) -> Option<String> {
        let indent = |l: &str| l.len() - l.trim_start().len();
        let starts = |own: &str| {
            let rest = own.strip_prefix(name)?;
            let rest = rest.trim_start_matches(['"', '\'']);
            // `test: a b`, `test arg:`, but not `test := a`
            let good = rest.starts_with([':', ' ']) && rest.contains(':') && !rest.contains(":=");
            good.then_some(())
        };
        let mut heads = self.heads.iter();
        let (start, _) = *heads.find(|(_, own)| starts(own).is_some())?;
        let more = self.lines[start + 1..].iter();
        let own = indent(self.lines[start]);
        let more = more.take_while(|l| l.trim().is_empty() || indent(l) > own);
        let end = start + 1 + more.count();
        Some(self.lines[start..end].join("\n").trim_end().to_string())
    }
}

/// Folders with source, in the order of their names.
pub(crate) fn subfolders(root: &Path) -> Vec<String> {
    const OTHERS: &str = "node_modules vendor target dist build venv";
    let entries = std::fs::read_dir(root).into_iter().flatten();
    let folders = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok());
    let mut names: Vec<String> = folders
        .filter(|n| !n.starts_with('.') && !listed(OTHERS, n))
        .collect();
    names.sort();
    names
}

/// In a script `eslint` is found in `node_modules`. Elsewhere it needs a start in front.
fn startable(manager: &str, command: &str) -> String {
    const PACKAGES: &str = "\
        prettier eslint biome oxlint stylelint xo standard jest vitest playwright markdownlint-cli2 cross-env";
    if !listed(PACKAGES, command.split(' ').next().unwrap_or("")) {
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
