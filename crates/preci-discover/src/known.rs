//! What runs without asking. This is the only place that decides it.
//!
//! A step runs unasked only when all of its text matches one small grammar:
//!
//! * a line is one call, or several joined with `&&`. No other part of a shell is in it;
//! * a call is a tool of [`TOOLS`] with options that stand in its own row, a script of one
//!   `package.json` whose text is such a line again, or a plain install of what a lock file has.
//!
//! Every function here answers `Some` only at the end of a complete match. Whatever it doesn't
//! understand is `None`, and preci asks a person before it runs that.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use preci_core::config::CheckDef;
use preci_core::git::Repo;
use serde_json::Value;

use crate::verdict::{has, listed};
use crate::{files, needs, text_of};

mod tools;
use tools::{BUILDS, Kind, Rest, TOOLS, Tool};

/// How deep scripts may start each other.
const MOST_DEEP: usize = 10;
/// Folders that are opened to find every `package.json`.
const MOST_FOLDERS: usize = 20_000;

/// The calls of a check, down to the tools. `None` when a part of it is not known.
pub(crate) fn check(root: &Path, def: &CheckDef) -> Option<Vec<String>> {
    if !def.shell && def.run.iter().any(|w| w.contains(char::is_whitespace)) {
        return None;
    }
    let dir = def.cwd.as_ref().map(|d| d.to_str().ok_or(()));
    let dir = dir.transpose().ok()?;
    def.env.iter().all(|(n, v)| variable(n, v)).then_some(())?;
    step(root, dir, &def.run.join(" "))
}

/// The same for the text of a step that starts in `dir`. Each of its lines is one of the grammar.
pub(crate) fn step(root: &Path, dir: Option<&str>, text: &str) -> Option<Vec<String>> {
    let folder = enter("", dir.unwrap_or("."))?;
    let mut reader = reader(root);
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let mut lines: Vec<&str> = lines.by_ref().collect();
    // With these the shell stops at the first line that fails.
    let options = "set -e|set -eo pipefail|set -euo pipefail";
    if options.split('|').any(|o| lines.first() == Some(&o)) {
        lines.remove(0);
    }
    for line in lines {
        reader.line(&folder, line, &[])?;
    }
    (!reader.calls.is_empty()).then_some(reader.calls)
}

/// The calls of a command that a person started, when it may start a second time after it ran out of
/// memory: whatever runs unasked, and also the plain builds of [`BUILDS`]. `folder` is the one that
/// it starts in, seen from `root`.
pub(crate) fn again(root: &Path, folder: &str, words: &[&str]) -> Option<Vec<String>> {
    let mut reader = Reader {
        builds: true,
        ..reader(root)
    };
    reader.call(folder, words)?;
    (!reader.calls.is_empty()).then_some(reader.calls)
}

/// Whether a variable that the workflow sets is known to change nothing but how a tool prints, how
/// fast it is, or that it runs in CI.
pub(crate) fn variable(name: &str, value: &str) -> bool {
    const PLAIN: &str = "\
        CI FORCE_COLOR NO_COLOR CLICOLOR CLICOLOR_FORCE COLUMNS TERM TZ LANG LC_ALL CARGO_TERM_COLOR \
        CARGO_TERM_VERBOSE CARGO_INCREMENTAL CARGO_NET_RETRY CARGO_NET_GIT_FETCH_WITH_CLI \
        CARGO_PROFILE_DEV_DEBUG CARGO_PROFILE_TEST_DEBUG RUST_BACKTRACE RUST_LIB_BACKTRACE \
        RUSTUP_MAX_RETRIES PYTHONUNBUFFERED PYTHONDONTWRITEBYTECODE PYTHONUTF8 PYTHONHASHSEED \
        PIP_DISABLE_PIP_VERSION_CHECK UV_FROZEN UV_LOCKED CGO_ENABLED \
        NEXT_TELEMETRY_DISABLED TURBO_TELEMETRY_DISABLED ASTRO_TELEMETRY_DISABLED \
        NUXT_TELEMETRY_DISABLED DOTNET_CLI_TELEMETRY_OPTOUT DOTNET_NOLOGO \
        DOTNET_SKIP_FIRST_TIME_EXPERIENCE DO_NOT_TRACK HUSKY SKIP_ENV_VALIDATION \
        PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD PUPPETEER_SKIP_DOWNLOAD CYPRESS_INSTALL_BINARY";
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-.:/".contains(c);
    match name {
        "NODE_ENV" | "BABEL_ENV" => listed("test development", value),
        "RUSTFLAGS" | "RUSTDOCFLAGS" => listed("-Dwarnings", &value.replace("-D ", "-D")),
        "NODE_OPTIONS" => {
            let size = ["--max-old-space-size=", "--max_old_space_size="];
            let size = size.iter().find_map(|o| value.strip_prefix(o));
            size.is_some_and(|n| n.parse::<u32>().is_ok())
        }
        _ => listed(PLAIN, name) && value.chars().all(plain) && !value.contains(".."),
    }
}

/// The folder `to` inside of the repo, seen from `from`. It never goes up.
pub(crate) fn enter(from: &str, to: &str) -> Option<String> {
    let mut parts: Vec<&str> = from.split('/').filter(|p| !p.is_empty()).collect();
    if to.is_empty()
        || to.starts_with(['/', '-'])
        || !to.chars().all(is_plain)
        || to.contains([':', '*'])
    {
        return None;
    }
    for part in to.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

pub(crate) fn file_in(folder: &str, file: &str) -> String {
    match folder {
        "" => file.to_string(),
        _ => format!("{folder}/{file}"),
    }
}

/// What may stand in a word without quotes. The shell of every system reads these the same way.
fn is_plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-_./:=@,+*".contains(c)
}

