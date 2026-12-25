//! What the read commands share: the repo's run store, and how errors are printed.

use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::report::RunReport;
use preci_index::Index;

/// Print a user-facing error (what happened, why, what next) and return exit code 1.
pub(crate) fn fail(message: impl std::fmt::Display) -> i32 {
    eprintln!("preci: {message}");
    1
}

/// Print `value` as pretty JSON.
pub(crate) fn print_json(value: &serde_json::Value) -> i32 {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(e) => fail(format!(
            "could not print the result as JSON: {e}. Run `preci doctor`."
        )),
    }
}

/// The repo around the current directory, where its runs are kept, and the run index if any run
/// has been made yet.
pub(crate) struct Store {
    pub paths: PreciPaths,
    index: Option<Index>,
}

pub(crate) const NO_RUNS: &str = "there are no runs in this repo yet, so there is nothing to show. Run `preci run` to make the first one.";

fn no_run(id: &str) -> String {
    format!(
        "there is no run called {id} in this repo's history. It may have been pruned (preci keeps the last 50 runs). Run `preci digest` to see the latest run."
    )
}

impl Store {
    /// Open the store. `Err(code)` means a message was already printed and `code` is the exit
    /// code to return.
    pub fn open(json: bool) -> Result<Store, i32> {
        let repo = match super::open_repo() {
            Ok(Some(r)) => r,
            Ok(None) => {
                if json {
                    print_json(&serde_json::json!({
                        "error": "not_a_repo",
                        "message": "this folder is not a git repository, so there is nothing to show",
                        "next": "preci init",
                    }));
                } else {
                    println!("{}", super::NOT_A_REPO);
                }
                return Err(0);
            }
            Err(e) => return Err(fail(format!("{e:#}. Run `preci doctor`."))),
        };
        Store::of(&repo).map_err(fail)
    }

    /// The store of `repo`. Prints nothing.
    pub fn of(repo: &Repo) -> Result<Store, String> {
        let paths = PreciPaths::for_repo(repo);
        let there = paths.index_db.is_file();
        let index = there.then(|| Index::open(&paths.index_db)).transpose();
        let index = index.map_err(|e| format!("{e:#}. Run `preci doctor`."))?;
        Ok(Store { paths, index })
    }

    /// The index. Errors with the "no runs yet" message when nothing has run.
    pub fn index(&self) -> Result<&Index, i32> {
        self.index.as_ref().ok_or_else(|| fail(NO_RUNS))
    }

    pub fn index_if_any(&self) -> Option<&Index> {
        self.index.as_ref()
    }

    /// The named run, or the latest one when `run` is `None`.
    pub fn report(&self, run: Option<&str>) -> Result<RunReport, i32> {
        let index = self.index()?;
        let found = match run {
            Some(id) => index.report(id).map_err(|e| db_error(&e))?,
            None => index.latest().map_err(|e| db_error(&e))?,
        };
        found.ok_or_else(|| match run {
            Some(id) => fail(no_run(id)),
            None => fail(NO_RUNS),
        })
    }

    /// The named run. Prints nothing.
    pub fn find_report(&self, id: &str) -> Result<RunReport, String> {
        let index = self.index.as_ref().ok_or(NO_RUNS)?;
        let found = index
            .report(id)
            .map_err(|e| format!("{e:#}. Run `preci doctor`."))?;
        found.ok_or_else(|| no_run(id))
    }

    /// The notes `preci run` saved for a run (such as "checks modified locally").
    pub fn notes(&self, run: &str) -> Vec<String> {
        self.meta(run)
            .and_then(|m| {
                m.get("notes")?.as_array().map(|a| {
                    a.iter()
                        .filter_map(|n| n.as_str().map(String::from))
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    /// `runs/<id>/meta.json`, when it is still on disk.
    pub fn meta(&self, run: &str) -> Option<serde_json::Value> {
        let bytes = std::fs::read(self.paths.runs.join(run).join("meta.json")).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

pub(crate) fn db_error(e: &anyhow::Error) -> i32 {
    fail(format!(
        "could not read the run index: {e:#}. Run `preci doctor`."
    ))
}
