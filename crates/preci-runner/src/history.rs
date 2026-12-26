//! What each check needed on this computer before, and a careful guess for the first time.

use std::collections::BTreeMap;
use std::path::Path;

use preci_core::config::{CheckDef, CheckKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::budget::{HISTORY, Need, now_ms, with_folder};

const MB: u64 = 1 << 20;
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
/// A lower number of workers is tried again after this time: the computer may have more room.
const REMEMBER_LIMITS: u64 = 14 * DAY_MS;
const FORGET: u64 = 90 * DAY_MS;

/// The run of one check that says most about how much it needs: the hungriest of the last weeks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Known {
    pub peak: u64,
    /// `peak` is of all of the check. preci 0.1.0 saw only a part of some, such as 30 MB of a script
    /// of pnpm.
    pub of_all: bool,
    pub ms: u64,
    /// The workers it was given then.
    pub workers: usize,
    /// It ran out of memory with more workers than this.
    pub most_workers: Option<usize>,
    /// It needed this heap for JavaScript, in MB.
    pub js_heap_mb: Option<u64>,
    /// When the two above were found.
    pub limited_at: u64,
    /// When `peak` was.
    pub measured_at: u64,
    pub at: u64,
}

impl Known {
    /// A tenth more than it used. How much of that grows with the workers is taken from `guess`,
    /// because it depends on the tool: a compiler needs hardly anything apart from them.
    pub fn need(&self, guess: Need) -> Need {
        let peak = u128::from(self.peak + self.peak / 10);
        let guessed = u128::from(guess.with(self.workers.max(1)).max(1));
        // Rounded up: with the same workers it is never less than the peak.
        let scaled = |part: u64| {
            u64::try_from((u128::from(part) * peak).div_ceil(guessed)).unwrap_or(u64::MAX)
        };
        Need {
            base: scaled(guess.base),
            per_worker: scaled(guess.per_worker),
        }
    }

    /// What it used before, where that can be held against what it uses now.
    pub fn usual_peak(&self) -> Option<u64> {
        Some(self.peak).filter(|peak| self.of_all && *peak > 0)
    }

    /// Take in what a run with `workers` used. It counts when it used more than expected, or when
    /// the other is old. A low number alone says little: most was built already, the check failed
    /// early, or it had few workers.
    pub fn measured(&mut self, peak: u64, workers: usize, guess: Need) {
        let now = now_ms();
        let old = now.saturating_sub(self.measured_at) > REMEMBER_LIMITS;
        if old || peak > self.need(guess).with(workers) {
            self.peak = peak;
            self.of_all = true;
            self.workers = workers;
            self.measured_at = now;
        }
    }
}

type File = BTreeMap<String, Known>;

