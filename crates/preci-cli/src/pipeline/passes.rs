//! Saves each pass the moment its check is done. A run can be stopped at any time: by the limit of a
//! push, by the agent that waits for it, by Ctrl-C. The next one then goes on where it stopped.
//!
//! A pass counts for the files from before the run, so it is saved only while those are still there.

use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

use anyhow::Result;
use preci_core::config::CheckDef;
use preci_core::git::Repo;
use preci_runner::cache::{Counted, PassCache, Snapshot};

/// A check with the hash of its inputs from before the run.
pub(super) type Inputs = HashMap<String, (CheckDef, String)>;

/// The input hash of `def`. On a clean copy the packages come from `setup` and not from the working
/// copy, so `made` belongs to it there: see [`crate::verify::worktree::MadeWith::id`].
pub(super) fn hash_in(
    made: Option<&str>,
    files: &Snapshot,
    def: &CheckDef,
    env: &BTreeMap<String, String>,
) -> Result<String> {
    let hash = files.input_hash(def, env)?;
    Ok(match made {
        Some(made) => preci_core::hash::canonical_hash(&("clean", made, hash)),
        None => hash,
    })
}

/// To look at the files takes a while in a large repo, so a thread of its own does it, and the
/// checks that still run don't wait for it.
pub(super) struct Passes {
    done: Option<Sender<(String, Counted)>>,
    saves: Option<JoinHandle<()>>,
}

impl Passes {
    /// Without `cache` nothing is saved: a signed result keeps no passes. `made`: see [`hash_in`].
    pub(super) fn new(
        cache: Option<PassCache>,
        made: Option<String>,
        repo: &Repo,
        inputs: Inputs,
        env: BTreeMap<String, String>,
    ) -> Passes {
        let Some(cache) = cache else {
            return Passes {
                done: None,
                saves: None,
            };
        };
        let (done, told) = channel::<(String, Counted)>();
        let repo = repo.clone();
        let saves = std::thread::spawn(move || {
            while let Ok(first) = told.recv() {
                // One look is enough for all that are done by now.
                let all: Vec<(String, Counted)> =
                    std::iter::once(first).chain(told.try_iter()).collect();
                let Ok(now) = Snapshot::take(&repo) else {
                    continue;
                };
                for (name, counted) in &all {
                    let Some((def, hash)) = inputs.get(name) else {
                        continue;
                    };
                    if hash_in(made.as_deref(), &now, def, &env).is_ok_and(|h| h == *hash) {
                        cache.record_pass(name, hash, counted);
                    }
                }
            }
        });
        Passes {
            done: Some(done),
            saves: Some(saves),
        }
    }

    /// `check` passed on its first try, just now.
    pub(super) fn add(&self, check: &str, counted: Counted) {
        if let Some(done) = &self.done {
            let _ = done.send((check.to_string(), counted));
        }
    }

    /// Wait until all of them are saved.
    pub(super) fn finish(mut self) {
        self.done = None;
        if let Some(saves) = self.saves.take() {
            let _ = saves.join();
        }
    }
}