/// The calls of a line and their words. Both a shell and `cmd` have to read it the same way.
fn split(line: &str) -> Option<Vec<Vec<String>>> {
    let mut calls = vec![vec![]];
    let mut chars = line.chars().peekable();
    while let Some(first) = chars.next() {
        match first {
            ' ' => continue,
            '&' => {
                (chars.next() == Some('&') && !calls.last()?.is_empty()).then_some(())?;
                calls.push(vec![]);
                continue;
            }
            _ => {}
        }
        let mut word = String::new();
        let mut next = Some(first);
        while let Some(c) = next {
            match c {
                // `cmd` doesn't know `'`, so to it a space in there ends the word.
                '"' | '\'' if word.is_empty() || word.ends_with('=') => {
                    loop {
                        match chars.next()? {
                            end if end == c => break,
                            ' ' if c == '"' => word.push(' '),
                            inner if is_plain(inner) || "{}()[]?!".contains(inner) => {
                                word.push(inner);
                            }
                            _ => return None,
                        }
                    }
                    matches!(chars.peek(), None | Some(' ')).then_some(())?;
                    break;
                }
                // The names of files could then be read as options.
                '*' if word.is_empty() => return None,
                c if is_plain(c) => word.push(c),
                _ => return None,
            }
            next = chars.next_if(|c| !" &".contains(*c));
        }
        (!word.is_empty()).then_some(())?;
        calls.last_mut()?.push(word);
    }
    calls.iter().all(|c| !c.is_empty()).then_some(calls)
}

/// Every `package.json` with its folder.
pub(crate) type Packages = Vec<(String, Value)>;

/// What lies in the folders of the repo.
pub(crate) struct Walked {
    pub packages: Packages,
    /// Every `package.json` is in `packages`.
    readable: bool,
    /// Other files that can say which database the project uses.
    pub sources: Vec<String>,
    /// The settings of linters that read one in each folder.
    settings: Vec<String>,
    /// Nothing was left out.
    pub all: bool,
}

impl Walked {
    fn new() -> Walked {
        Walked {
            packages: vec![],
            readable: true,
            sources: vec![],
            settings: vec![],
            all: true,
        }
    }
}

fn in_each_folder(name: &str) -> bool {
    let starts = [".markdownlint-cli2.", ".stylelintrc", "stylelint.config."];
    starts.iter().any(|s| name.starts_with(s))
}

/// Opens each of these folders. The answer has the folders in them, too.
fn open_all(root: &Path, folders: &[String]) -> (Walked, Vec<String>) {
    let mut out = Walked::new();
    let mut below = vec![];
    for folder in folders {
        let (entries, all) = files::entries(root, folder);
        out.all &= all;
        for entry in entries {
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) => {
                    files::note(folder, e);
                    out.all = false;
                    continue;
                }
            };
            // A link may lead to a package that is somewhere else.
            if kind.is_symlink() && entry.path().join("package.json").exists() {
                out.readable = false;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name == "package.json" {
                match reader(root).package_json(folder) {
                    Some(package) => out.packages.push((folder.clone(), package)),
                    None => out.readable = false,
                }
            } else if kind.is_dir() {
                // What cargo builds is in a folder of its own.
                let built = name == "target" && reader(root).is_file(folder, "Cargo.toml");
                if !listed("node_modules .git", &name) && !built {
                    below.push(file_in(folder, &name));
                }
            } else if crate::database::is_a_source(&name) {
                out.sources.push(file_in(folder, &name));
            } else if in_each_folder(&name) {
                out.settings.push(file_in(folder, &name));
            }
        }
    }
    (out, below)
}

/// What one discovery has read. A workspace has hundreds of packages, and a lock file is big.
#[derive(Default)]
struct Cache {
    root: PathBuf,
    walked: Option<Rc<Walked>>,
    /// The names in the lock files of a folder.
    locked: HashMap<String, Rc<HashSet<String>>>,
    /// Files that git was asked about, and whether it has them.
    tracked: HashMap<String, bool>,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
}

fn cached<T>(root: &Path, with: impl FnOnce(&mut Cache) -> T) -> T {
    CACHE.with_borrow_mut(|cache| {
        if cache.root != root {
            *cache = Cache {
                root: root.to_path_buf(),
                ..Cache::default()
            };
        }
        with(cache)
    })
}

pub(crate) fn walked(root: &Path) -> Rc<Walked> {
    reader(root).walked()
}

fn reader(root: &Path) -> Reader<'_> {
    Reader {
        root,
        deep: 0,
        builds: false,
        calls: vec![],
    }
}

/// Has to be called before files that may have changed are read again.
pub(crate) fn forget() {
    CACHE.take();
}

struct Reader<'r> {
    root: &'r Path,
    deep: usize,
    /// The rows of [`BUILDS`] count too.
    builds: bool,
    calls: Vec<String>,
}

