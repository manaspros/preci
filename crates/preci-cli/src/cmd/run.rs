//! `preci run`: run the checks now, or start them in the background with `--detach`.

use std::io::IsTerminal;
use std::sync::Arc;

use clap::Args;
use preci_core::config::Trigger;
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::report::RunReport;
use preci_runner::RunEvent;

use crate::background::{self, Ended, Said};
use crate::output::{OutputMode, current_mode, render, use_color};
use crate::pipeline::progress::SignOfLife;
use crate::pipeline::{
    EventSink, PipelineError, PipelineOpts, mark_blocked, mark_failed, mark_info, new_run_id,
    run_pipeline_full,
};

#[derive(Args, Debug)]
pub struct RunArgs {
    /// Run only these checks (comma-separated names), also when their `paths` didn't change.
    #[arg(long, value_delimiter = ',')]
    pub only: Vec<String>,
    /// Run every check that can run here, also those whose `paths` didn't change. One that is off,
    /// has a false `when`, is for another operating system or another machine, or waits for approval
    /// doesn't run, and the answer names it.
    #[arg(long)]
    pub all: bool,
    /// Run the checks also when they passed before with the same files. Use it after a change that
    /// git doesn't see, such as in `.env` or of an installed tool.
    #[arg(long)]
    pub fresh: bool,
    /// Check a clean copy of the last commit, as CI does: without files that git doesn't have, your
    /// uncommitted changes, and variables that only your shell sets. `setup` in .preci.yml installs
    /// the packages. With `--fresh` nothing of an earlier clean copy is used.
    #[arg(long)]
    pub clean: bool,
    /// Start the run in the background, print its id, and return. Use `preci wait` for the result.
    #[arg(long)]
    pub detach: bool,
    /// Print the short digest meant for coding agents.
    #[arg(long)]
    pub agent: bool,
    /// Print the run report as JSON.
    #[arg(long)]
    pub json: bool,
    // A command belongs to `Cli::typed`. This is only here to say so.
    /// Not taken: `preci run` starts no command.
    #[arg(hide = true, trailing_var_arg = true)]
    pub command: Vec<String>,
    /// Used by `--detach` to give the background run its id.
    #[arg(long, hide = true)]
    pub run_id: Option<String>,
    /// Used when an agent waits for the background run: it stops when that command is gone.
    #[arg(long, hide = true)]
    pub leashed: bool,
    /// Used by the hooks: the run is about a push.
    #[arg(long, hide = true)]
    pub for_push: bool,
    /// Used by the hooks: the run is about a pull request.
    #[arg(long, hide = true)]
    pub for_pr: bool,
    /// Used by the hooks: run the checks of the base branch, not an edit of them.
    #[arg(long, hide = true)]
    pub approved: bool,
}

pub fn run(args: RunArgs) -> i32 {
    if !args.command.is_empty() {
        return super::run_command::not_with_run(&args.command);
    }
    if args.all && !args.only.is_empty() {
        eprintln!(
            "preci: `--all` runs every check and `--only` runs just the ones you name, so use one of the two. For every check, run `preci run --all`."
        );
        return 1;
    }
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => {
            println!("{}", super::NOT_A_REPO);
            return 0;
        }
        Err(e) => {
            eprintln!("preci: {}", super::with_doctor(&e));
            return 1;
        }
    };
    if args.detach {
        return detach(&repo, &args);
    }

    let mode = current_mode(args.agent);
    if mode == OutputMode::Agent
        && !args.json
        && args.run_id.is_none()
        && let Some(patience) = background::patience_now()
        && !crate::machine::inside_a_check()
    {
        return in_background(&repo, &args, patience);
    }
    let dir = |id: &str| PreciPaths::for_repo(&repo).runs.join(id);
    let id = args.run_id.clone().unwrap_or_else(new_run_id);
    if args.run_id.is_some() {
        // Whoever started this process waits for it from now on, not only once the checks run.
        crate::alive::hold(&dir(&id));
    }
    let life =
        (!args.leashed && !std::io::stderr().is_terminal()).then(|| SignOfLife::of(&dir(&id), &id));
    let said = super::runtime().block_on(async {
        let run = run_here(&repo, &args, mode, &id);
        if !args.leashed {
            return Some(run.await);
        }
        // Dropping the run ends every check with all it started.
        tokio::select! {
            said = run => Some(said),
            () = background::leash_cut(dir(&id)) => None,
        }
    });
    drop(life);
    match said {
        Some(said) if args.leashed => {
            said.save(&dir(&id));
            said.code
        }
        Some(said) => said.print(),
        None => {
            mark_failed(&dir(&id), "the command that waited for it was stopped");
            1
        }
    }
}

