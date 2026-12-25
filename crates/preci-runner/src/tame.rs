//! How a check's tools are told to start fewer workers than there are cores.
//!
//! Only through what the tools document, and never against what the user or the repo has set. The
//! values are not part of the check's definition, so the cache key and what is signed stay as they
//! are: how many workers do the work says nothing about its result.
//!
//! Left alone on purpose: `MAKEFLAGS`, because plain `make` runs one job at a time and `-j` would
//! make it start more and break makefiles that depend on the order.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use preci_core::config::CheckDef;

/// A variable, what it does, and the files in which a repo makes the same choice, with the word
/// that shows it.
struct Knob {
    name: &'static str,
    what: &'static str,
    files: &'static [&'static str],
    words: &'static [&'static str],
}

const CARGO_JOBS: &str = "CARGO_BUILD_JOBS";
/// The variables that preci set itself, and to what: `NAME=value;NAME=value`. A preci inside a
/// check may lower one of them while it still has that value.
const SET: &str = "PRECI_SET";
const CARGO: &[&str] = &[".cargo/config.toml", ".cargo/config"];
const VITEST: &[&str] = &[
    "vitest.config.ts",
    "vitest.config.mts",
    "vitest.config.js",
    "vitest.config.mjs",
    "vite.config.ts",
    "vite.config.mts",
    "vite.config.js",
    "vite.config.mjs",
    "vitest.workspace.ts",
    "package.json",
];
const JEST: &[&str] = &[
    "jest.config.ts",
    "jest.config.js",
    "jest.config.cjs",
    "jest.config.mjs",
    "jest.config.json",
    "package.json",
];

const KNOBS: &[Knob] = &[
    Knob {
        name: CARGO_JOBS,
        what: "how many compilers cargo starts",
        files: CARGO,
        words: &["jobs", "CARGO_BUILD_JOBS"],
    },
    Knob {
        name: "RUST_TEST_THREADS",
        what: "how many tests of one Rust test program run at once",
        files: CARGO,
        words: &["RUST_TEST_THREADS"],
    },
    Knob {
        name: "NEXTEST_TEST_THREADS",
        what: "how many tests cargo-nextest runs at once",
        files: &[".config/nextest.toml"],
        words: &["test-threads"],
    },
    Knob {
        name: "GOMAXPROCS",
        what: "how many packages Go builds and tests at once",
        files: &[],
        words: &[],
    },
    Knob {
        name: "PYTEST_XDIST_AUTO_NUM_WORKERS",
        what: "what `pytest -n auto` means",
        files: &["conftest.py"],
        words: &["pytest_xdist_auto_num_workers"],
    },
    Knob {
        name: "VITEST_MAX_WORKERS",
        what: "how many workers Vitest starts",
        files: VITEST,
        words: &["maxWorkers", "maxThreads", "maxForks"],
    },
];

/// Every setting with one line about it, for `preci explain`.
pub fn settings() -> impl Iterator<Item = (&'static str, &'static str)> {
    KNOBS.iter().map(|k| (k.name, k.what)).chain([
        (
            "--maxWorkers",
            "how many workers Jest starts, when the check runs `jest` itself",
        ),
        (
            "NODE_OPTIONS=--max-old-space-size",
            "the memory of one Node.js process, only after it ran out of it",
        ),
    ])
}

/// What to add to one check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Limits {
    pub env: BTreeMap<String, String>,
    pub args: Vec<String>,
}

impl Limits {
    /// For the report: `CARGO_BUILD_JOBS=4`.
    pub fn shown(&self) -> Vec<String> {
        let env = self.env.iter().filter(|(k, _)| *k != SET);
        let env = env.map(|(k, v)| format!("{k}={v}"));
        env.chain(self.args.iter().cloned()).collect()
    }
}