impl Reader<'_> {
    fn is_file(&self, folder: &str, file: &str) -> bool {
        self.root.join(file_in(folder, file)).is_file()
    }

    fn text(&self, folder: &str, file: &str) -> Option<String> {
        text_of(self.root, &file_in(folder, file))
    }

    /// One line. `more` are the words that a package manager puts behind the last call.
    fn line(&mut self, folder: &str, line: &str, more: &[&str]) -> Option<()> {
        self.deep += 1;
        (self.deep <= MOST_DEEP).then_some(())?;
        let calls = split(line)?;
        for (i, call) in calls.iter().enumerate() {
            let mut words: Vec<&str> = call.iter().map(String::as_str).collect();
            if i + 1 == calls.len() && !more.is_empty() {
                let manager = listed("npm pnpm yarn bun", words[0]);
                if manager && !words.contains(&"--") {
                    words.push("--");
                }
                words.extend(more);
            }
            self.call(folder, &words)?;
        }
        self.deep -= 1;
        Some(())
    }

    fn call(&mut self, folder: &str, words: &[&str]) -> Option<()> {
        match self.behind_variables(folder, words)? {
            [wrapper @ ("c8" | "nyc"), args @ ..] => self.with_coverage(folder, wrapper, args),
            [manager @ ("npm" | "pnpm" | "yarn" | "bun"), args @ ..] => {
                self.manager(folder, manager, args)
            }
            ["npx" | "pnpx" | "bunx", args @ ..] => self.package(folder, args),
            ["uv", "sync", args @ ..] => {
                let known =
                    "--frozen --locked --all-extras --all-groups --all-packages --dev --no-dev";
                self.is_file(folder, "uv.lock").then_some(())?;
                self.install(&[&["uv", "sync"], args].concat(), args, known)
            }
            words @ (["go", "mod", "download"]
            | ["cargo", "fetch"]
            | ["cargo", "fetch", "--locked"]) => self.install(words, &[], ""),
            ["uv", "run", args @ ..] => {
                let flags =
                    "--frozen --locked --no-sync --all-extras --all-groups --all-packages --dev";
                let args = behind(args, flags, "--extra --group --package")?;
                self.python(folder, args, &["uv.lock"])
            }
            ["poetry", "run", args @ ..] => self.python(folder, args, &["poetry.lock"]),
            ["python" | "python3", "-m", args @ ..] => self.module(folder, args),
            ["coverage", "run", args @ ..] => {
                let args = behind(
                    args,
                    "--branch -p --parallel-mode",
                    "--source --omit --rcfile",
                )?;
                let ["-m", args @ ..] = args else { return None };
                self.module(folder, args)
            }
            ["bundle", "exec", call @ ..] => {
                let tool = call.first()?;
                let gem = match *tool {
                    "erblint" => "erb_lint",
                    tool => tool,
                };
                let lock = self.text(folder, "Gemfile.lock")?;
                let gem = format!("    {gem} (");
                lock.lines().any(|l| l.starts_with(&gem)).then_some(())?;
                self.tool(folder, call, Kind::Ruby)
            }
            [program, args @ ..] => {
                let installed = ["node_modules/.bin/", "./node_modules/.bin/"];
                let own = installed.iter().find_map(|dir| program.strip_prefix(dir));
                let words = [&[own.unwrap_or(program)], args].concat();
                self.tool(folder, &words, Kind::Any)
            }
            [] => None,
        }
    }

    /// The words behind `CI=1` and `cross-env NODE_ENV=test`. Only ordinary variables may stand
    /// there, and none that makes a program load something.
    fn behind_variables<'a, 'b>(
        &self,
        folder: &str,
        words: &'a [&'b str],
    ) -> Option<&'a [&'b str]> {
        let ordinary = |word: &&&str| {
            word.split_once('=').is_some_and(|(name, value)| {
                name != "NODE_OPTIONS" && !name.starts_with("PYTHON") && variable(name, value)
            })
        };
        let behind = |words: &'a [&'b str]| &words[words.iter().take_while(ordinary).count()..];
        match behind(words) {
            ["cross-env", rest @ ..] => {
                self.is_locked_program(folder, "cross-env")?;
                Some(behind(rest))
            }
            words => Some(words),
        }
    }

    /// `c8 node --test`: a call that is known, and a report in one of the usual folders.
    fn with_coverage(&mut self, folder: &str, wrapper: &str, args: &[&str]) -> Option<()> {
        self.is_locked_program(folder, wrapper)?;
        let tool = tools::WRAPPERS.iter().find(|t| t.call == wrapper)?;
        for folder in up(folder) {
            let has = |file: &&str| self.root.join(file_in(&folder, file)).exists();
            if tools::COVERAGE_IN_CODE.iter().any(has) {
                return None;
            }
            for file in tools::COVERAGE_SETTINGS.iter().filter(|f| has(f)) {
                let all: Value = serde_json::from_str(&self.text(&folder, file)?).ok()?;
                tool.has_plain_settings(&all).then_some(())?;
            }
            if has(&"package.json") {
                let package = self.package_json(&folder)?;
                let mut own = ["c8", "nyc"].iter().filter_map(|key| package.get(key));
                own.all(|all| tool.has_plain_settings(all)).then_some(())?;
            }
        }
        let inner = behind(args, tool.flags, tool.valued)?;
        let own = &args[..args.len() - inner.len()];
        let report = |file: &str| self.is_report(folder, file);
        tool.options(own, tool.flags, tool.valued, &report)?;
        self.call(folder, inner)
    }

    /// The lock file has the package of this name, and nothing in the repo stands in for it.
    fn is_locked_program(&self, folder: &str, name: &str) -> Option<()> {
        self.is_no_file(folder, name)?;
        self.is_the_real_one(name)?;
        self.locked(folder, name).then_some(())
    }

    /// `cmd` takes a program of this folder before the one that is installed.
    fn is_no_file(&self, folder: &str, name: &str) -> Option<()> {
        let ends = [
            "", ".exe", ".cmd", ".bat", ".com", ".js", ".vbs", ".wsf", ".ps1",
        ];
        let own = |end: &&str| self.is_file(folder, &format!("{name}{end}"));
        (!ends.iter().any(own)).then_some(())
    }

    /// Every option has to be in the row of the tool.
    fn tool(&mut self, folder: &str, words: &[&str], kind: Kind) -> Option<()> {
        let fits = |t: &&Tool| {
            (kind == Kind::Any || t.kind == kind)
                && t.call.split(' ').count() <= words.len()
                && t.call.split(' ').zip(words).all(|(a, b)| a == *b)
        };
        if !words[0].contains('/') {
            self.is_no_file(folder, words[0])?;
        }
        if TOOLS
            .iter()
            .any(|t| t.kind == Kind::Js && t.call.split(' ').next() == Some(words[0]))
        {
            self.is_the_real_one(words[0])?;
        }
        self.changes_nothing(folder, words)?;
        let takes = |tools: &'static [Tool]| {
            let tool = tools.iter().filter(fits).max_by_key(|t| t.call.len())?;
            let report = |file: &str| self.is_report(folder, file);
            tool.takes(&words[tool.call.split(' ').count()..], &report)
        };
        takes(TOOLS).or_else(|| takes(BUILDS).filter(|()| self.builds))?;
        self.calls.push(words.join(" "));
        Some(())
    }

    /// `coverage.out`: a name without a folder, for a file that git doesn't have. Nothing is lost
    /// when a test run writes it: it isn't there yet, or an earlier run wrote it.
    fn is_report(&self, folder: &str, file: &str) -> bool {
        const ENDS: [&str; 7] = [".out", ".xml", ".json", ".txt", ".info", ".lcov", ".cov"];
        // Tools read these, so a new one would change what runs.
        const READ: &str = "package.json package-lock.json tsconfig.json jsconfig.json composer.json deno.json \
            nx.json turbo.json lerna.json biome.json global.json pom.xml requirements.txt";
        let file = file.strip_prefix("./").unwrap_or(file);
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        let report = !file.starts_with('.') && ENDS.iter().any(|end| file.ends_with(end));
        (report || file == ".eslintcache")
            && file.chars().all(plain)
            && !listed(READ, &file.to_ascii_lowercase())
            && was_written_by_a_run(self.root, &file_in(folder, file))
            && !self.is_tracked(&file_in(folder, file))
    }

    /// Whether git has this file, also when it is gone from the disk. Yes when git can't tell.
    fn is_tracked(&self, file: &str) -> bool {
        if let Some(known) = cached(self.root, |c| c.tracked.get(file).copied()) {
            return known;
        }
        let ask = || -> std::io::Result<bool> {
            use std::io::Error;
            let Some(repo) = Repo::discover(self.root).map_err(Error::other)? else {
                return Ok(true);
            };
            let same = self.root.canonicalize()? == repo.root.canonicalize()?;
            let path = format!(":(top,literal,icase){file}");
            let found = repo.look(&["ls-files", "-z", "--", &path]);
            Ok(!same || !found.map_err(Error::other)?.is_empty())
        };
        let tracked = ask().unwrap_or_else(|e| {
            files::note("", e);
            true
        });
        cached(self.root, |c| c.tracked.insert(file.to_string(), tracked));
        tracked
    }

    /// No package of the repo has a program of this name, and none is installed under it.
    fn is_the_real_one(&self, tool: &str) -> Option<()> {
        let package = package_of(tool).map_or(tool, |(_, package)| package);
        let stands_in = |(_, json): &(String, Value)| {
            let name = json.get("name").and_then(Value::as_str).unwrap_or("");
            let program = match json.get("bin") {
                Some(Value::Object(all)) => all.contains_key(tool),
                Some(_) => name.rsplit('/').next() == Some(tool),
                None => false,
            };
            let lists = ["dependencies", "devDependencies", "optionalDependencies"];
            let versions = lists
                .iter()
                .filter_map(|l| json.get(l)?.get(package)?.as_str());
            let local = [
                "npm:",
                "file:",
                "link:",
                "portal:",
                "git",
                "http",
                "workspace:",
            ];
            let mut versions = versions.filter(|v| local.iter().any(|l| v.starts_with(l)));
            program || versions.next().is_some()
        };
        let there = &self.walked().packages;
        (!there.iter().any(stands_in)).then_some(())
    }

    /// The settings of some tools can make them repair files, or start other commands. A file that
    /// takes its settings from another one is not known, and neither is one that is code.
    fn changes_nothing(&self, folder: &str, words: &[&str]) -> Option<()> {
        const RUFF: &str = "ruff.toml .ruff.toml pyproject.toml";
        const GOLANGCI: &str = ".golangci.yml .golangci.yaml .golangci.toml .golangci.json";
        let (files, keys, all) = match words[0] {
            "ruff" => (RUFF, "fix fix-only extend", false),
            "golangci-lint" => (GOLANGCI, "fix", false),
            "codespell" => (
                "setup.cfg .codespellrc pyproject.toml",
                "write-changes interactive",
                false,
            ),
            "stylelint" | "markdownlint-cli2" => ("package.json", "fix", true),
            "standardrb" => (".standard.yml", "fix", false),
            // The options of every call can stand in a file.
            "rubocop" => {
                let there = |f: &String| self.root.join(file_in(f, ".rubocop")).exists();
                return (!up(folder).iter().any(there)).then_some(());
            }
            // `[alias]` can give another meaning to what is no command of cargo itself.
            "cargo" => {
                let alias = |f: &String| {
                    let files = [".cargo/config.toml", ".cargo/config"];
                    let mut texts = files.iter().filter_map(|c| self.text(f, c));
                    texts.any(|t| t.contains("alias"))
                };
                return (!up(folder).iter().any(alias)).then_some(());
            }
            _ => return Some(()),
        };
        let mut read: Vec<String> = vec![];
        for folder in up(folder) {
            read.extend(files.split_whitespace().map(|f| file_in(&folder, f)));
        }
        if all {
            let walked = self.walked();
            let own = |f: &&String| match words[0] {
                "stylelint" => f.contains("stylelint"),
                _ => f.contains("markdownlint"),
            };
            walked.all.then_some(())?;
            read.extend(walked.settings.iter().filter(own).cloned());
        }
        read.retain(|f| self.root.join(f).exists());
        for (i, word) in words.iter().enumerate() {
            let (option, value) = match word.split_once('=') {
                Some((option, value)) => (option, Some(value)),
                None => (*word, None),
            };
            if listed("--config -c --toml", option) {
                let file = value.or(words.get(i + 1).copied())?;
                let data = [".toml", ".yml", ".yaml", ".json", ".jsonc", ".cfg", "rc"];
                (!file.contains('=') && data.iter().any(|end| file.ends_with(end))).then_some(())?;
                read.push(enter(folder, file)?);
            }
        }
        let fine = |file: &String| {
            let text = self.text("", file);
            // There a script can be called `fix`, too.
            let on = if file.ends_with("package.json") {
                "true"
            } else {
                ""
            };
            text.is_some_and(|text| !keys.split(' ').any(|key| turns_on(&text, key, on)))
        };
        read.iter().all(fine).then_some(())
    }

    /// Only what the lock file has, and exactly as it stands there.
    fn install(&mut self, words: &[&str], args: &[&str], known: &str) -> Option<()> {
        args.iter().all(|a| listed(known, a)).then_some(())?;
        self.calls.push(words.join(" "));
        Some(())
    }

    /// `python -m pytest`
    fn module(&mut self, folder: &str, words: &[&str]) -> Option<()> {
        let name = words.first()?;
        let own = file_in(folder, name);
        if self.is_file(folder, &format!("{name}.py")) || self.root.join(own).is_dir() {
            return None;
        }
        self.tool(folder, words, Kind::Python)
    }

    /// `uv run pytest`: the lock file has the tool, and the project has no command of that name.
    fn python(&mut self, folder: &str, words: &[&str], locks: &[&str]) -> Option<()> {
        let (words, module) = match words {
            ["python" | "python3", "-m", rest @ ..] => (rest, true),
            words => (words, false),
        };
        let name = words.first()?;
        if *name != "unittest" {
            let has = |folder: &str, lock: &&str| {
                let text = self.text(folder, lock);
                text.is_some_and(|t| is_from_pypi(&t, name))
            };
            let there = locks.iter().any(|l| has(folder, l) || has("", l));
            there.then_some(())?;
        }
        let project = self.text(folder, "pyproject.toml")?;
        let mut scripts = false;
        for line in project.lines().map(str::trim) {
            if line.starts_with('[') {
                // `[tool.uv.sources]` can take the tool from a folder.
                scripts = line.contains("scripts") || line.contains("tool.uv.sources");
                if line.contains(&format!("sources.{name}")) {
                    return None;
                }
            }
            let own = line.trim_start_matches('"').starts_with(name);
            if (scripts && own)
                || line.starts_with("scripts")
                || line.starts_with("sources")
                || line.contains(".scripts") && line.contains('=')
            {
                return None;
            }
        }
        match module {
            true => self.module(folder, words),
            false if words.starts_with(&["coverage", "run"]) => self.call(folder, words),
            false => self.tool(folder, words, Kind::Python),
        }
    }

    /// `npx jest`: exactly the name of a package that the lock file has, or it would get another one.
    fn package(&mut self, folder: &str, args: &[&str]) -> Option<()> {
        let (name, args) = args.split_first()?;
        let (tool, package) = package_of(name)?;
        (package == *name && self.locked(folder, package)).then_some(())?;
        self.settings(folder)?;
        self.tool(folder, &[&[tool], args].concat(), Kind::Js)
    }

    /// The tool as the packages of the project have it: `pnpm exec tsc`. Nothing is loaded.
    fn installed(&mut self, folder: &str, args: &[&str]) -> Option<()> {
        let (name, _) = args.split_first()?;
        let (tool, package) = package_of(name)?;
        (tool == *name && self.locked(folder, package)).then_some(())?;
        self.tool(folder, args, Kind::Js)
    }

    fn locked(&self, folder: &str, package: &str) -> bool {
        let has = |folder: &str| {
            let of = |c: &mut Cache| c.locked.get(folder).cloned();
            let names = cached(self.root, of).unwrap_or_else(|| {
                let names = Rc::new(self.names_in_locks(folder));
                let put = |c: &mut Cache| c.locked.insert(folder.to_string(), names.clone());
                cached(self.root, put);
                names
            });
            names.contains(package)
        };
        has(folder) || has("")
    }

    /// The packages that the lock files of a folder have under their own names. An alias, such as
    /// `jest@npm:other@1`, is none.
    fn names_in_locks(&self, folder: &str) -> HashSet<String> {
        // It may be bigger than anything else that is read.
        let read = |file: &str| files::text(self.root, &file_in(folder, file), None);
        let mut out = HashSet::new();
        for file in ["package-lock.json", "npm-shrinkwrap.json"] {
            let lock = read(file);
            let lock = lock.and_then(|t| serde_json::from_str::<Value>(&t).ok());
            let packages = lock.as_ref().and_then(|l| l.get("packages"));
            for (place, entry) in packages.and_then(Value::as_object).into_iter().flatten() {
                let Some(name) = place.strip_prefix("node_modules/") else {
                    continue;
                };
                let from = entry.get("resolved").and_then(Value::as_str);
                let own = from.is_none_or(|f| f.contains(&format!("/{name}/-/")));
                if own && entry.get("name").is_none() && entry.get("link").is_none() {
                    out.insert(name.to_string());
                }
            }
        }
        for (file, mark) in [
            ("pnpm-lock.yaml", ""),
            ("yarn.lock", "npm:"),
            ("bun.lock", ""),
        ] {
            for line in read(file).unwrap_or_default().lines() {
                let mut line = line.trim_start().trim_start_matches(['"', '\'', '/']);
                if file == "bun.lock" {
                    // `"jest": ["jest@30.0.0", ...`
                    let Some((name, rest)) = line.split_once("\": [\"") else {
                        continue;
                    };
                    if !rest.starts_with(&format!("{name}@")) {
                        continue;
                    }
                    line = rest;
                }
                let at = line.char_indices().skip(1).find(|(_, c)| *c == '@');
                let Some((at, _)) = at else { continue };
                let version = &line[at + 1..];
                let version = version.strip_prefix(mark).unwrap_or(version);
                if version.starts_with(|c: char| c.is_ascii_digit() || "^~<>=*".contains(c)) {
                    out.insert(line[..at].to_string());
                }
            }
        }
        out
    }

    /// `npm`, `pnpm`, `yarn` and `bun`: a script, a tool of the project, or a plain install.
    fn manager(&mut self, folder: &str, manager: &str, args: &[&str]) -> Option<()> {
        let end = args.iter().position(|a| *a == "--").unwrap_or(args.len());
        let (own, more) = (&args[..end], args.get(end + 1..).unwrap_or(&[]));
        let mut folder = folder.to_string();
        let mut rest = vec![];
        let mut moved = false;
        let mut words = own.iter().copied();
        while let Some(word) = words.next() {
            // Behind the script the words are its own, but npm looks for its options everywhere.
            if !rest.is_empty() && manager != "npm" {
                rest.push(word);
                continue;
            }
            let (option, value) = match word.split_once('=') {
                Some((option, value)) => (option, Some(value)),
                None => (word, None),
            };
            let place = match (manager, option) {
                ("npm", "--prefix") | ("pnpm", "-C" | "--dir") | ("yarn" | "bun", "--cwd") => {
                    let to = value.or_else(|| words.next())?;
                    Some(enter(&folder, to)?)
                }
                ("npm", "-w" | "--workspace") | ("pnpm", "-F" | "--filter") => {
                    let name = value.or_else(|| words.next())?;
                    Some(self.workspace(name, manager == "npm")?)
                }
                ("yarn", "workspace") => Some(self.workspace(words.next()?, false)?),
                _ => None,
            };
            match place {
                // Several of them could mean several packages.
                Some(_) if moved => return None,
                Some(place) => {
                    moved = true;
                    folder = place;
                }
                None if ["-s", "--silent", "--if-present"].contains(&word) => {}
                None => rest.push(word),
            }
        }
        self.is_file(&folder, "package.json").then_some(())?;
        self.settings(&folder)?;
        const NO_NOISE: &str = "--no-audit --no-fund --prefer-offline --ignore-scripts";
        let plain = match (manager, &rest[..]) {
            ("npm", ["ci", args @ ..]) => args.iter().all(|a| listed(NO_NOISE, a)),
            ("pnpm", ["install" | "i", args @ ..]) | ("bun", ["install", args @ ..]) => {
                args == ["--frozen-lockfile"]
            }
            ("yarn", ["install", args @ ..]) => {
                args == ["--frozen-lockfile"] || args == ["--immutable"]
            }
            _ => false,
        };
        if plain {
            (more.is_empty() && self.no_package_acts_on_install()).then_some(())?;
            let words = [&[manager], &rest[..]].concat();
            return self.install(&words, &[], "");
        }
        let all = |args: &[&'_ str]| -> Vec<String> {
            args.iter().chain(more).map(|w| (*w).to_string()).collect()
        };
        match (manager, &rest[..]) {
            ("bun", ["test", args @ ..]) => {
                let args = all(args);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                self.tool(&folder, &[&["bun", "test"], &args[..]].concat(), Kind::Js)
            }
            ("npm", ["exec", args @ ..]) | (_, ["dlx", args @ ..]) | ("bun", ["x", args @ ..]) => {
                let args = all(args);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                self.package(&folder, &args)
            }
            ("pnpm" | "yarn", ["exec", args @ ..]) => {
                let args = all(args);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                self.installed(&folder, &args)
            }
            (_, ["run" | "run-script", script, args @ ..]) | (_, [script @ "test", args @ ..]) => {
                // npm would take them for itself.
                (manager != "npm" || args.is_empty()).then_some(())?;
                let args = all(args);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                self.script_or_tool(&folder, manager, script, &args)
            }
            ("pnpm" | "yarn" | "bun", [script, args @ ..])
                if !crate::verdict::is_own_command(script) && !script.starts_with('-') =>
            {
                let args = all(args);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                self.script_or_tool(&folder, manager, script, &args)
            }
            _ => None,
        }
    }

    fn script_or_tool(
        &mut self,
        folder: &str,
        manager: &str,
        name: &str,
        more: &[&str],
    ) -> Option<()> {
        let package = self.package_json(folder)?;
        let script = |name: &str| package.get("scripts").and_then(|s| s.get(name));
        if script(name).is_none() {
            (manager != "npm").then_some(())?;
            return self.installed(folder, &[&[name], more].concat());
        }
        // It may start a program that needs the running app.
        (!needs::names_the_app(name)).then_some(())?;
        for (part, more) in [
            (format!("pre{name}"), &[][..]),
            (name.to_string(), more),
            (format!("post{name}"), &[]),
        ] {
            if let Some(text) = script(&part) {
                self.line(folder, text.as_str()?, more)?;
            }
        }
        Some(())
    }

    fn package_json(&self, folder: &str) -> Option<Value> {
        serde_json::from_str(&self.text(folder, "package.json")?).ok()
    }

    /// The folder of the only package of this name. Every other way to choose packages is unknown.
    /// npm also takes a folder, and then every package below it too. pnpm takes `@a/web` for `web`.
    fn workspace(&self, name: &str, folders: bool) -> Option<String> {
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_@/.".contains(c);
        let exact = name.starts_with(|c: char| c == '@' || c.is_ascii_alphanumeric())
            && !name.ends_with('.')
            && name.chars().all(plain);
        exact.then_some(())?;
        let packages = self.packages()?;
        let mut meant = packages.packages.iter().filter(|(folder, package)| {
            let own = package.get("name").and_then(Value::as_str).unwrap_or("");
            let below = folder
                .strip_prefix(name)
                .is_some_and(|f| f.is_empty() || f.starts_with('/'));
            own == name || own.rsplit('/').next() == Some(name) || (folders && below)
        });
        let (folder, package) = meant.next()?;
        let named = package.get("name").and_then(Value::as_str) == Some(name);
        let good = meant.next().is_none() && (named || (folders && folder == name));
        good.then(|| folder.clone())
    }

    /// Every `package.json` of the repo. `None` when one of them can't be read.
    fn packages(&self) -> Option<Rc<Walked>> {
        Some(self.walked()).filter(|w| w.readable && w.all)
    }

    fn walked(&self) -> Rc<Walked> {
        if let Some(there) = cached(self.root, |c| c.walked.clone()) {
            return there;
        }
        let found = Rc::new(self.walk());
        cached(self.root, |c| c.walked = Some(found.clone()));
        found
    }

    /// Opening a folder takes the time here, so several are opened at once.
    fn walk(&self) -> Walked {
        const AT_ONCE: usize = 16;
        let root = self.root;
        let mut out = Walked::new();
        let mut folders = vec![String::new()];
        let mut opened = 0;
        while !folders.is_empty() {
            opened += folders.len();
            if opened > MOST_FOLDERS {
                out.all = false;
                break;
            }
            let share = folders.len().div_ceil(AT_ONCE);
            let parts: Vec<(Walked, Vec<String>)> = std::thread::scope(|scope| {
                let start = |part| scope.spawn(move || open_all(root, part));
                let started: Vec<_> = folders.chunks(share).map(start).collect();
                let ended = started.into_iter().map(|part| part.join());
                ended
                    .map(|p| p.unwrap_or_else(|e| std::panic::resume_unwind(e)))
                    .collect()
            });
            folders = vec![];
            for (part, below) in parts {
                out.packages.extend(part.packages);
                out.sources.extend(part.sources);
                out.settings.extend(part.settings);
                out.readable &= part.readable;
                out.all &= part.all;
                folders.extend(below);
            }
        }
        out.packages.sort_by(|(a, _), (b, _)| a.cmp(b));
        out.sources.sort();
        out
    }

    fn no_package_acts_on_install(&self) -> bool {
        const EVENTS: [&str; 10] = [
            "preinstall",
            "install",
            "postinstall",
            "prepublish",
            "preprepare",
            "prepare",
            "postprepare",
            "dependencies",
            "pnpm:devPreinstall",
            "prepack",
        ];
        let acts = |(folder, package): &(String, Value)| {
            let scripts = package.get("scripts");
            EVENTS
                .iter()
                .any(|e| scripts.and_then(|s| s.get(e)).is_some())
                || self.is_file(folder, "binding.gyp")
                || self.is_file(folder, ".pnpmfile.cjs")
                || self.is_file(folder, ".pnpmfile.mjs")
        };
        self.packages()
            .is_some_and(|all| !all.packages.iter().any(acts))
    }

    /// The settings of the package managers can name another shell, or code that they load.
    fn settings(&self, folder: &str) -> Option<()> {
        for folder in up(folder) {
            for file in tools::SETTINGS_OF_MANAGERS {
                if self.root.join(file_in(&folder, file)).exists() {
                    tools::settings_are_known(file, &self.text(&folder, file)?).then_some(())?;
                }
            }
        }
        Some(())
    }
}

