//! The checks of every preci of this user share the memory of this computer. See
//! `preci_runner::budget`; this is where the folder is chosen and where a run gets its place.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use preci_core::config::{Config, OnNoResources};
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::report::{Compliance, Failure};
use preci_runner::{Findings, Governed, Governor};

static SHARED: OnceLock<PathBuf> = OnceLock::new();

/// Called once by the `preci` program. Without it, as in a test that calls the pipeline itself,
/// nothing outside the repo is read or written.
pub(crate) fn enable() {
    if let Some(dir) = preci_client::state::state_dir() {
        let _ = SHARED.set(dir.join("machine"));
    }
}

/// The folder in which the runs meet.
pub(crate) fn folder() -> Option<&'static PathBuf> {
    SHARED.get()
}

fn governor() -> Arc<Governor> {
    static ONE: OnceLock<Arc<Governor>> = OnceLock::new();
    Arc::clone(ONE.get_or_init(|| {
        let most = chosen_cores().map(|c| c.of(preci_runner::machine::cores()));
        Governor::limited(None, folder().cloned(), most)
    }))
}

/// What `preci cores` set on this computer. Read only by the `preci` program itself, as
/// [`enable`] says.
fn chosen_cores() -> Option<preci_agents::settings::Cores> {
    folder()?;
    preci_agents::settings::load_default().cores
}

/// True when a check of another preci started this one.
pub(crate) fn inside_a_check() -> bool {
    governor().is_inside_another()
}

pub(crate) fn governed(repo: &Repo, run: &str) -> Governed {
    Governed {
        // All worktrees of a repo have the same state folder.
        scope: PreciPaths::for_repo(repo)
            .state
            .to_string_lossy()
            .into_owned(),
        ..governed_in(&repo.root, run)
    }
}

/// The same for a folder that is no repo.
pub(crate) fn governed_in(dir: &std::path::Path, run: &str) -> Governed {
    let name = dir.file_name();
    Governed {
        governor: governor(),
        run: run.to_string(),
        place: name.map_or_else(
            || "a repo".to_string(),
            |n| n.to_string_lossy().into_owned(),
        ),
        scope: dir.to_string_lossy().into_owned(),
    }
}

/// What a push does when this computer lacks the memory for a check. A change can't loosen this
/// for itself: when it edits `.preci.yml`, the stricter of the approved and the edited value counts.
pub(crate) fn on_no_resources(
    repo: &Repo,
    config: &Config,
    compliance: Compliance,
) -> OnNoResources {
    let here = config.on_no_resources;
    if compliance != Compliance::Modified {
        return here;
    }
    match crate::resolve::resolve_approved(repo) {
        Ok(approved) => here.max(approved.config.on_no_resources),
        // Nobody can say what was approved.
        Err(_) => OnNoResources::Block,
    }
}

/// What a check found before its memory ran out: real problems with a place or a test, and not
/// the words about the memory itself.
pub(crate) fn found_before(failures: Vec<Failure>) -> Vec<Failure> {
    failures.into_iter().filter(is_real).collect()
}

pub(crate) fn findings(failures: &[Failure]) -> Findings {
    let for_lack = failures.iter().filter(|f| about_memory(f));
    Findings {
        real: failures.iter().any(is_real),
        // The output has the name of a test in more than one form. All of them end the same.
        for_lack: for_lack
            .filter_map(|f| f.test_id.as_deref())
            .filter_map(|id| id.rsplit([' ', ':', '>', '›', '/']).next())
            .filter(|name| name.len() > 2)
            .map(String::from)
            .collect(),
    }
}

fn is_real(f: &Failure) -> bool {
    (f.file.is_some() || f.test_id.is_some()) && !about_memory(f)
}

fn about_memory(f: &Failure) -> bool {
    let detail = f.detail.iter().flat_map(|d| d.lines());
    f.message
        .lines()
        .chain(detail)
        .any(|l| preci_runner::trouble::said(l).is_some() || l.contains("SIGKILL"))
}
