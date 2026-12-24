//! What a person at the host's terminal agreed to, with `preci host trust`.
//!
//! The server alone must not decide what a host runs. Whoever controls it could offer a repo of
//! their own, whose default branch names their own commands and their own policy key. So the host
//! keeps, for each server, the policy keys and the repos that a person confirmed. The policy itself
//! may change without asking again: "this machine runs whatever the signed org policy says".
//!
//! The file is not tamper-proof, like `trusted-commands.json`: see [`crate::trust`].

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use preci_attest::keys::PublicKey;
use preci_client::bundle::current_bundle;
use preci_client::http::same_server;
use preci_client::state::{Saved, lock, read_json};
use preci_core::config::OrgRef;
use preci_core::repo_name::RepoName;
use preci_core::report::Compliance;
use serde::{Deserialize, Serialize};

use super::Refusal;
use crate::resolve::{Resolved, org_of};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostTrust {
    pub server: String,
    /// Fingerprints of the keys that may sign the policy.
    pub keys: Vec<String>,
    /// `github.com/acme/web` for one repo, `github.com/acme/` for all of an owner's.
    pub repos: Vec<String>,
    pub at: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    servers: BTreeMap<String, HostTrust>,
}

fn file() -> Result<PathBuf> {
    Ok(super::state()?.join("trusted-hosts.json"))
}

/// `None` when nobody agreed to anything for this server yet, or the file is damaged.
pub fn load(server: &str) -> Result<Option<HostTrust>> {
    Ok(all()?.into_iter().find(|t| t.server == server))
}

pub fn all() -> Result<Vec<HostTrust>> {
    Ok(match read_json::<TrustFile>(&file()?) {
        Saved::Found(file) => file.servers.into_values().collect(),
        Saved::Missing | Saved::Damaged => Vec::new(),
    })
}

/// Only `preci host trust` may call this, after the person typed the code.
pub(crate) fn save(trust: HostTrust) -> Result<()> {
    let path = file()?;
    let failed = |e: std::io::Error| {
        anyhow!(
            "could not write {}: {e}. Check that the folder is writable, then run `preci host trust {}`",
            path.display(),
            trust.server
        )
    };
    let _lock = lock(&path).map_err(failed)?;
    let mut file = match read_json::<TrustFile>(&path) {
        Saved::Found(file) => file,
        Saved::Missing | Saved::Damaged => TrustFile::default(),
    };
    file.servers.insert(trust.server.clone(), trust.clone());
    preci_core::atomic::write(&path, serde_json::to_vec_pretty(&file)?).map_err(failed)
}

/// Stop being a build host, for every server.
pub(crate) fn forget_all() -> Result<()> {
    let path = file()?;
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(anyhow!(
            "could not delete {}: {e}. Delete that file, then run `preci host status`",
            path.display()
        )),
        _ => Ok(()),
    }
}

/// What `--repo` means: `acme`, `gitlab.com/acme`, `acme/web` or `gitlab.com/acme/web`.
pub fn parse_repo(text: &str) -> Result<String> {
    let text = text.trim().trim_end_matches('/');
    let owner = |host: &str, name: &str| {
        // The rules for names are those of a repo.
        let repo = RepoName::parse(&format!("{host}/{name}/x"))?;
        repo.to_string().strip_suffix('x').map(str::to_string)
    };
    let found = match text.split_once('/') {
        None => owner("github.com", text),
        // Owners on GitHub have no dot in their name, and hosts have one.
        Some((host, name)) if host.contains('.') && !name.contains('/') => owner(host, name),
        Some(_) => RepoName::parse(text).map(|repo| repo.to_string()),
    };
    match found {
        Some(repo) => Ok(repo),
        None => bail!(
            "`{}` is no owner and no repo. Use names like `acme`, `acme/web` or `gitlab.com/acme/web`",
            text.escape_debug()
        ),
    }
}

/// `github.com/acme/web`, or `every repo of github.com/acme`.
pub fn describe_repo(pin: &str) -> String {
    match pin.strip_suffix('/') {
        Some(owner) => format!("every repo of {owner}"),
        None => pin.to_string(),
    }
}

impl HostTrust {
    pub fn command(&self) -> String {
        format!("preci host trust {}", self.server)
    }

    /// Before anything is fetched.
    pub fn check_repo(&self, repo: &RepoName) -> Result<(), Refusal> {
        let name = repo.to_string();
        let covered = |pin: &String| match pin.ends_with('/') {
            true => name.starts_with(pin.as_str()),
            false => *pin == name,
        };
        if self.repos.iter().any(covered) {
            return Ok(());
        }
        let mut repos: Vec<String> = self.repos.clone();
        repos.push(name.clone());
        let flags: Vec<String> = repos
            .iter()
            .map(|r| format!(" --repo {}", r.trim_end_matches('/')))
            .collect();
        Err(Refusal(format!(
            "the server offered a job for {name}, which nobody allowed on this host. If it should serve that repo, a person has to run this on the host: {}{}",
            self.command(),
            flags.concat()
        )))
    }