/// Whether a lock file of uv or poetry has this package, and from the usual registry.
fn is_from_pypi(lock: &str, name: &str) -> bool {
    let line = format!("name = \"{name}\"");
    let of_name = |block: &&str| block.lines().any(|l| l == line);
    let usual = |block: &str| {
        let from = |l: &str| l.starts_with("source = ") && !l.contains("https://pypi.org/simple");
        !block.contains("[package.source]") && !block.lines().any(from)
    };
    let mut blocks = lock.split("[[package]]").filter(of_name).peekable();
    blocks.peek().is_some() && blocks.all(usual)
}

/// The words behind options that are all known.
fn behind<'a, 'b>(mut args: &'a [&'b str], flags: &str, valued: &str) -> Option<&'a [&'b str]> {
    while let [first, rest @ ..] = args
        && first.starts_with('-')
        && *first != "-m"
    {
        args = match first.split_once('=') {
            Some((option, value)) if listed(valued, option) && is_value(value) => rest,
            None if listed(flags, first) => rest,
            None if listed(valued, first) && is_value(rest.first()?) => &rest[1..],
            _ => return None,
        };
    }
    Some(args)
}

/// `biome` and `@biomejs/biome` for either of them.
fn package_of(name: &str) -> Option<(&'static str, &'static str)> {
    const OTHERS: [(&str, &str); 5] = [
        ("tsc", "typescript"),
        ("biome", "@biomejs/biome"),
        ("markdownlint", "markdownlint-cli"),
        ("tsgo", "@typescript/native-preview"),
        ("bun", ""),
    ];
    let other = OTHERS
        .iter()
        .find(|(tool, package)| name == *tool || name == *package);
    other.copied().or_else(|| {
        let js = TOOLS.iter().filter(|t| t.kind == Kind::Js);
        let mut names = js.filter_map(|t| t.call.split(' ').next());
        names.find(|n| *n == name).map(|n| (n, n))
    })
}