/// `get` reads the environment that the check will find, without its own `env`.
pub fn limits(
    def: &CheckDef,
    root: &Path,
    workers: usize,
    cores: usize,
    js_heap_mb: Option<u64>,
    get: impl Fn(&str) -> Option<String>,
) -> Limits {
    let mut limits = Limits::default();
    let note = get(SET).unwrap_or_default();
    let mut outer = outer_set(&note, &get);
    let outer_workers =
        |name: &str| -> Option<usize> { outer.get(name).and_then(|v| v.parse().ok()) };
    let theirs = theirs(&get);
    let set = |name: &str| in_env(def, name) || theirs(name).is_some();
    let cwd = def
        .cwd
        .as_ref()
        .map_or_else(|| root.to_path_buf(), |c| root.join(c));
    if workers < cores {
        for knob in KNOBS {
            // A name in the command itself, such as `CARGO_BUILD_JOBS=2 cargo test`.
            let in_command = def.run.iter().any(|a| a.contains(knob.name));
            let own = match knob.name {
                CARGO_JOBS => own_cargo_jobs(def, root, cores, &theirs).is_some(),
                _ => set(knob.name) || in_command || chosen(&cwd, root, knob.files, knob.words),
            };
            // Never more than an outer preci gave.
            let raises = outer_workers(knob.name).is_some_and(|most| workers >= most);
            if !own && !raises {
                limits.env.insert(knob.name.into(), workers.to_string());
            }
        }
        if runs_jest(def) && !chosen(&cwd, root, JEST, &["maxWorkers"]) {
            limits.args.push(format!("--maxWorkers={workers}"));
        }
    }
    if let Some(mb) = js_heap_mb {
        let now = def
            .env
            .get("NODE_OPTIONS")
            .cloned()
            .or_else(|| get("NODE_OPTIONS"))
            .unwrap_or_default();
        // Node takes `_` for `-` here.
        if !now.replace('_', "-").contains("max-old-space-size") {
            let options = format!("{now} --max-old-space-size={mb}");
            limits
                .env
                .insert("NODE_OPTIONS".into(), options.trim().to_string());
        }
    }
    // Say what is preci's, the outer one's as well. What the check's `env` sets is the person's.
    outer.retain(|name, _| !in_env(def, name));
    let new: BTreeMap<&str, &str> = KNOBS
        .iter()
        .filter_map(|k| Some((k.name, limits.env.get(k.name)?.as_str())))
        .collect();
    outer.extend(new);
    let entries: Vec<String> = outer.iter().map(|(n, v)| format!("{n}={v}")).collect();
    let entries = entries.join(";");
    // Also when nothing is left: an old entry must not count for a later value.
    if entries != note {
        limits.env.insert(SET.into(), entries);
    }
    limits
}

/// What the note of an outer preci names and nobody changed since.
fn outer_set<'a>(
    note: &'a str,
    get: &impl Fn(&str) -> Option<String>,
) -> BTreeMap<&'a str, &'a str> {
    note.split(';')
        .filter_map(|entry| entry.split_once('='))
        .filter(|(name, value)| get(name).as_deref() == Some(*value))
        .collect()
}

/// `get` for the person's variables: all but those of an outer preci.
pub(crate) fn theirs(get: &impl Fn(&str) -> Option<String>) -> impl Fn(&str) -> Option<String> {
    let note = get(SET).unwrap_or_default();
    move |name: &str| {
        let outer = outer_set(&note, get);
        let number = outer.get(name).and_then(|v| v.parse::<usize>().ok());
        get(name).filter(|_| number.is_none())
    }
}

/// The fewest workers that an outer preci gave this check.
pub(crate) fn outer_workers(
    def: &CheckDef,
    get: &impl Fn(&str) -> Option<String>,
) -> Option<usize> {
    let note = get(SET).unwrap_or_default();
    outer_set(&note, get)
        .into_iter()
        .filter(|(name, _)| KNOBS.iter().any(|k| k.name == *name) && !in_env(def, name))
        .filter_map(|(_, value)| value.parse().ok().filter(|n| *n > 0))
        .min()
}

/// Whether the check's `env` sets `name`. Windows takes a variable in any case.
fn in_env(def: &CheckDef, name: &str) -> bool {
    def.env.keys().any(|key| match cfg!(windows) {
        true => key.eq_ignore_ascii_case(name),
        false => key == name,
    })
}