    /// Whether the config of this repo is one that the person agreed to: made from the policy of
    /// this server, and signed with a key they confirmed.
    pub(crate) fn check_policy(
        &self,
        repo: &preci_core::git::Repo,
        resolved: &Resolved,
        name: &RepoName,
    ) -> Result<(), Refusal> {
        let refuse = |why: String| Err(Refusal(why));
        let org = match org_of(repo) {
            Ok(Some((org, _))) => org,
            Ok(None) => {
                return refuse(format!(
                    "`.preci.yml` on the default branch of {name} has no `org` block, so there is no approved policy. Run `preci propose` in that repo to add it"
                ));
            }
            Err(e) => return refuse(format!("{e:#}")),
        };
        if !same_server(&org.server, &self.server) {
            return refuse(format!(
                "{name} belongs to the org server {:?}, and this host works for {}",
                org.server, self.server
            ));
        }
        let mine = |key: &String| {
            PublicKey::parse(key).is_ok_and(|key| self.keys.contains(&key.fingerprint()))
        };
        let confirmed = OrgRef {
            server: org.server.clone(),
            bundle_keys: org
                .bundle_keys
                .iter()
                .filter(|k| mine(k))
                .cloned()
                .collect(),
        };
        if confirmed.bundle_keys.is_empty() {
            return refuse(format!(
                "{name} takes its policy from a key that nobody confirmed on this host. If the org changed its key, a person has to run this on the host: {}",
                self.command()
            ));
        }
        let Some(context) = &resolved.org else {
            let why = resolved.notes.first().cloned().unwrap_or_default();
            return refuse(format!("there is no approved policy to run: {why}"));
        };
        // The repo can list more keys than the person saw. The bundle in use, which was just
        // saved, must open with one of theirs.
        let opened = current_bundle(&confirmed, false);
        if opened.payload().map(|b| b.version) != Some(context.bundle_version) {
            return refuse(format!(
                "the org policy (version {}) is signed with a key that nobody confirmed on this host. If the org changed its key, a person has to run this on the host: {}",
                context.bundle_version,
                self.command()
            ));
        }
        if context.repo != *name {
            return refuse(format!(
                "the checks were worked out for {}, not for {name}",
                context.repo
            ));
        }
        if let Some(why) = &context.outdated {
            return refuse(why.clone());
        }
        if resolved.compliance != Compliance::Compliant {
            return refuse(format!(
                "the org policy (version {}) has expired or is out of date. Ask an admin to release it again",
                context.bundle_version
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trust(repos: &[&str]) -> HostTrust {
        HostTrust {
            server: "https://preci.example.com".into(),
            keys: vec![],
            repos: repos.iter().map(|r| parse_repo(r).unwrap()).collect(),
            at: 0,
        }
    }

    #[test]
    fn owners_and_repos_are_told_apart() {
        for (text, pin) in [
            ("acme", "github.com/acme/"),
            ("Acme/", "github.com/acme/"),
            ("acme/web", "github.com/acme/web"),
            ("github.com/acme", "github.com/acme/"),
            (
                "gitlab.example.com/group/sub/app",
                "gitlab.example.com/group/sub/app",
            ),
        ] {
            assert_eq!(parse_repo(text).unwrap(), pin, "{text}");
        }
        for text in ["", "a b", "-x y/z", "../..", "acme/..", "\u{1b}[2J"] {
            assert!(parse_repo(text).is_err(), "{text}");
        }
    }

    #[test]
    fn an_owner_covers_its_own_repos_only() {
        let allowed = |pins: &[&str], repo: &str| {
            let repo = RepoName::parse(repo).unwrap();
            trust(pins).check_repo(&repo).is_ok()
        };
        assert!(allowed(&["acme"], "github.com/acme/web"));
        assert!(!allowed(&["acme"], "github.com/acme-evil/web"));
        assert!(!allowed(&["acme"], "gitlab.com/acme/web"));
        assert!(allowed(&["acme/web"], "acme/web"));
        assert!(!allowed(&["acme/web"], "acme/web2"));
        assert!(!allowed(&[], "acme/web"));
        let evil = RepoName::parse("evil/x").unwrap();
        let Err(Refusal(why)) = trust(&["acme"]).check_repo(&evil) else {
            panic!("allowed");
        };
        assert!(
            why.ends_with("preci host trust https://preci.example.com --repo github.com/acme --repo github.com/evil/x"),
            "{why}"
        );
    }
}