/// The folder and all those above it, down from the root: ``, `a`, `a/b`.
fn up(folder: &str) -> Vec<String> {
    let parts: Vec<&str> = folder.split('/').filter(|p| !p.is_empty()).collect();
    (0..=parts.len()).map(|n| parts[..n].join("/")).collect()
}

/// Whether some line gives `key` a value that starts with `on` and isn't `false`: `fix = true`, `"fix": true`,
/// `ruff.fix = true`, `{fix: true}`. It doesn't matter whose key it is.
fn turns_on(text: &str, key: &str, on: &str) -> bool {
    let comment = |l: &&str| l.starts_with('#') || l.starts_with("//") || l.starts_with(';');
    let lines = text.lines().map(str::trim).filter(|l| !comment(l));
    lines.into_iter().any(|line| {
        line.match_indices(key).any(|(at, _)| {
            let part = |c: char| c.is_ascii_alphanumeric() || "-_$".contains(c);
            let (before, after) = (&line[..at], &line[at + key.len()..]);
            let value = after.trim_start_matches(['"', '\'', ' ', '\t']);
            let value = value.strip_prefix([':', '=']).map(str::trim);
            !before.ends_with(part)
                && !after.starts_with(part)
                && value.is_some_and(|v| v.starts_with(on) && !v.starts_with("false"))
        })
    })
}

