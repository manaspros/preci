//! `preci add` and `preci remove` for the parts that are only a switch and are off until added:
//! `ci`, `stats` and `fix`. Removing one also removes what it kept.

use preci_agents::settings::{FlagOnPart, set_switch};
use preci_agents::{ApplyOpts, Error, RemoveOpts, apply_with, remove_in};
use preci_core::paths::{PreciPaths, shown};
use preci_index::Index;

use super::add::install_ctx;
use crate::install_state::look;
use crate::parts::{AddOpts, PartOutcome, Status};

pub(crate) fn add_ci(opts: AddOpts) -> PartOutcome {
    add("ci", "`preci ci` is ready. It uses your `gh`.", opts)
}

pub(crate) fn remove_ci(dry_run: bool) -> PartOutcome {
    remove("ci", "the saved hosted logs of this repo", dry_run, || {
        let Some(repo) = super::open_repo()? else {
            return Ok(());
        };
        let paths = PreciPaths::for_repo(&repo);
        if !paths.index_db.is_file() {
            return Ok(());
        }
        for id in Index::open(&paths.index_db)?.forget_hosted()? {
            match std::fs::remove_dir_all(paths.runs.join(id)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    })
}

pub(crate) fn add_stats(opts: AddOpts) -> PartOutcome {
    add(
        "stats",
        "preci counts from now on. See it with `preci stats`.",
        opts,
    )
}

pub(crate) fn remove_stats(dry_run: bool) -> PartOutcome {
    remove(
        "stats",
        "the numbers `preci stats` counted",
        dry_run,
        super::stats::forget,
    )
}

pub(crate) fn add_fix(opts: AddOpts) -> PartOutcome {
    let ready = "`preci fix` repairs what a formatter or linter finds, when you ask for it.";
    add("fix", ready, opts)
}

pub(crate) fn remove_fix(dry_run: bool) -> PartOutcome {
    // The saved state is the only way back from a fix that was cut short.
    if let Ok(Some(repo)) = super::open_repo()
        && crate::fix::state::unfinished(&repo)
    {
        return PartOutcome::failed(
            "a fix was cut short in this repo, and removing the part would delete the saved files. Run `preci fix --undo` or `preci fix --keep` first, then `preci remove fix`.".into(),
        );
    }
    let what = "the files saved for `preci fix --undo` in this repo";
    let mut out = remove("fix", what, dry_run, || match super::open_repo()? {
        Some(repo) => crate::fix::state::delete(&repo),
        None => Ok(()),
    });
    let copies = match super::open_repo() {
        Ok(Some(repo)) => crate::fix::state::copies(&repo),
        _ => Vec::new(),
    };
    if !copies.is_empty() {
        let all: Vec<String> = copies.iter().map(|c| format!("`{}`", shown(c))).collect();
        out.message.push_str(&format!(
            " Copies of files that an undo took out stay in {}. Delete them when you don't need them.",
            all.join(", ")
        ));
    }
    out
}

fn add(part: &'static str, ready: &str, opts: AddOpts) -> PartOutcome {
    let result = install_ctx().and_then(|ctx| {
        let apply = ApplyOpts {
            dry_run: opts.dry_run,
            keep_changed: opts.keep_changed,
        };
        Ok(apply_with(&[&FlagOnPart(part)], &ctx, apply)?)
    });
    match result {
        Ok(changes) => {
            let mut out = PartOutcome::new(Status::Installed);
            out.diffs = changes.diffs.iter().map(ToString::to_string).collect();
            out.notes = changes.notes;
            out.message = if opts.dry_run {
                format!("preci: dry run, nothing was changed. Run `preci add {part}` to install.")
            } else {
                format!("preci: {ready} Undo it any time with `preci remove {part}`.")
            };
            out
        }
        Err(e) => PartOutcome::failed(format!("{e:#}")),
    }
}

fn remove(
    part: &'static str,
    what: &str,
    dry_run: bool,
    clean: impl FnOnce() -> anyhow::Result<()>,
) -> PartOutcome {
    let result = install_ctx().and_then(|ctx| {
        let was_on = look(&ctx)?.part(part).on;
        let undo = RemoveOpts {
            dry_run,
            ..RemoveOpts::default()
        };
        let mut diffs = match remove_in(part, &ctx, &undo) {
            Ok(changes) => changes.diffs,
            Err(Error::NothingInstalled { .. }) => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        // Switched on by hand in the settings file: there is no record to undo.
        let still_on = if dry_run {
            diffs.is_empty() && was_on
        } else {
            look(&ctx)?.part(part).on
        };
        if still_on {
            diffs.push(set_switch(&ctx.config_dir, part, false, dry_run)?);
        }
        if !dry_run {
            clean()?;
        }
        Ok((diffs, was_on))
    });
    match result {
        Ok((diffs, was_on)) => {
            let mut out = PartOutcome::removed(&diffs, dry_run);
            out.message = if dry_run {
                format!(
                    "preci: dry run, nothing was changed. `preci remove {part}` also deletes {what}."
                )
            } else if was_on {
                format!(
                    "preci: {part} is off and {what} are gone. Run `preci add {part}` to turn it on again."
                )
            } else {
                format!("preci: {part} was not on. Run `preci add {part}` to turn it on.")
            };
            out
        }
        Err(e) => PartOutcome::failed(format!("{e:#}")),
    }
}