/// The number of compilers that the user or the repo chose for cargo: in the command, in a variable,
/// in a cargo config of the repo or of a folder above it, or in the user's own. `None`: nobody did. `cores` stands for a choice
/// that isn't a plain number.
pub(crate) fn own_cargo_jobs(
    def: &CheckDef,
    root: &Path,
    cores: usize,
    get: impl Fn(&str) -> Option<String>,
) -> Option<usize> {
    let number = |text: &str| {
        let digits = text.trim_matches(|c: char| !c.is_ascii_digit() && c != '-');
        digits.parse().ok().filter(|n| *n > 0).unwrap_or(cores)
    };
    let words: Vec<&str> = def.run.iter().flat_map(|a| a.split_whitespace()).collect();
    if let Some(value) = words
        .iter()
        .find_map(|w| w.split_once(CARGO_JOBS)?.1.strip_prefix('='))
    {
        return Some(number(value));
    }
    if let Some(value) = jobs_flag(&words) {
        return Some(number(value));
    }
    if let Some(value) = def.env.get(CARGO_JOBS).cloned().or_else(|| get(CARGO_JOBS)) {
        return Some(number(&value));
    }
    let cwd = def
        .cwd
        .as_ref()
        .map_or_else(|| root.to_path_buf(), |c| root.join(c));
    let home = get("CARGO_HOME").map(PathBuf::from).or_else(|| {
        // Git Bash sets `HOME` on Windows, too, and cargo doesn't look at it there.
        let home = get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
        Some(Path::new(&home).join(".cargo"))
    });
    // As cargo does it: from the folder of the check up to the root of the disk, then the home.
    cwd.ancestors()
        .flat_map(|dir| CARGO.iter().map(move |file| dir.join(file)))
        .chain(home.iter().flat_map(|home| {
            let files = ["config.toml", "config"];
            files.into_iter().map(|file| home.join(file))
        }))
        .find_map(|file| {
            let text = std::fs::read_to_string(file).ok()?;
            let line = text.lines().find(|l| {
                let l = l.trim_start();
                !l.starts_with('#') && (l.contains("jobs") || l.contains(CARGO_JOBS))
            })?;
            Some(number(line.split_once('=').map_or("", |(_, value)| value)))
        })
}

/// The value of `-j` or `--jobs` of a cargo command. For nextest these are about the tests.
fn jobs_flag<'a>(words: &[&'a str]) -> Option<&'a str> {
    let cargo = words.iter().position(|w| is_cargo(w))?;
    let flags: &[&str] = match words.contains(&"nextest") {
        true => &["--build-jobs"],
        false => &["--jobs", "-j"],
    };
    let mut words = words[cargo..].iter().take_while(|w| **w != "--");
    while let Some(word) = words.next() {
        for flag in flags {
            let Some(rest) = word.strip_prefix(flag) else {
                continue;
            };
            if rest.is_empty() {
                return Some(words.next().copied().unwrap_or_default());
            }
            if let Some(value) = rest.strip_prefix('=') {
                return Some(value);
            }
            if *flag == "-j" {
                return Some(rest);
            }
        }
    }
    None
}

fn is_cargo(word: &str) -> bool {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    matches!(name, "cargo" | "cargo.exe")
}

/// Whether the command itself starts cargo.
pub(crate) fn runs_cargo(def: &CheckDef) -> bool {
    let mut words = def.run.iter().flat_map(|a| a.split_whitespace());
    words.any(is_cargo)
}

/// Whether the repo says it already: a file at the check's folder or above it, up to the repo.
fn chosen(cwd: &Path, root: &Path, files: &[&str], words: &[&str]) -> bool {
    let folders = cwd.ancestors().take_while(|d| d.starts_with(root));
    folders
        .flat_map(|d| files.iter().map(move |f| d.join(f)))
        .any(|file| {
            std::fs::read_to_string(file).is_ok_and(|text| words.iter().any(|w| text.contains(w)))
        })
}

/// Jest itself, or directly behind a program that starts it, so that a flag at the end reaches it.
/// Not when the command makes this choice already.
fn runs_jest(def: &CheckDef) -> bool {
    if def.shell {
        return false;
    }
    let name = |a: &str| a.rsplit(['/', '\\']).next().unwrap_or(a).to_string();
    let is = |at: usize, names: &[&str]| {
        def.run.get(at).is_some_and(|a| {
            let name = name(a);
            let bare = [".cmd", ".exe", ".ps1"]
                .iter()
                .find_map(|end| name.strip_suffix(end))
                .unwrap_or(&name);
            names.contains(&bare)
        })
    };
    let at = if is(0, &["pnpm"]) && is(1, &["exec"]) {
        2
    } else {
        usize::from(is(0, &["npx", "bunx", "yarn", "node"]))
    };
    if !is(at, &["jest", "jest.js"]) {
        return false;
    }
    let own = |a: &String| {
        [
            "--maxWorkers",
            "--max-workers",
            "-w",
            "--runInBand",
            "-i",
            "--",
        ]
        .iter()
        .any(|f| a == f || a.starts_with(&format!("{f}=")))
    };
    !def.run[at..].iter().any(own)
}