/// Whether a path or another value stays in the repo, away from the settings of the person who works
/// here and from those of production.
fn is_value(value: &str) -> bool {
    let mut parts = value.split([':', '=', ',']);
    !value.is_empty()
        && !parts.any(needs::own_settings)
        && !has(value, "prod production staging live")
        && !value.starts_with(['-', '/'])
        && !value.contains(":/")
        && value.as_bytes().get(1) != Some(&b':')
        && !value.split(['/', '=', ':', ',']).any(|part| part == "..")
        && !["true", "false"].contains(&value)
}

/// Options that name a file or a folder that the tool writes.
const WRITES: &str = "\
    --junitxml --junit-xml --junit-path --log-junit --coverage-clover -coverprofile --cov-report \
    --out-format --cache-location --cache-dir --results-directory --report-dir --reports-dir";

/// Whether nothing is there, or a report by its first lines: Go's coverage, lcov, JUnit, Cobertura,
/// the JSON of a coverage tool or a cache.
fn was_written_by_a_run(root: &Path, file: &str) -> bool {
    match root.join(file).symlink_metadata() {
        Err(e) => {
            let missing = e.kind() == std::io::ErrorKind::NotFound;
            if !missing {
                files::note(file, e);
            }
            return missing;
        }
        Ok(there) if !there.is_file() => return false,
        Ok(_) => {}
    }
    let Some(head) = files::start(root, file, 2048) else {
        return false;
    };
    let head = String::from_utf8_lossy(&head);
    let head = head.trim_start();
    let starts = ["mode: set", "mode: count", "mode: atomic", "TN:", "SF:"];
    let xml = ["<testsuite", "<coverage"];
    starts.iter().any(|s| head.starts_with(s))
            || (head.starts_with('<') && xml.iter().any(|x| head.contains(x)))
            // The cache of ESLint.
            || head.starts_with("[{\"")
            || (head.starts_with("{\"meta\"") && head.contains("coverage"))
}

