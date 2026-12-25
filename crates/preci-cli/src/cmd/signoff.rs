//! `preci signoff`: say what signoff is, or with `--post` post the `preci` commit status for HEAD.
//!
//! The status normally comes from the push hooks. It can only be posted for a commit GitHub has,
//! which is after the push, so the hooks start a detached
//! `preci signoff --post --wait-remote <sha> --remote <remote>` that waits for the commit to
//! reach the remote and then posts. It never blocks the push; failures go to `hook-errors.log`.

use preci_core::proc::Held;
use std::time::{Duration, Instant};

use clap::Args;
use preci_agents::signoff::{
    StatusOutcome, WhyNot, add_text, default_push_remote, post_status, short_sha, why_not,
};
use preci_core::git::Repo;
use preci_core::proc::command;

use super::store::fail;

/// How often the remote is asked whether it has the commit yet, and for how long.
const POLL_EVERY: Duration = Duration::from_secs(3);
pub(crate) const POLL_FOR: Duration = Duration::from_secs(2 * 60);

#[derive(Args, Debug)]
pub struct SignoffArgs {
    /// Post the `preci` commit status for HEAD from the latest run of its files instead of saying what signoff is.
    #[arg(long)]
    pub post: bool,
    /// The remote whose GitHub repo gets the status. Default: where `git push` goes from the
    /// current branch, else `origin`.
    #[arg(long)]
    pub remote: Option<String>,
    /// Post the status for this commit instead of HEAD, after waiting (up to 2 minutes) for the
    /// remote to have it. Started by the push hooks.
    #[arg(long, value_name = "SHA", requires = "post")]
    pub wait_remote: Option<String>,
}

pub fn signoff(args: SignoffArgs) -> i32 {
    if !args.post {
        print!("{}", add_text());
        return 0;
    }
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => return fail(super::NOT_A_REPO.trim_start_matches("preci: ")),
        Err(e) => return fail(format!("{e:#}. Run `preci doctor`.")),
    };
    let waiting = args.wait_remote.is_some();
    // A waiting run has no terminal: its failures are written to the hook error log.
    let problem = |message: String| {
        if waiting {
            super::hook::log_error("signoff", Some(&repo.root), "post", &message);
        }
        fail(message)
    };
    let sha = match &args.wait_remote {
        Some(sha) => sha.clone(),
        None => match repo.head() {
            Ok(h) => h,
            Err(e) => return problem(format!("{e}")),
        },
    };
    let (report, config) = match super::hook::run_of(&repo, &sha) {
        Ok(Some(found)) => found,
        Ok(None) => return problem(super::store::NO_RUNS.to_string()),
        Err(e) => return problem(e),
    };
    // Before it waits for the remote. `post_status` asks again.
    match why_not(&repo, &report, &config, &sha) {
        Ok(None | Some(WhyNot::NotGreen)) => {}
        Ok(Some(why)) => {
            let why = why.note().unwrap_or_default();
            return problem(why.trim_start_matches("preci: ").to_string());
        }
        Err(e) => return problem(e.to_string()),
    }
    let remote = args
        .remote
        .clone()
        .unwrap_or_else(|| default_push_remote(&repo));
    if waiting && !wait_for_remote(&repo, &remote, &sha) {
        return problem(format!(
            "`{remote}` did not have commit {} within {} minutes, so no status was posted. Push it, then run `preci signoff --post`.",
            short_sha(&sha),
            POLL_FOR.as_secs() / 60
        ));
    }
    match post_status(&repo, &remote, &sha, &report, &config) {
        Ok(StatusOutcome::Posted) => {
            println!("preci: posted the `preci` commit status for {sha} to `{remote}`.");
            0
        }
        Ok(other) => {
            println!("{}", other.note().unwrap_or_default());
            0
        }
        Err(e) => problem(e.to_string()),
    }
}

/// How long one `git ls-remote` may take before it is stopped (a hung network must not leave
/// the poller stuck past its own deadline).
const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(20);

