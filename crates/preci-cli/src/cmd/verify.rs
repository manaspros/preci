//! `preci verify`: run the checks on a clean copy of `HEAD` and send the signed result.
//!
//! The push hooks do the same through [`crate::verify`]. They start `--submit` in the background,
//! and in `mode: async` the whole command.

use std::time::Duration;

use clap::Args;
use preci_core::git::Repo;

use super::store::fail;
use crate::output::{OutputMode, current_mode, render, use_color};
use crate::pipeline::PipelineOpts;
use crate::resolve::head_of;
use crate::verify::outbox::{self, Sent};
use crate::verify::{How, remarks, run_verified_as, save_for_sending};

#[derive(Args, Debug)]
pub struct VerifyArgs {
    /// Run the approved checks and ignore your edits to `.preci.yml`.
    #[arg(long)]
    pub approved: bool,
    /// Do not send the result to the server.
    #[arg(long)]
    pub no_submit: bool,
    /// Start over with a new worktree instead of reusing the last one.
    #[arg(long)]
    pub fresh: bool,
    /// Send the saved result for this commit. preci starts this in the background.
    #[arg(long, hide = true, value_name = "SHA")]
    pub submit: Option<String>,
    /// With `--submit`: wait until the remote has the commit.
    #[arg(long, hide = true, requires = "submit")]
    pub wait_remote: bool,
    /// The remote to watch. Default: all of them.
    #[arg(long, hide = true)]
    pub remote: Option<String>,
    /// Used by the push hooks to give a background run its id.
    #[arg(long, hide = true)]
    pub run_id: Option<String>,
    /// Print the short digest meant for coding agents.
    #[arg(long, hide = true)]
    pub agent: bool,
}

pub fn verify(args: VerifyArgs) -> i32 {
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => return fail(super::NOT_A_REPO.trim_start_matches("preci: ")),
        Err(e) => return fail(format!("{e:#}. Run `preci doctor`.")),
    };
    if let Some(commit) = &args.submit {
        return submit(&repo, commit, &args);
    }
    let mode = current_mode(args.agent);
    let opts = PipelineOpts {
        agent: mode == OutputMode::Agent,
        run_id: args.run_id.clone(),
        on_event: super::run::progress_sink(mode),
        ..PipelineOpts::default()
    };
    let how = How {
        approved: args.approved,
        fresh: args.fresh,
        unsigned: args.no_submit,
    };
    let done = head_of(&repo).and_then(|head| {
        let run = super::runtime().block_on(run_verified_as(&repo, &head, opts, how))?;
        Ok((head, run))
    });
    let (head, run) = match done {
        Ok(done) => done,
        Err(e) => return super::run::explain_no_run(&repo, args.run_id.as_deref(), &e),
    };
    let outcome = &run.outcome;
    print!(
        "{}",
        render(&outcome.report, mode, &outcome.notes, use_color())
    );
    for line in remarks(&run) {
        println!("{line}");
    }
    match save_for_sending(&repo, &head, &run) {
        Ok(true) => send(&repo, &head, args.remote.as_deref()),
        Ok(false) => {}
        Err(e) => eprintln!("preci: the result was not sent: {e:#}. Run `preci doctor`."),
    }
    outcome.exit_code
}

/// Send the result now when the remote has the commit, else once it is pushed.
fn send(repo: &Repo, commit: &str, remote: Option<&str>) {
    let short = &commit[..commit.len().min(7)];
    if outbox::is_pushed(repo, commit, remote) != Some(true) {
        match outbox::start_sender(repo, commit, remote) {
            Ok(()) => println!(
                "preci: {short} is not pushed yet. The result is sent if you push it within 2 minutes. Later, run `preci verify` again."
            ),
            Err(e) => eprintln!("preci: {e}. Push {short}, then run `preci verify`."),
        }
        return;
    }
    match outbox::send(repo, commit, Duration::ZERO) {
        Sent::Accepted(url) => {
            let at = url.map(|u| format!(": {u}")).unwrap_or_default();
            println!("preci: the org server accepted the result for {short}{at}");
        }
        Sent::Not(problem) => println!("preci: the result for {short} was {problem}"),
        Sent::Gone => {}
    }
}

/// `--submit`, which has no terminal: failures go to the hook error log.
fn submit(repo: &Repo, commit: &str, args: &VerifyArgs) -> i32 {
    let done = if args.wait_remote {
        outbox::deliver(repo, commit, args.remote.as_deref())
    } else {
        match outbox::send(repo, commit, Duration::ZERO) {
            Sent::Not(problem) => Err(problem),
            Sent::Accepted(_) | Sent::Gone => Ok(()),
        }
    };
    match done {
        Ok(()) => 0,
        Err(problem) => {
            super::hook::log_error("verify", Some(&repo.root), "submit", &problem);
            fail(problem)
        }
    }
}