/// Something in one of the folders for what a run makes: `reports/junit.xml`. Some options take a
/// kind of report, and a place only behind it: `term-missing`, `xml:coverage/a.xml`. `report` knows
/// which files without a folder may be written.
fn is_output(option: &str, value: &str, report: &dyn Fn(&str) -> bool) -> bool {
    const FOLDERS: &str = "coverage reports test-results target dist .preci";
    let place = |path: &str| {
        let below = path.trim_start_matches("./");
        let top = below.split('/').next().unwrap_or("");
        let cache = option == "--cache-location" && below.starts_with("node_modules/.cache/");
        ((cache || listed(FOLDERS, top)) && !path.contains("..")) || report(path)
    };
    value.split(',').all(|part| match part.split_once(':') {
        _ if !listed("--cov-report --out-format", option) => place(part),
        Some((_, path)) => place(path),
        None => !part.contains(['/', '\\', '.']),
    })
}

const CODE: [&str; 14] = [
    ".js", ".cjs", ".mjs", ".jsx", ".ts", ".cts", ".mts", ".tsx", ".py", ".rb", ".php", ".sh",
    ".exs", ".lua",
];

fn is_code(value: &str) -> bool {
    CODE.iter().any(|end| value.ends_with(end))
}

/// `test/a.js`, `src/a.spec.ts`, `tests.test_a`
fn names_a_test(path: &str) -> bool {
    has(path, "test tests spec specs unit")
}