/// The same check of the same repo, in whichever worktree. A new command is a new check.
pub fn key(scope: &str, name: &str, def: &CheckDef) -> String {
    let mut hash = Sha256::new();
    for part in [scope, name]
        .into_iter()
        .chain(def.run.iter().map(String::as_str))
    {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    hex::encode(&hash.finalize()[..12])
}

fn read(dir: &Path) -> File {
    std::fs::read(dir.join(HISTORY).with_extension("json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn recall(dir: &Path, key: &str) -> Option<Known> {
    let mut known = with_folder(dir, || Ok(read(dir))).ok()?.remove(key)?;
    if now_ms().saturating_sub(known.limited_at) > REMEMBER_LIMITS {
        known.most_workers = None;
        known.js_heap_mb = None;
    }
    Some(known)
}

pub fn remember(dir: &Path, key: &str, change: impl FnOnce(&mut Known)) {
    let _ = with_folder(dir, || {
        let mut file = read(dir);
        let now = now_ms();
        file.retain(|_, k| now.saturating_sub(k.at) < FORGET);
        let known = file.entry(key.to_string()).or_default();
        change(known);
        known.at = now;
        // A torn file would only cost the memory of it, but a rename costs nothing.
        let path = dir.join(HISTORY).with_extension("json");
        let new = path.with_extension("new");
        std::fs::write(&new, serde_json::to_vec(&file)?)?;
        std::fs::rename(&new, &path)
    });
}

/// Rather too much than too little, by what the command starts. Only used once per check.
pub fn guess(def: &CheckDef) -> Need {
    let mb = |base: u64, per_worker: u64| Need {
        base: base * MB,
        per_worker: per_worker * MB,
    };
    let words: Vec<String> = def
        .run
        .iter()
        .flat_map(|a| a.split(|c: char| c.is_whitespace() || "/\\\"';&|()".contains(c)))
        .map(|w| {
            let w = w.to_ascii_lowercase();
            w.trim_end_matches(".exe")
                .trim_end_matches(".cmd")
                .to_string()
        })
        .collect();
    let has = |names: &[&str]| words.iter().any(|w| names.contains(&w.as_str()));
    if has(&["cargo", "rustc", "clippy"]) && !has(&["fmt"]) {
        // A crate may need twice as much as another. Four of these must not all start on a guess.
        mb(750, 525)
    } else if has(&["gradle", "gradlew", "mvn", "mvnw", "sbt", "bazel"]) {
        mb(2048, 200)
    } else if has(&["vitest", "jest", "playwright", "webpack", "next", "vite"]) {
        mb(800, 250)
    } else if has(&["tsc", "eslint"]) {
        mb(1500, 0)
    } else if has(&["go"]) {
        mb(400, 200)
    } else if has(&["make", "cmake", "ninja", "msbuild", "dotnet"]) {
        mb(500, 300)
    } else if has(&["pytest", "tox"]) {
        mb(500, 100)
    } else {
        match def.kind {
            CheckKind::Test | CheckKind::Build => mb(1000, 150),
            _ => mb(500, 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peak_of_an_earlier_preci_blames_nothing() {
        let old = r#"{"peak": 31457280, "workers": 2}"#;
        let mut known: Known = serde_json::from_str(old).unwrap();
        assert_eq!(known.usual_peak(), None);
        let guess = Need {
            base: MB,
            per_worker: MB,
        };
        known.measured(2000 * MB, 2, guess);
        assert_eq!(known.usual_peak(), Some(2000 * MB));
    }

    #[test]
    fn a_check_is_remembered_and_its_limits_only_for_a_while() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(recall(dir.path(), "k"), None);
        remember(dir.path(), "k", |k| {
            k.peak = 1000;
            k.workers = 4;
            k.most_workers = Some(2);
            k.limited_at = now_ms();
        });
        let known = recall(dir.path(), "k").unwrap();
        assert_eq!(known.most_workers, Some(2));
        let guess = Need {
            base: 100,
            per_worker: 100,
        };
        assert_eq!(known.need(guess).with(4), 220 + 4 * 220);
        remember(dir.path(), "k", |k| k.limited_at = 1);
        assert_eq!(recall(dir.path(), "k").unwrap().most_workers, None);
    }

    /// Four `cargo build` checks of the same size, measured on a laptop with 32 GB.
    #[test]
    fn what_a_build_needs_follows_its_workers() {
        const USED: [(usize, u64); 4] = [(2, 1802), (3, 2648), (5, 4449), (6, 5153)];
        let cargo = Need {
            base: 500 * MB,
            per_worker: 350 * MB,
        };
        let mut known = Known::default();
        known.measured(5153 * MB, 6, cargo);
        for (workers, mb) in USED {
            let need = known.need(cargo).with(workers);
            assert!(need >= mb * MB, "{workers}: {} MB", need / MB);
            assert!(need <= mb * MB * 3 / 2, "{workers}: {} MB", need / MB);
        }
        // A run with fewer workers doesn't make it forget what more of them need.
        known.measured(1802 * MB, 2, cargo);
        assert_eq!((known.workers, known.peak), (6, 5153 * MB));
        // Neither does one that found most of it built already, until the other is old.
        known.measured(300 * MB, 6, cargo);
        assert_eq!((known.workers, known.peak), (6, 5153 * MB));
        let mut old = Known {
            measured_at: 1,
            ..known.clone()
        };
        old.measured(300 * MB, 6, cargo);
        assert_eq!(old.peak, 300 * MB);
        // One that shows that it needs more now does.
        known.measured(4000 * MB, 2, cargo);
        assert_eq!((known.workers, known.peak), (2, 4000 * MB));
    }
}
