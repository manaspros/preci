//! Results of the base commit, kept so that the next push pays only for its own side.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use preci_core::config::CheckDef;
use preci_core::hash::canonical_hash;
use preci_evals::{CaseScore, Trial};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// A provider can change what is behind a model's name, so a result doesn't count forever.
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Raise it when a saved result can no longer be compared with a new one.
const FORMAT: u32 = 1;

/// The place of one base result.
pub(super) struct Store {
    file: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    /// Unix time in seconds.
    saved_at: i64,
    trials: Vec<SavedTrial>,
}

#[derive(Serialize, Deserialize)]
struct SavedTrial {
    cases: Vec<SavedCase>,
}

#[derive(Serialize, Deserialize)]
struct SavedCase {
    id: String,
    input_hash: String,
    score: f64,
}

impl Store {
    /// The check includes its number of trials, and its variables only as part of the hash.
    /// `packages` is the folder of installed packages that the base borrows, if it does: nothing
    /// says that they fit the base, so a run without them must not use that result.
    pub fn new(
        cache_dir: &Path,
        base: &str,
        def: &CheckDef,
        setup: &[Vec<String>],
        packages: Option<&Path>,
    ) -> Store {
        let key = canonical_hash(&serde_json::json!({
            "format": FORMAT,
            "base": base,
            "check": canonical_hash(def),
            "setup": setup,
            "packages": packages.map(|p| p.to_string_lossy()),
        }));
        Store {
            file: cache_dir.join("evals").join(format!("{key}.json")),
        }
    }

    /// `None` when there is no result, or an old or damaged one.
    pub fn load(&self) -> Option<Vec<Trial>> {
        let saved: Saved = serde_json::from_slice(&std::fs::read(&self.file).ok()?).ok()?;
        let age = OffsetDateTime::now_utc().unix_timestamp() - saved.saved_at;
        if !(0..=KEEP.as_secs().cast_signed()).contains(&age) {
            return None;
        }
        let case = |c: SavedCase| CaseScore {
            id: c.id,
            input_hash: c.input_hash,
            score: c.score,
        };
        let trial = |t: SavedTrial| Trial {
            cases: t.cases.into_iter().map(case).collect(),
            ..Trial::default()
        };
        Some(saved.trials.into_iter().map(trial).collect())
    }

    /// Only for trials that can be judged. Failing to save costs money next time, nothing else.
    pub fn save(&self, trials: &[Trial]) {
        let case = |c: &CaseScore| SavedCase {
            id: c.id.clone(),
            input_hash: c.input_hash.clone(),
            score: c.score,
        };
        let trial = |t: &Trial| SavedTrial {
            cases: t.cases.iter().map(case).collect(),
        };
        let saved = Saved {
            saved_at: OffsetDateTime::now_utc().unix_timestamp(),
            trials: trials.iter().map(trial).collect(),
        };
        if let Ok(json) = serde_json::to_vec(&saved) {
            let _ = preci_core::atomic::write(&self.file, json);
        }
        self.prune();
    }

    fn prune(&self) {
        let dir = self.file.parent().map(std::fs::read_dir);
        for entry in dir.into_iter().flatten().flatten().flatten() {
            let age = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|at| SystemTime::now().duration_since(at).ok());
            if age.is_some_and(|age| age > KEEP) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}