/// Run the checks in the background, and wait for them as long as the agent lets us.
fn in_background(repo: &Repo, args: &RunArgs, patience: std::time::Duration) -> i32 {
    let mut rest = vec!["--agent".to_string()];
    if !args.only.is_empty() {
        rest.push(format!("--only={}", args.only.join(",")));
    }
    if args.fresh {
        rest.push("--fresh".to_string());
    }
    if args.all {
        rest.push("--all".to_string());
    }
    if args.clean {
        rest.push("--clean".to_string());
    }
    if args.approved {
        rest.push("--approved".to_string());
    }
    match background::run(repo, &rest, patience) {
        Ok(Ended::Said { id, mut said }) => {
            if let Some(report) = report_of(repo, &id) {
                said.out = crate::heavy::under(repo, &report, true, said.out);
            }
            said.print()
        }
        Ok(Ended::HandedOver { id }) => {
            println!(
                "preci: the checks take longer than your tool may wait, so run {id} goes on in the background. {}",
                background::how_to_wait(&id)
            );
            3
        }
        Err(e) => {
            eprintln!(
                "preci: could not start the background run: {e}. Run `preci run --json` instead, which stays in the foreground."
            );
            1
        }
    }
}

/// The report that the run `id` saved, if it did.
fn report_of(repo: &Repo, id: &str) -> Option<RunReport> {
    let file = PreciPaths::for_repo(repo).runs.join(id).join("report.json");
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

async fn run_here(repo: &Repo, args: &RunArgs, mode: OutputMode, id: &str) -> Said {
    let opts = PipelineOpts {
        only: args.only.clone(),
        all: args.all,
        clean: args.clean,
        trigger: match (args.for_push, args.for_pr) {
            (true, _) => Some(Trigger::Push),
            (false, true) => Some(Trigger::Pr),
            (false, false) => None,
        },
        agent: mode == OutputMode::Agent,
        run_id: Some(id.to_string()),
        on_event: progress_sink(mode),
        at: None,
        approved: args.approved,
        fresh: args.fresh,
        deadline: None,
        failed_there: None,
    };
    match run_pipeline_full(repo, opts).await {
        Ok(outcome) => {
            let mut said = Said {
                code: outcome.exit_code,
                ..Said::default()
            };
            if args.json {
                match serde_json::to_string_pretty(&outcome.report) {
                    Ok(text) => said.out = format!("{text}\n"),
                    Err(e) => said.err = format!("preci: could not print the report: {e}\n"),
                }
            } else {
                said.out = render(&outcome.report, mode, &outcome.notes, use_color());
                // The result of a background run may never be read.
                if args.run_id.is_none() || args.leashed {
                    crate::main_branch::shown(repo, &said.out);
                }
                // A background run can be handed over, and then `preci wait` reads the report.
                if args.run_id.is_none() {
                    let agent = mode == OutputMode::Agent;
                    said.out = crate::heavy::under(repo, &outcome.report, agent, said.out);
                }
            }
            said
        }
        Err(e) => why_no_run(repo, args.run_id.as_deref(), &e),
    }
}

/// Say why there is no report, also to whoever waits for the background run `run_id`. Returns the
/// exit code.
pub(super) fn explain_no_run(repo: &Repo, run_id: Option<&str>, e: &anyhow::Error) -> i32 {
    why_no_run(repo, run_id, e).print()
}

fn why_no_run(repo: &Repo, run_id: Option<&str>, e: &anyhow::Error) -> Said {
    let kind = e.downcast_ref::<PipelineError>();
    let friendly = matches!(
        kind,
        Some(PipelineError::NoChecks | PipelineError::NoCommits)
    );
    let waits = matches!(kind, Some(PipelineError::NotApproved(_)));
    if let Some(id) = run_id {
        // A background run must leave a verdict, or `preci wait` would wait for ever.
        let dir = PreciPaths::for_repo(repo).runs.join(id);
        if friendly {
            mark_info(&dir, &format!("preci: {e}"));
        } else if waits {
            mark_blocked(&dir, &format!("{e:#}"));
        } else {
            mark_failed(&dir, &format!("{e:#}"));
        }
    }
    if friendly {
        Said {
            out: format!("preci: {e}\n"),
            ..Said::default()
        }
    } else {
        Said {
            err: match e
                .chain()
                .any(|cause| cause.is::<preci_core::git::GitError>())
            {
                true => format!("preci: {}\n", super::with_doctor(e)),
                false => format!("preci: {e:#}\n"),
            },
            code: if waits { 2 } else { 1 },
            ..Said::default()
        }
    }
}

/// Progress lines for a person at a terminal. Everyone else only hears why nothing happens yet.
pub(super) fn progress_sink(mode: OutputMode) -> Option<EventSink> {
    if mode == OutputMode::Human && std::io::stderr().is_terminal() {
        return Some(Arc::new(progress));
    }
    Some(Arc::new(|event| {
        if let RunEvent::Waiting(name, why) = event {
            eprintln!("preci: {name}: {why}");
        }
    }))
}

/// One progress line per check, on stderr, so stdout stays the result.
fn progress(event: RunEvent) {
    match event {
        RunEvent::Started(name) => eprintln!("  … {name}"),
        RunEvent::Finished(done) => {
            use preci_core::report::CheckStatus::{Failed, Passed, TimedOut};
            let mark = match done.status {
                Passed => "✓",
                Failed | TimedOut => "✗",
                _ => "-",
            };
            eprintln!(
                "  {mark} {} ({:.1}s)",
                done.name,
                done.duration_ms as f64 / 1000.0
            );
        }
        RunEvent::Waiting(name, why) => eprintln!("  … {name}: {why}"),
        RunEvent::Line(..) => {}
    }
}

/// Start `preci run` again as a background process and print the run id.
fn detach(repo: &Repo, args: &RunArgs) -> i32 {
    let id = new_run_id();
    let dir = PreciPaths::for_repo(repo).runs.join(&id);
    if let Err(e) =
        std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(dir.join("started"), ""))
    {
        eprintln!(
            "preci: could not create {}: {e}. Check that the folder is writable, then run `preci doctor`.",
            preci_core::paths::shown(&dir)
        );
        return 1;
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("preci: could not find its own program file: {e}. Run `preci doctor`.");
            return 1;
        }
    };
    let mut cmd = preci_core::proc::command(exe);
    cmd.arg("run").arg("--run-id").arg(&id);
    if !args.only.is_empty() {
        cmd.arg("--only").arg(args.only.join(","));
    }
    if args.fresh {
        cmd.arg("--fresh");
    }
    if args.all {
        cmd.arg("--all");
    }
    if args.clean {
        cmd.arg("--clean");
    }
    if args.agent {
        cmd.arg("--agent");
    }
    if args.approved {
        cmd.arg("--approved");
    }
    cmd.current_dir(&repo.root);
    repo.hand_over(&mut cmd);
    match preci_core::proc::spawn_detached(&mut cmd) {
        Ok(_) => {
            println!("{id}");
            0
        }
        Err(e) => {
            eprintln!("preci: could not start the background run: {e}. Run `preci run` instead.");
            1
        }
    }
}
