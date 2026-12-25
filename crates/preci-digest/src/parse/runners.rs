//! Tools that run the scripts of many packages and mix their output, with the package in front of
//! each line: turbo (`@m/api:test: `), pnpm (`packages/api test: `), nx and lerna (`@m/api: `).
//! nx can also print one package after the other, under a line `> nx run @m/api:test`, and lerna,
//! which uses nx, under `> @m/api:test`.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use preci_core::report::Failure;
use regex::Regex;

use super::Cx;

/// How deep in the repo a package is looked for.
const DEPTH: usize = 3;
/// How many files of a package are looked for in its folder.
const MAX_LOOKS: usize = 500;

fn pattern(p: &str) -> Regex {
    Regex::new(p).expect("valid regex")
}

static TURBO: LazyLock<Regex> = LazyLock::new(|| pattern(r"^([^\s:#]+)[:#]\S+?:(?: (.*))?$"));
static PNPM: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(\S+) [^\s:$]\S*?[:$](?: (.*))?$"));
static NAMED: LazyLock<Regex> = LazyLock::new(|| pattern(r"^([@\w][\w@./-]*):(?: (.*))?$"));
static NX_TASK: LazyLock<Regex> = LazyLock::new(|| pattern(r"^> (nx run )?([^\s:]+):\S"));

/// The lines of one package, or those that belong to none.
pub(super) struct Part<'a> {
    /// The package, or nothing.
    pub name: &'a str,
    /// The package's folder, seen from the folder the check ran in.
    dir: Option<String>,
    root: Option<&'a Path>,
    /// Files that were looked for in the folder, and whether they are there.
    files: RefCell<HashMap<String, bool>>,
    /// All of the log, when no line belongs to a package.
    all: Option<&'a str>,
    /// Each line with its number in the log.
    lines: Vec<(u64, &'a str)>,
}

impl Part<'_> {
    fn has(&self, dir: &str, file: &str) -> bool {
        let mut files = self.files.borrow_mut();
        if let Some(there) = files.get(file) {
            return *there;
        }
        if files.len() >= MAX_LOOKS {
            return false;
        }
        let there = self.root.is_some_and(|r| r.join(dir).join(file).exists());
        files.insert(file.to_string(), there);
        there
    }

    pub(super) fn text(&self) -> Cow<'_, str> {
        if let Some(all) = self.all {
            return Cow::Borrowed(all);
        }
        let lines: Vec<&str> = self.lines.iter().map(|(_, l)| *l).collect();
        Cow::Owned(lines.join("\n"))
    }

    /// Turns the lines and the file of `f`, found in [`Part::text`], into those of the whole log
    /// and repo.
    pub(super) fn place(&self, f: &mut Failure) {
        if self.all.is_some() {
            return;
        }
        let number = |n: u64| {
            let i = usize::try_from(n).unwrap_or(1).saturating_sub(1);
            self.lines.get(i).or(self.lines.last()).map(|(n, _)| *n)
        };
        f.log_lines = f
            .log_lines
            .and_then(|(from, to)| Some((number(from)?, number(to)?)));
        if let (Some(dir), Some(file)) = (&self.dir, &mut f.file)
            && !file.starts_with(&format!("{dir}/"))
            && !Path::new(file.as_str()).is_absolute()
            && self.has(dir, file)
        {
            *file = format!("{dir}/{file}");
        }
    }
}

pub(super) fn split<'a>(cx: &Cx<'a>, log: &'a str) -> Vec<Part<'a>> {
    let has = |said: &[&str]| log.lines().any(|l| said.iter().any(|s| l.starts_with(s)));
    let turbo = log.contains("• Packages in scope: ") || log.contains("• turbo ");
    let pnpm = has(&["Scope: "]);
    let nx = has(&[" NX  ", "> nx run ", " Lerna (powered by Nx) "]);
    let lerna = has(&["lerna notice ", "lerna info "]);
    if !turbo && !pnpm && !nx && !lerna {
        return vec![Part {
            name: "",
            dir: None,
            root: cx.root,
            files: RefCell::default(),
            all: Some(log),
            lines: Vec::new(),
        }];
    }
    let mut dirs = Dirs {
        root: cx.root,
        known: HashMap::new(),
    };
    // The lines of no package come first.
    let mut names: HashMap<&str, usize> = HashMap::new();
    let mut parts = vec![Part {
        name: "",
        dir: None,
        root: cx.root,
        files: RefCell::default(),
        all: None,
        lines: Vec::new(),
    }];
    let mut section = 0;
    for (i, line) in log.lines().enumerate() {
        let n = i as u64 + 1;
        let mut part = |name: &'a str, dir: Option<String>| {
            *names.entry(name).or_insert_with(|| {
                parts.push(Part {
                    name,
                    dir,
                    root: cx.root,
                    files: RefCell::default(),
                    all: None,
                    lines: Vec::new(),
                });
                parts.len() - 1
            })
        };
        if nx && let Some(c) = NX_TASK.captures(line) {
            let name = c.get(2).map_or("", |m| m.as_str());
            let dir = dirs.of(name);
            if c.get(1).is_some() || dir.is_some() {
                section = part(name, dir);
                continue;
            }
        }
        if nx && (line.starts_with(" NX  ") || line.starts_with(" Lerna (powered by Nx) ")) {
            section = 0;
        }
        let prefixed = if turbo {
            TURBO.captures(line).map(|c| (c, true))
        } else if pnpm {
            PNPM.captures(line).map(|c| (c, false))
        } else if nx || lerna {
            NAMED.captures(line).map(|c| (c, false))
        } else {
            None
        };
        let taken = prefixed.and_then(|(c, sure)| {
            let name = c.get(1)?.as_str();
            let dir = dirs.of(name);
            // `Error: ` in front of a line is no package.
            (sure || dir.is_some()).then(|| (part(name, dir), c.get(2).map_or("", |m| m.as_str())))
        });
        let (at, text) = taken.unwrap_or((section, line));
        parts[at].lines.push((n, text));
    }
    parts
}

struct Dirs<'a> {
    root: Option<&'a Path>,
    known: HashMap<String, Option<String>>,
}

impl Dirs<'_> {
    /// The folder of the package `name`: that path, or where a `package.json` or `project.json` has
    /// that name.
    fn of(&mut self, name: &str) -> Option<String> {
        let root = self.root?;
        if let Some(dir) = self.known.get(name) {
            return dir.clone();
        }
        let is_dir = name.contains('/') && !name.starts_with('@') && root.join(name).is_dir();
        let dir = if is_dir {
            Some(name.to_string())
        } else {
            find(root, "", name, DEPTH)
        };
        self.known.insert(name.to_string(), dir.clone());
        dir
    }
}

fn find(root: &Path, dir: &str, name: &str, depth: usize) -> Option<String> {
    let mut below = Vec::new();
    for entry in std::fs::read_dir(root.join(dir)).ok()?.flatten() {
        let folder = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|t| t.is_dir())
            || folder.starts_with('.')
            || matches!(
                folder.as_str(),
                "node_modules" | "target" | "dist" | "build"
            )
        {
            continue;
        }
        let path = match dir {
            "" => folder,
            _ => format!("{dir}/{folder}"),
        };
        let named = ["package.json", "project.json"].iter().any(|file| {
            std::fs::read(root.join(&path).join(file))
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .is_some_and(|v| v.get("name").and_then(|n| n.as_str()) == Some(name))
        });
        if named {
            return Some(path);
        }
        below.push(path);
    }
    if depth <= 1 {
        return None;
    }
    below.iter().find_map(|d| find(root, d, name, depth - 1))
}
