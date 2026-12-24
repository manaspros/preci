//! Runs that outlast the tool call of a coding agent.
//!
//! An agent's shell tool gives a command a limited time. When it runs out, some agents kill the
//! command, and the run is lost. So under an agent `preci run` starts the checks in a background
//! process and only waits for it. Shortly before the time is up it hands the run over: it prints
//! the run's id and the command that waits for it, and ends with exit code 3.
//!
//! Until then the background process is on a leash: it notices when the command that waits for it
//! is gone (Ctrl C, a killed agent) and stops with all its checks. The leash is a lock that the
//! system frees when its holder ends.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use preci_core::git::Repo;
use preci_core::paths::PreciPaths;

use crate::pipeline::new_run_id;
use crate::pipeline::progress::SignOfLife;

const LEASH: &str = "leash";
const HANDED_OVER: &str = "handed-over";
const OUT: &str = "said-out.txt";
const ERR: &str = "said-err.txt";
const CODE: &str = "said-code";

/// Time to print the hand-over and end before the agent's own limit.
const SPARE: Duration = Duration::from_secs(15);

/// How long the agent that started this command waits for it. `None`: no agent did, so nobody
/// cuts the command short.
///
/// - `PRECI_AGENT_TIMEOUT`, such as `5m`: for any agent, by the person who knows its limit.
/// - Claude Code: `BASH_DEFAULT_TIMEOUT_MS`, else 2 minutes.
/// - Codex: 10 seconds is what a command gets when the model asks for no other limit.
/// - Others: 2 minutes. Their documentation gives no fixed limit.
pub(crate) fn patience(get: &dyn Fn(&str) -> Option<String>) -> Option<Duration> {
    let set = |name: &str| get(name).filter(|v| !v.is_empty());
    if let Some(limit) = set("PRECI_AGENT_TIMEOUT").and_then(|v| humantime::parse_duration(&v).ok())
    {
        return Some(less_spare(limit));
    }
    if set("CLAUDECODE").is_some() {
        let ms = set("BASH_DEFAULT_TIMEOUT_MS").and_then(|v| v.parse().ok());
        return Some(less_spare(Duration::from_millis(ms.unwrap_or(120_000))));
    }
    if set("CODEX_SANDBOX").is_some() {
        return Some(less_spare(Duration::from_secs(10)));
    }
    let other = ["CURSOR_AGENT", "COPILOT_AGENT"];
    other
        .iter()
        .any(|name| set(name).is_some())
        .then(|| less_spare(Duration::from_secs(120)))
}

fn less_spare(limit: Duration) -> Duration {
    // A short limit still leaves time for the checks.
    limit.saturating_sub(SPARE).max(limit / 10 * 8)
}

pub(crate) fn patience_now() -> Option<Duration> {
    patience(&|name| std::env::var(name).ok())
}

/// The exact command that waits for run `id`, and how much time to ask for.
pub(crate) fn how_to_wait(id: &str) -> String {
    format!(
        "Run `preci wait {id} --timeout 9m` and give that command 10 minutes. The checks keep running meanwhile, so don't start them again."
    )
}

/// What a command said, for the process that shows it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Said {
    pub out: String,
    pub err: String,
    pub code: i32,
}

impl Said {
    pub(crate) fn print(&self) -> i32 {
        use std::io::Write;
        let _ = std::io::stdout().write_all(self.out.as_bytes());
        let _ = std::io::stderr().write_all(self.err.as_bytes());
        self.code
    }

    /// Leave it for the process that waits.
    pub(crate) fn save(&self, dir: &Path) {
        let _ = std::fs::write(dir.join(OUT), &self.out);
        let _ = std::fs::write(dir.join(ERR), &self.err);
        // Last: its presence says that the two others are complete.
        let _ = preci_core::atomic::write(&dir.join(CODE), self.code.to_string().as_bytes());
    }

    fn load(dir: &Path) -> Option<Said> {
        let code = std::fs::read_to_string(dir.join(CODE)).ok()?;
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        Some(Said {
            out: read(OUT),
            err: read(ERR),
            code: code.trim().parse().ok()?,
        })
    }
}

/// How waiting for a background run ended.
pub(crate) enum Ended {
    Said {
        id: String,
        said: Said,
    },
    /// The run goes on without us.
    HandedOver {
        id: String,
    },
}

fn open(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

/// Start `preci run` with `args` in the background and wait for it, but not longer than
/// `patience`.
pub(crate) fn run(repo: &Repo, args: &[String], patience: Duration) -> std::io::Result<Ended> {
    let started = Instant::now();
    let id = new_run_id();
    let dir = PreciPaths::for_repo(repo).runs.join(&id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("started"), "")?;
    let leash = open(&dir.join(LEASH))?;
    leash.lock()?;
    let mut cmd: Command = preci_core::proc::command(std::env::current_exe()?);
    cmd.arg("run")
        .args(["--run-id", &id, "--leashed"])
        .args(args)
        .current_dir(&repo.root);
    repo.hand_over(&mut cmd);
    let mut child = preci_core::proc::spawn_detached(&mut cmd)?;
    let _life = SignOfLife::of(&dir, &id);
    loop {
        if let Some(said) = Said::load(&dir) {
            return Ok(Ended::Said { id, said });
        }
        if let Some(status) = child.try_wait()? {
            // It may have finished between the two looks.
            let said = Said::load(&dir).unwrap_or_else(|| Said {
                err: format!(
                    "preci: the background run {id} ended without a result ({status}). Run `preci doctor`.\n"
                ),
                code: 1,
                ..Said::default()
            });
            return Ok(Ended::Said { id, said });
        }
        if started.elapsed() >= patience {
            std::fs::write(dir.join(HANDED_OVER), "")?;
            return Ok(Ended::HandedOver { id });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// In the background process: resolves when the command that waits for this run is gone without
/// having handed it over.
pub(crate) async fn leash_cut(dir: PathBuf) {
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let Ok(file) = open(&dir.join(LEASH)) else {
            continue;
        };
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => {}
            // Freed. The note is written before that.
            Ok(()) if dir.join(HANDED_OVER).exists() => return std::future::pending().await,
            Ok(()) => return,
            Err(TryLockError::Error(_)) => return std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(vars: &[(&str, &str)]) -> Option<Duration> {
        patience(&|name| {
            let found = vars.iter().find(|(n, _)| *n == name)?;
            Some(found.1.to_string())
        })
    }

    #[test]
    fn each_agent_has_its_own_limit() {
        let secs = |s| Some(Duration::from_secs(s));
        assert_eq!(of(&[]), None);
        assert_eq!(of(&[("CLAUDECODE", "1")]), secs(105));
        assert_eq!(
            of(&[("CLAUDECODE", "1"), ("BASH_DEFAULT_TIMEOUT_MS", "300000")]),
            secs(285)
        );
        assert_eq!(of(&[("CODEX_SANDBOX", "seatbelt")]), secs(8));
        assert_eq!(of(&[("CURSOR_AGENT", "1")]), secs(105));
        assert_eq!(of(&[("PRECI_AGENT_TIMEOUT", "10m")]), secs(585));
    }
}