/// `git ls-remote <remote>`, never asking for credentials on a terminal and bounded in time.
/// `None` when it failed or timed out.
pub(crate) fn ls_remote(repo: &Repo, remote: &str) -> Option<String> {
    ask_remote(repo, &["ls-remote", remote], LS_REMOTE_TIMEOUT)
}

/// What git prints for `args`, a command that talks to a remote. It never asks for credentials on
/// a terminal. `None` when it failed or took longer than `limit`.
pub(crate) fn ask_remote(repo: &Repo, args: &[&str], limit: Duration) -> Option<String> {
    use preci_core::proc::{held_pipe_limit, read_beside};
    use std::process::Stdio;
    let mut child = repo
        .command()
        .args(args)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        // The poster of the status and the hooks: nobody could answer a window.
        .env("GCM_INTERACTIVE", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .held_spawn()
        .ok()?;
    // Drain stdout on its own thread so a long ref list cannot fill the pipe and stall git.
    let reader = read_beside(child.stdout.take());
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    // A program that git started may hold the pipe for longer than git ran.
    let text = reader.recv_timeout(held_pipe_limit()).ok()?.ok()?;
    status
        .success()
        .then(|| String::from_utf8_lossy(&text).into_owned())
}

pub(crate) fn poll_interval() -> Duration {
    // Test hook (debug builds only, R7).
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("PRECI_TEST_POLL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    POLL_EVERY
}

/// Ask `git ls-remote <remote>` until it lists `sha`, for up to [`POLL_FOR`].
fn wait_for_remote(repo: &Repo, remote: &str, sha: &str) -> bool {
    let deadline = Instant::now() + POLL_FOR;
    loop {
        let has =
            ls_remote(repo, remote).is_some_and(|refs| refs.lines().any(|l| l.starts_with(sha)));
        if has {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(poll_interval());
    }
}

/// Test hook (debug builds only, R7): record that a poster is being started for `sha` in the file
/// `PRECI_TEST_POLLER_LOG` names, so that a test can prove that none was started without waiting.
fn note_poller_start(_sha: &str) {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("PRECI_TEST_POLLER_LOG") {
        use std::io::Write;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path);
        if let Ok(mut log) = log {
            let _ = writeln!(log, "{_sha}");
        }
    }
}

/// Start `preci signoff --post --wait-remote <sha> --remote <remote>` in the background and
/// return at once. The push never waits for it.
pub(crate) fn spawn_status_post(repo: &Repo, sha: &str, remote: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = command(exe);
    cmd.args([
        "signoff",
        "--post",
        "--wait-remote",
        sha,
        "--remote",
        remote,
    ])
    .current_dir(&repo.root);
    repo.hand_over(&mut cmd);
    note_poller_start(sha);
    preci_core::proc::spawn_detached(&mut cmd)
        .map(drop)
        .map_err(|e| format!("could not start the signoff poster: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        let mut init = preci_core::proc::command("git");
        init.args(["init", "-q"]).arg(dir.path());
        assert!(
            preci_core::proc::Held::held_output(&mut init, preci_core::proc::Input::Nothing)
                .unwrap()
                .status
                .success()
        );
        let repo = Repo::discover(dir.path()).unwrap().unwrap();
        (dir, repo)
    }

    /// Nobody sits in front of this git, so no login window may open.
    #[test]
    fn a_git_that_nobody_watches_asks_nothing() {
        let (_dir, repo) = repo();
        let alias = ["-c", "alias.x=!echo $GCM_INTERACTIVE", "x"];
        let said = ask_remote(&repo, &alias, LS_REMOTE_TIMEOUT);
        assert_eq!(said.as_deref().map(str::trim), Some("never"));
    }

    #[test]
    fn a_program_that_holds_the_pipe_of_an_ended_git_is_not_waited_for() {
        let (_dir, repo) = repo();
        let alias = ["-c", "alias.x=!sleep 40 & echo hi", "x"];
        let started = Instant::now();
        let said = ask_remote(&repo, &alias, LS_REMOTE_TIMEOUT);
        assert!(started.elapsed() < Duration::from_secs(30), "{said:?}");
        assert_eq!(said, None);
    }
}
