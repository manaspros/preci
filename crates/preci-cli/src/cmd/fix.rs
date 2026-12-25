//! `preci fix`: see [`crate::fix`].

use clap::Args;
use preci_core::report::{count_of, name_some};

use super::run::{explain_no_run, progress_sink};
use super::store::fail;
use crate::fix::NothingFailed;
use crate::fix::state::{Phase, Refused, Store};
use crate::output::{OutputMode, current_mode, render, use_color};

#[derive(Args, Debug)]
pub struct FixArgs {
    /// The check to repair. Without it: what failed in the last run.
    pub check: Option<String>,
    /// Put the files, and what was staged, back as they were before the last fix. Again: redo it.
    #[arg(long, conflicts_with = "check")]
    pub undo: bool,
    /// With `--undo`: also replace what may be somebody's work, such as files edited after the fix.
    #[arg(long, requires = "undo")]
    pub force: bool,
    /// Keep the files as they are now: after a fix that was cut short, or an undo with `--force`.
    #[arg(long, conflicts_with_all = ["check", "undo"])]
    pub keep: bool,
    /// Print the short digest meant for coding agents.
    #[arg(long)]
    pub agent: bool,
}

pub fn fix(args: FixArgs) -> i32 {
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => return fail(super::NOT_A_REPO.trim_start_matches("preci: ")),
        Err(e) => return fail(format!("{e:#}. Run `preci doctor`.")),
    };
    if !preci_agents::settings::load_default().fix {
        return fail("`preci fix` is off. Turn it on with `preci add fix`.");
    }
    if args.undo || args.keep {
        let done = Store::open(&repo).and_then(|store| match args.undo {
            true => undo(&store, args.force),
            false => keep(&store),
        });
        return match done {
            Ok(said) => {
                println!("preci: {said}.");
                0
            }
            Err(e) => fail(format!("{e:#}.")),
        };
    }
    let mode = current_mode(args.agent);
    let agent = mode == OutputMode::Agent;
    let fixed = super::runtime().block_on(crate::fix::run(
        &repo,
        args.check.as_deref(),
        agent,
        progress_sink(mode),
    ));
    match fixed {
        Ok(fixed) => {
            let outcome = &fixed.outcome;
            if agent {
                // Both together stay within what an agent gets to read.
                let said = fixed.said.text(Some(FIX_CHARS));
                let room = preci_digest::MAX_CHARS.saturating_sub(said.chars().count() + 1);
                let digest = preci_digest::render_agent_with_logs_within(&outcome.report, room);
                println!("{said}{digest}");
            } else {
                let digest = render(&outcome.report, mode, &outcome.notes, use_color());
                print!("{}{digest}", fixed.said.text(None));
            }
            fixed.exit_code
        }
        Err(e) if e.is::<NothingFailed>() => {
            println!("preci: {e}.");
            0
        }
        Err(e) if e.is::<Refused>() => fail(format!("{e}.")),
        Err(e) => explain_no_run(&repo, None, &e),
    }
}

/// Of the digest's characters, those for what the fix did.
const FIX_CHARS: usize = 900;

fn undo(store: &Store<'_>, force: bool) -> anyhow::Result<String> {
    let done = store.undo(force)?;
    if done.files.is_empty() && !done.index {
        return Ok("the fix had changed nothing, so there was nothing to put back".into());
    }
    let mut what = Vec::new();
    if !done.files.is_empty() {
        let count = count_of(done.files.len(), "file");
        what.push(format!("{count} ({})", name_some(&done.files)));
    }
    if done.index {
        what.push("what was staged".into());
    }
    let copies = done.copies.map_or_else(String::new, |(files, folder)| {
        format!(
            ". Copies of what this took out ({}) are in `{}`",
            name_some(&files),
            preci_core::paths::shown(&folder)
        )
    });
    Ok(format!(
        "put back {}{copies}. To bring the fix back, run `preci fix --undo` again",
        what.join(" and ")
    ))
}

fn keep(store: &Store<'_>) -> anyhow::Result<String> {
    let saved = store.load()?;
    if saved.as_ref().is_some_and(|s| s.phase == Phase::Undoing) {
        return Err(Refused(
            "an undo was cut short, and some files are back while others are not. To go on with it, run `preci fix --undo`".into(),
        )
        .into());
    }
    if let Some(saved) = saved.as_ref().filter(|s| !s.taken.is_empty()) {
        let taken = name_some(&saved.taken);
        store.give_up(saved.clone())?;
        return Ok(format!(
            "kept the files as they are. Until the next `preci fix`, `preci fix --undo` still brings back what the undo took out ({taken})"
        ));
    }
    let Some(saved) = saved.filter(|s| s.phase == Phase::Running) else {
        return Err(Refused(
            "no fix was cut short, so there is nothing to decide. To take back the last one, run `preci fix --undo`".into(),
        )
        .into());
    };
    // Nobody knows by now which of the changes are the fix's own.
    Ok(match store.finish(saved, true)? {
        Some(_) => {
            "kept the files as they are. `preci fix --undo --force` still puts them back".into()
        }
        None => "the fix had changed nothing. Run `preci fix` to try again".to_string(),
    })
}