impl Tool {
    fn takes(&self, args: &[&str], report: &dyn Fn(&str) -> bool) -> Option<()> {
        // The tests of the whole app need a browser or the running app.
        if self.rest.runs_code() && needs::picks_the_app(args) {
            return None;
        }
        let end = args.iter().position(|a| *a == "--").unwrap_or(args.len());
        let (args, after) = (&args[..end], args.get(end + 1..).unwrap_or(&[]));
        // `vitest init` and `swiftlint autocorrect` are commands, and no folders.
        let with_commands = listed("vitest cspell swiftlint mocha ava tap", self.call);
        let mut words = args.iter().filter(|a| !a.starts_with('-'));
        if with_commands && words.any(|w| !w.contains(['/', '.', '*'])) {
            return None;
        }
        let asked = |w: &&str| listed(self.needs, w);
        if !self.needs.is_empty() && !args.iter().chain(after).any(asked) {
            return None;
        }
        self.options(args, self.flags, self.valued, report)?;
        let after_flags = format!("{} {}", self.after, self.needs);
        after.is_empty().then_some(()).or_else(|| {
            (!self.after.is_empty()).then_some(())?;
            self.options(after, &after_flags, self.after_valued, report)
        })
    }

    /// Whether the value is one that the tool brings itself. Any other one is a package or a file
    /// that it would load: `--reporter ./scripts/x`.
    fn has_own(&self, option: &str, value: &str) -> bool {
        let tool = self.call.split(' ').next().unwrap_or(self.call);
        let row = tools::OWN
            .iter()
            .find(|(tools, options, _)| listed(tools, tool) && listed(options, option));
        let plain = |v: &str| {
            v.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
        };
        value.split(',').all(|v| match row {
            Some((_, _, names)) => listed(names, v),
            None => !v.is_empty() && plain(v),
        })
    }

    /// Whether an option that makes this tool load files names only tests, or what it brings itself:
    /// `-p "test_*.py"`, `--standard=PSR12`.
    fn loads_nothing_else(&self, option: &str, value: &str) -> bool {
        const STANDARDS: &str = "PSR1 PSR2 PSR12 PEAR Squiz Zend Generic";
        match (self.call, option) {
            ("unittest discover", "-p" | "--pattern") => names_a_test(value),
            // `{spec,scripts}/*` names more than one place.
            ("rspec", "-P" | "--pattern") => names_a_test(value) && !value.contains(['{', ',']),
            // `error::scripts.x.W` imports `scripts.x`.
            ("pytest", "-W") => !value.contains('.'),
            ("vendor/bin/phpcs", "--standard") => {
                let own = [
                    "phpcs.xml",
                    "phpcs.xml.dist",
                    ".phpcs.xml",
                    ".phpcs.xml.dist",
                ];
                own.contains(&value) || value.split(',').all(|v| listed(STANDARDS, v))
            }
            _ => true,
        }
    }

    /// The settings of `c8` and `nyc`. `require` and `extends` load code.
    fn has_plain_settings(&self, all: &Value) -> bool {
        const KNOWN: &str = "\
            all cache check-coverage lines branches functions statements include exclude extension per-file \
            skip-full exclude-node-modules exclude-after-remap clean src allowExternal watermarks";
        let texts = |value: &Value| -> Option<Vec<String>> {
            let list = match value {
                Value::Array(list) => list.clone(),
                one => vec![one.clone()],
            };
            list.iter().map(|v| Some(v.as_str()?.to_string())).collect()
        };
        let known = |(key, value): (&String, &Value)| match key.as_str() {
            "reporter" => {
                texts(value).is_some_and(|t| t.iter().all(|r| self.has_own("--reporter", r)))
            }
            "report-dir" | "reports-dir" => {
                texts(value).is_some_and(|t| t.iter().all(|d| is_output(key, d, &|_| false)))
            }
            key => listed(KNOWN, key),
        };
        all.as_object().is_some_and(|all| all.iter().all(known))
    }

    fn options(
        &self,
        args: &[&str],
        flags: &str,
        valued: &str,
        report: &dyn Fn(&str) -> bool,
    ) -> Option<()> {
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if !arg.starts_with('-') {
                self.rest.takes(arg).then_some(())?;
                continue;
            }
            if listed(flags, arg) || listed(self.needs, arg) {
                continue;
            }
            let (option, value) = match arg.split_once('=') {
                Some((option, value)) => (option, value),
                None => (*arg, *args.next()?),
            };
            // A file with code is only known as the settings of the tool.
            let file = value.rsplit('/').next().unwrap_or(value);
            let settings = has(file, "config") || file.contains("rc.");
            // `--ext .js,.ts` names no file.
            let endings = option == "--ext" && !value.contains('/');
            let good = listed(valued, option) && is_value(value);
            let good = good && (settings || endings || !is_code(value));
            let good = good && (!listed(WRITES, option) || is_output(option, value, report));
            let good = good && (!listed(tools::NAMED, option) || self.has_own(option, value));
            let good = good && self.loads_nothing_else(option, value);
            good.then_some(())?;
        }
        Some(())
    }
}

impl Rest {
    fn runs_code(self) -> bool {
        matches!(self, Rest::Collects | Rest::Loads)
    }

    fn takes(self, word: &str) -> bool {
        is_value(word)
            && match self {
                Rest::None => false,
                Rest::Reads => true,
                Rest::Go => word == "." || word.starts_with("./"),
                // `scripts/x.py::main`
                Rest::Collects => {
                    let file = word.split("::").next().unwrap_or(word);
                    !is_code(file) || names_a_test(file)
                }
                Rest::Loads => names_a_test(word),
            }
    }
}
