//! Build hosts: running checks for other computers ([`serve`]), and asking for that ([`submit`]).
//!
//! A host runs code of other people as its own user. **It is not a sandbox**: an approved command
//! such as `npm test` runs whatever the commit holds. What preci does see to:
//!
//! * The server names a repo, a commit and checks. The commands come from the policy and from
//!   `.preci.yml` on the default branch, never from the server or the commit.
//! * A person at the host's terminal said whose repos it serves and which keys sign the policy
//!   ([`trust`]). The server can offer others, and gets a refusal.
//! * Outside a check, nothing of the commit runs: see [`mirror`].
//! * A check gets only the variables listed in [`env`].

pub mod env;
mod mirror;
pub mod serve;
pub(crate) mod status;
pub mod submit;
pub mod trust;

pub use submit::{HostAsk, HostDone, HostFailure, run_on_host};

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, anyhow};
use preci_client::state::state_dir;
use sha2::{Digest, Sha256};

/// The words every command about hosts uses for it.
pub const NO_SANDBOX: &str = "This is not a sandbox. The checks run code from other people's commits as your user, with everything that user can reach. Use an account, or a machine, that has no other secrets.";

/// Why a host won't do a job. Nothing of the job was run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Refusal(pub String);

/// What the host for `server` last wrote down, and whether it runs now.
pub(crate) fn status_of(server: &str) -> Result<(Option<status::HostStatus>, bool)> {
    Ok(status::look(&folder(server)?))
}

/// The folder of a host for one server, in the user's own preci folder.
fn folder(server: &str) -> Result<PathBuf> {
    Ok(state()?.join("hosts").join(short_hash(server)))
}

fn state() -> Result<PathBuf> {
    state_dir().ok_or_else(|| {
        anyhow!("this account has no config folder. Set HOME (APPDATA on Windows), then run `preci doctor`")
    })
}

/// A folder name for text from elsewhere, which could hold `..` or a name that Windows reserves.
fn short_hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))[..12].to_string()
}

/// Text from the server or a commit as part of a line that preci prints.
fn shown(names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|n| format!("{n:?}")).collect();
    names.join(", ")
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// How long to wait between two questions to the server.
fn every(normal: Duration) -> Duration {
    // Test hook (debug builds only, R7).
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("PRECI_TEST_POLL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    normal
}

/// Resolves when someone wants this process to end: Ctrl+C, or what a service manager sends.
async fn stop_asked() {
    tokio::select! {
        () = signalled() => {}
        () = stop_file() => {}
    }
}

#[cfg(unix)]
async fn signalled() {
    use tokio::signal::unix::{SignalKind, signal};
    let term = async {
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                term.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        r = tokio::signal::ctrl_c() => if r.is_err() { std::future::pending().await },
        () = term => {}
    }
}

#[cfg(windows)]
async fn signalled() {
    use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
    // Each one ends the wait; one that can't be listened to never does.
    macro_rules! heard {
        ($listen:expr) => {
            async {
                match $listen {
                    Ok(mut signal) => {
                        signal.recv().await;
                    }
                    Err(_) => std::future::pending().await,
                }
            }
        };
    }
    tokio::select! {
        r = tokio::signal::ctrl_c() => if r.is_err() { std::future::pending().await },
        () = heard!(ctrl_break()) => {}
        () = heard!(ctrl_close()) => {}
        () = heard!(ctrl_shutdown()) => {}
    }
}

/// Test hook (debug builds only, R7): a test on Windows can't press Ctrl+C in another process. The
/// file that `PRECI_TEST_STOP_FILE` names stands for it.
async fn stop_file() {
    #[cfg(debug_assertions)]
    if let Some(file) = std::env::var_os("PRECI_TEST_STOP_FILE") {
        while !std::path::Path::new(&file).exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        return;
    }
    std::future::pending().await
}
