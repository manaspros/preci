//! The parts that are not installed for an agent: shared checks, evals, build hosts and the org
//! server. The first two and the server's address are lines of `.preci.yml`, which count for
//! everyone once they are merged. So these are read from there, and no record is kept.

use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use preci_agents::{FileDiff, InstallCtx};
use preci_core::config::{Config, Where, parse_config};
use preci_core::git::Repo;
use preci_core::repo_name::RepoName;

use crate::parts::{PartOutcome, Status};
use crate::{repo_file, resolve, shared};

const CONFIG: &str = ".preci.yml";

/// What there is of one of these parts.
#[derive(Default)]
pub(crate) struct Found {
    pub on: bool,
    /// Which repo, server or checks it is about.
    pub notes: Vec<String>,
}

/// Look, without the network.
pub(crate) fn look(name: &str, ctx: &InstallCtx) -> Found {
    let here = ctx.repo.as_ref().and_then(|repo| {
        let text = std::fs::read_to_string(repo.root.join(CONFIG)).ok()?;
        parse_config(&text).ok()
    });
    let here = here.as_ref();
    let repo = ctx.repo.as_ref();
    let about = |on: Option<String>| Found {
        on: on.is_some(),
        notes: on.into_iter().collect(),
    };
    match name {
        "shared" => {
            let merged = repo.and_then(|repo| resolve::shared_of(repo).ok().flatten());
            let edited = here.and_then(|config| config.shared.clone());
            about(match (merged, edited) {
                (Some(m), Some(e)) if m == e => Some(format!("shared: uses {}", shared::shown(&m))),
                (Some(m), _) => Some(format!(
                    "shared: uses {} until your edit of .preci.yml is merged",
                    shared::shown(&m)
                )),
                (None, Some(e)) => Some(format!(
                    "shared: uses {} once .preci.yml is merged",
                    shared::shown(&e)
                )),
                (None, None) => None,
            })
        }
        "server" => {
            let merged = repo.and_then(|repo| resolve::org_of(repo).ok().flatten());
            let org = merged.map(|(org, _)| org);
            let org = org.or_else(|| here.and_then(|config| config.org.clone()));
            about(org.map(|org| format!("server: {}", org.server)))
        }
        "evals" => {
            let names = here.map(evals_of).unwrap_or_default();
            about((!names.is_empty()).then(|| format!("evals: {}", names.join(", "))))
        }
        "hosts" => {
            let trusted = crate::host::trust::all().unwrap_or_default();
            let servers: Vec<String> = trusted.into_iter().map(|t| t.server).collect();
            let on_hosts: Vec<&str> = here
                .into_iter()
                .flat_map(|config| &config.checks)
                .filter(|(_, def)| def.r#where == Where::Host)
                .map(|(name, _)| name.as_str())
                .collect();
            let mut notes = Vec::new();
            if !servers.is_empty() {
                notes.push(format!(
                    "hosts: this computer is a build host for {}",
                    servers.join(", ")
                ));
            }
            if !on_hosts.is_empty() {
                notes.push(format!("hosts: {} run there", on_hosts.join(", ")));
            }
            Found {
                on: !notes.is_empty(),
                notes,
            }
        }
        _ => Found::default(),
    }
}

fn evals_of(config: &Config) -> Vec<String> {
    let evals = config.checks.iter().filter(|(_, def)| def.eval.is_some());
    evals.map(|(name, _)| name.clone()).collect()
}

fn finished(result: Result<PartOutcome>) -> PartOutcome {
    result.unwrap_or_else(|e| PartOutcome::failed(format!("{e:#}")))
}

/// The repo here and its `.preci.yml`. The text is empty when there is none.
fn config_file() -> Result<(Repo, PathBuf, Option<String>)> {
    let repo = crate::cmd::open_repo()?.ok_or_else(|| {
        anyhow!(
            "this folder is not in a git repo, and this part belongs to one. Go to your repo, then run `git status`."
        )
    })?;
    let path = repo.root.join(CONFIG);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok((repo, path, Some(text))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((repo, path, None)),
        Err(e) => bail!("{CONFIG} could not be read: {e}. Fix that, then run `preci doctor`."),
    }
}

/// Write `new`, or delete the file when it is `None`.
fn write(
    path: &std::path::Path,
    old: Option<&str>,
    new: Option<&str>,
    dry_run: bool,
) -> Result<FileDiff> {
    if !dry_run {
        let done = match new {
            Some(new) => preci_core::atomic::write_users(path, new),
            None => std::fs::remove_file(path),
        };
        done.map_err(|e| {
            anyhow!("{CONFIG} could not be written: {e}. Check that you can write to it, then run `git status`.")
        })?;
    }
    let bytes = |text: Option<&str>| text.map(str::as_bytes).map(<[u8]>::to_vec);
    let (old, new) = (bytes(old), bytes(new));
    Ok(FileDiff::files(path, old.as_deref(), new.as_deref()))
}

fn by_hand(what: &str) -> anyhow::Error {
    anyhow!(
        "{CONFIG} is written in a way that preci can't change without touching the rest, so nothing was changed. {what} by hand, then run `preci doctor`."
    )
}

fn outcome(
    status: Status,
    diff: FileDiff,
    dry_run: bool,
    message: String,
    again: &str,
) -> PartOutcome {
    let mut out = match status {
        Status::Removed => PartOutcome::removed([&diff], dry_run),
        _ => PartOutcome::new(status),
    };
    if out.diffs.is_empty() {
        out.diffs = vec![diff.to_string()];
    }
    out.message = match dry_run {
        true => format!("preci: dry run, nothing was changed. Run `{again}` to do it."),
        false => message,
    };
    out
}

pub(crate) const NAME_HELP: &str =
    "Give it as owner/name, or host/owner/name, for example `preci add shared acme/ci-checks`.";

pub(crate) fn repo_name(text: &str) -> Result<RepoName> {
    RepoName::parse_plain(text.trim())
        .ok_or_else(|| anyhow!("that is not the name of a repo. {NAME_HELP}"))
}

/// `preci add shared <repo>`.
pub(crate) fn add_shared(name: Option<&str>, dry_run: bool) -> PartOutcome {
    finished((|| {
        let Some(name) = name else {
            bail!("shared checks come from a repo of yours. {NAME_HELP}");
        };
        let name = repo_name(name)?;
        let shown = shared::shown(&name);
        let (_, path, old) = config_file()?;
        let before = old.clone().unwrap_or_else(|| "version: 1\n".to_string());
        let config = parse_config(&before)?;
        if old.is_some() && config.shared.as_ref() == Some(&name) {
            let mut out = PartOutcome::new(Status::AlreadyInstalled);
            out.message = format!(
                "preci: this repo already uses the shared checks of {shown}. Stop with `preci remove shared`."
            );
            return Ok(out);
        }
        let new = repo_file::with_shared(&before, &shown);
        let new = repo_file::checked(&before, new, |config| config.shared = Some(name))
            .ok_or_else(|| by_hand(&format!("Add the line `shared: {shown}`")))?;
        let diff = write(&path, old.as_deref(), Some(&new), dry_run)?;
        let mut out = outcome(
            Status::Installed,
            diff,
            dry_run,
            format!(
                "preci: {CONFIG} now names the shared checks of {shown}. They count once that is merged to the default branch: run `preci propose`. On the first run, a person agrees to their commands: in Claude Code in the session, everywhere else with `preci approve policy`. Undo it with `preci remove shared`."
            ),
            &format!("preci add shared {shown}"),
        );
        if config.org.is_some() {
            out.notes.push(
                "preci: this repo has an org server, and its signed policy counts instead of shared checks. To see it, run `preci status`.".into(),
            );
        }
        Ok(out)
    })())
}

/// `preci remove shared`.
pub(crate) fn remove_shared(dry_run: bool) -> PartOutcome {
    finished((|| {
        let (repo, path, old) = config_file()?;
        let merged = resolve::shared_of(&repo).ok().flatten();
        let here = old.as_deref().map(parse_config).transpose()?;
        let (Some(old), Some(name)) = (old, here.and_then(|config| config.shared)) else {
            if let Some(name) = merged {
                bail!(
                    "your {CONFIG} no longer names shared checks, but the default branch still uses those of {}. To take it out there, run `preci propose`.",
                    shared::shown(&name)
                );
            }
            bail!("this repo uses no shared checks. To see what is on, run `preci add`.");
        };
        let new = repo_file::without(&old, None, "shared");
        let new = repo_file::checked(&old, new, |config| config.shared = None)
            .ok_or_else(|| by_hand("Remove the line that starts with `shared:`"))?;
        // What `preci add shared` alone made is not left behind.
        let new = (!repo_file::says_nothing(&new)).then_some(new);
        let diff = write(&path, Some(&old), new.as_deref(), dry_run)?;
        let next = if merged.is_some() {
            "They run until that is merged to the default branch: run `preci propose`. Once no repo here has used them for 30 days, `preci clean` deletes the copy."
        } else {
            if !dry_run {
                shared::forget(&name)?;
            }
            "The copy on this computer is deleted, too."
        };
        Ok(outcome(
            Status::Removed,
            diff,
            dry_run,
            format!(
                "preci: {CONFIG} no longer names the shared checks of {}. {next} Add them back with `preci add shared {}`.",
                shared::shown(&name),
                shared::shown(&name)
            ),
            "preci remove shared",
        ))
    })())
}

/// Something only a person can fill in: what to do, as text.
fn explained(reason: &str, message: &str, fix: &str) -> PartOutcome {
    let mut out = PartOutcome::new(Status::NotInstalled {
        reason: reason.into(),
        fix: fix.into(),
    });
    out.message = format!("preci: {message}");
    out
}

/// `preci add evals`.
pub(crate) fn add_evals() -> PartOutcome {
    explained(
        "an eval needs your own command and a budget",
        "an eval is a check that you describe in .preci.yml, because only you know its command and what it may cost:

checks:
  support-bot:
    run: [npx, promptfoo, eval, --output, preci-eval.json]
    kind: eval
    eval:
      tool: promptfoo
      output: preci-eval.json
      budget: { tokens: 200000 }

docs/reference/config.md lists the other keys. When it runs here, run `preci propose`.",
        "preci propose",
    )
}

/// `preci remove evals`: take the evals of this repo out of `.preci.yml`.
pub(crate) fn remove_evals(dry_run: bool) -> PartOutcome {
    finished((|| {
        let (_, path, old) = config_file()?;
        let config = old.as_deref().map(parse_config).transpose()?;
        let names = config.as_ref().map(evals_of).unwrap_or_default();
        let (Some(old), Some(config), false) = (old, config, names.is_empty()) else {
            bail!(
                "{CONFIG} of this repo has no evals. One that comes from shared checks is turned off there, under `disabled`. To see where each check comes from, run `preci status`."
            );
        };
        let new = if names.len() == config.checks.len() {
            repo_file::without(&old, None, "checks")
        } else {
            let cut = |text: String, name: &String| repo_file::without(&text, Some("checks"), name);
            names.iter().fold(old.clone(), cut)
        };
        let keep = |config: &mut Config| {
            config.checks.retain(|name, _| !names.contains(name));
            config.required_set.retain(|name| !names.contains(name));
        };
        let new = repo_file::checked(&old, new, keep)
            .ok_or_else(|| by_hand(&format!("Remove {}", names.join(", "))))?;
        let diff = write(&path, Some(&old), Some(&new), dry_run)?;
        Ok(outcome(
            Status::Removed,
            diff,
            dry_run,
            format!(
                "preci: {} removed from {CONFIG}. It counts for everyone once it is merged: run `preci propose`.",
                names.join(", ")
            ),
            "preci remove evals",
        ))
    })())
}

/// `preci add hosts`.
pub(crate) fn add_hosts() -> PartOutcome {
    explained(
        "a build host works for an org server, and a person has to agree at a terminal",
        "a build host is a computer that runs checks for others. It gets its work from an org server, so it needs one. On the computer that should be the host, run `preci host trust <server>`.",
        "preci host trust <server>",
    )
}

/// `preci remove hosts`: this computer stops being a build host.
pub(crate) fn remove_hosts(dry_run: bool) -> PartOutcome {
    finished((|| {
        let servers: Vec<String> = crate::host::trust::all()?
            .into_iter()
            .map(|trust| trust.server)
            .collect();
        if servers.is_empty() {
            bail!(
                "this computer is no build host. A check that runs on one has `where: host` in {CONFIG}. To see the checks, run `preci status`."
            );
        }
        if !dry_run {
            crate::host::trust::forget_all()?;
        }
        let mut out = PartOutcome::new(Status::Removed);
        out.message = match dry_run {
            true => {
                "preci: dry run, nothing was changed. Run `preci remove hosts` to do it.".into()
            }
            false => format!(
                "preci: this computer is no longer a build host for {}. A host that still runs stops with Ctrl+C. To become one again, run `preci host trust {}`.",
                servers.join(", "),
                servers[0]
            ),
        };
        Ok(out)
    })())
}

/// `preci add server`.
pub(crate) fn add_server() -> PartOutcome {
    explained(
        "a server is for orgs that want results nobody can make up, and an admin sets it up",
        "a server is optional: shared checks, hooks and pull requests work without one. It is for an org that wants signed results on its pull requests. An admin sets it up (docs/getting-started/org-self-host.md) and adds the `org` block to .preci.yml. Then each person runs `preci login <address>`.",
        "preci login <address>",
    )
}

/// `preci remove server`: log out, and take the `org` block out of `.preci.yml`.
pub(crate) fn remove_server(dry_run: bool) -> PartOutcome {
    finished((|| {
        let file = config_file().ok();
        let mut diffs = Vec::new();
        let mut words = Vec::new();
        if let Some((_, path, Some(old))) = &file
            && parse_config(old)?.org.is_some()
        {
            let new = repo_file::without(old, None, "org");
            let new = repo_file::checked(old, new, |config| config.org = None)
                .ok_or_else(|| by_hand("Remove the `org` block, and what needs it,"))?;
            diffs.push(write(path, Some(old), Some(&new), dry_run)?);
            words.push(format!(
                "{CONFIG} no longer names the server, which counts once it is merged: run `preci propose`."
            ));
        }
        if !dry_run {
            for server in preci_client::logout()? {
                words.push(format!("This computer is logged out of {server}."));
            }
        }
        if words.is_empty() && !dry_run {
            bail!(
                "no server is used here, and this computer is not logged in to one. To see what is on, run `preci add`."
            );
        }
        let mut out = PartOutcome::removed(&diffs, dry_run);
        out.message = match dry_run {
            true => "preci: dry run, nothing was changed. `preci remove server` also logs this computer out.".into(),
            false => format!("preci: {}", words.join(" ")),
        };
        Ok(out)
    })())
}
