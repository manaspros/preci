//! Which shared checks and org server preci may contact for this repo.
//!
//! The default branch can name an address that nobody here has seen: a merged change of
//! `.preci.yml` is enough. preci asks such an address nothing until this checkout names it, this
//! computer has used it, or a person approved it. Meanwhile the address from before stays.

use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::Result;
use preci_client::state::{Saved, read_json};
use preci_core::config::{Config, OrgRef};
use preci_core::git::Repo;
use preci_core::repo_name::RepoName;
use serde::{Deserialize, Serialize};

use crate::given::Via;
use crate::shared;

/// What this repo has contacted before, or a person approved for it.
#[derive(Default, Serialize, Deserialize)]
struct Known {
    #[serde(default)]
    shared: BTreeSet<String>,
    #[serde(default)]
    servers: BTreeSet<String>,
    /// The addresses that a person said yes to, when and how.
    #[serde(default)]
    yes: Vec<(String, String, Via)>,
}

fn file(repo: &Repo) -> PathBuf {
    repo.common_dir.join("preci").join("contacts.json")
}

fn load(repo: &Repo) -> Known {
    match read_json(&file(repo)) {
        Saved::Found(known) => known,
        Saved::Missing | Saved::Damaged => Known::default(),
    }
}

/// Keep that `shared` and `server` may be contacted. A repo where that can't be written asks again.
pub(crate) fn record(repo: &Repo, shared: Option<&RepoName>, server: Option<&str>) -> Result<()> {
    let mut known = load(repo);
    let new_shared = shared.is_some_and(|name| known.shared.insert(name.to_string()));
    let new_server = server.is_some_and(|url| known.servers.insert(normal(url)));
    if !new_shared && !new_server {
        return Ok(());
    }
    save(repo, &known)
}

fn save(repo: &Repo, known: &Known) -> Result<()> {
    let file = file(repo);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A half written file reads as empty, and preci asks again.
    std::fs::write(file, serde_json::to_string(known)?)?;
    Ok(())
}

/// A person said yes to these addresses: [`record`] them, and keep how they said it.
pub(crate) fn approved(repo: &Repo, held: &[Held], via: Via) -> Result<()> {
    for held in held {
        match held {
            Held::Shared { new, .. } => record(repo, Some(new), None)?,
            Held::Server { new, .. } => record(repo, None, Some(new))?,
        }
    }
    let mut known = load(repo);
    for held in held {
        known
            .yes
            .push((crate::approvals::now(), held.asks(), via.clone()));
    }
    save(repo, &known)
}

/// When, to which address and how, for each yes to one.
pub(crate) fn given(repo: &Repo) -> Vec<(String, String, Via)> {
    load(repo).yes
}

/// A server's address in the form in which two ways to write it compare equal. Another port, path
/// or scheme is another address.
fn normal(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    format!(
        "{}://{}{path}",
        scheme.to_ascii_lowercase(),
        host.to_ascii_lowercase()
    )
}

/// An address of the default branch that preci has not contacted.
#[derive(Debug, Clone)]
pub(crate) enum Held {
    Shared {
        new: RepoName,
        old: Option<RepoName>,
    },
    Server {
        new: String,
        old: Option<String>,
    },
}

impl Held {
    /// The address for the question to a person, the one from before beside it.
    pub fn asks(&self) -> String {
        let (what, new, old) = match self {
            Held::Shared { new, old } => (
                "shared",
                shared::shown(new),
                old.as_ref().map(shared::shown),
            ),
            Held::Server { new, old } => ("org.server", new.clone(), old.clone()),
        };
        let old = old.map_or_else(String::new, |old| format!(" (until now {old})"));
        format!("{what}: {new}{old}")
    }

    /// What a run says about it.
    pub fn line(&self) -> String {
        let (what, new, old, without) = match self {
            Held::Shared { new, old } => (
                "shared",
                shared::shown(new),
                old.as_ref().map(shared::shown),
                "this repo's own checks",
            ),
            Held::Server { new, old } => (
                "org.server",
                new.clone(),
                old.clone(),
                "the checks without that org",
            ),
        };
        let meanwhile = old.map_or_else(|| without.to_string(), |old| format!("{old}, as before"));
        format!(
            "`{what}: {new}` on the default branch is new here, so preci has not contacted it and goes by {meanwhile}. To see and approve it, run `preci approve policy`"
        )
    }
}

/// `main` is what the default branch says, `here` what this checkout does, the preferred one first.
/// Takes out of `main` what must not be contacted yet, puts the address from here in its place, and
/// says what was held and what the default branch has dropped.
pub(crate) fn hold_new(
    repo: &Repo,
    main: &mut Config,
    here: &[Config],
) -> (Vec<Held>, Vec<String>) {
    let known = load(repo);
    let mut held = Vec::new();
    let mut removed = Vec::new();

    let old_shared = here.iter().find_map(|c| c.shared.clone());
    match main.shared.clone() {
        Some(new) => {
            let may = here.iter().any(|c| c.shared.as_ref() == Some(&new))
                || known.shared.contains(&new.to_string())
                || shared::used_before(&new);
            if !may {
                main.shared = old_shared.clone();
                held.push(Held::Shared {
                    new,
                    old: old_shared,
                });
            }
        }
        None => {
            if let Some(old) = old_shared.filter(|_| main.org.is_none()) {
                removed.push(format!(
                    "the default branch has no `shared` any more, so the shared checks of {} don't run",
                    shared::shown(&old)
                ));
            }
        }
    }

    let old_org: Option<OrgRef> = here.iter().find_map(|c| c.org.clone());
    match main.org.clone() {
        Some(new) => {
            let address = normal(&new.server);
            let named = here
                .iter()
                .any(|c| c.org.as_ref().is_some_and(|o| normal(&o.server) == address));
            if named {
                // It counts for later, when the checkout is one from before the `org` block.
                let _ = record(repo, None, Some(&new.server));
            } else if !known.servers.contains(&address) {
                held.push(Held::Server {
                    new: new.server,
                    old: old_org.as_ref().map(|o| o.server.clone()),
                });
                main.org = old_org;
            }
        }
        None => {
            if let Some(old) = old_org {
                removed.push(format!(
                    "the default branch has no `org` block any more, so the policy of {} does not count",
                    old.server
                ));
            }
        }
    }
    (held, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_case_of_scheme_and_host_and_a_trailing_slash_or_git_are_ignored() {
        let same = normal("https://Preci.Example/team");
        for other in [
            "HTTPS://preci.example/team/",
            "https://preci.example/team.git",
        ] {
            assert_eq!(normal(other), same, "{other}");
        }
        for other in [
            "http://preci.example/team",
            "https://preci.example:8443/team",
            "https://preci.example/Team",
            "https://preci.example",
        ] {
            assert_ne!(normal(other), same, "{other}");
        }
    }
}
