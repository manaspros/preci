//! git that can be made to hang once it has made a build host's seat, so that a test can end the
//! job right then. Copy it to `git` in a folder first on `PATH`. Beside it, the file `real-git`
//! names the git to run, and while `hold` exists a `git worktree add` of a seat does not return;
//! `held` appears when one waits. Its files, not variables: the host passes few of those on.

use std::process::{Command, ExitCode};
use std::time::Duration;

fn main() -> ExitCode {
    let me = std::env::current_exe().expect("own path");
    let beside = me.parent().expect("own folder");
    let real = std::fs::read_to_string(beside.join("real-git")).expect("read real-git");
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let status = Command::new(real.trim())
        .args(&args)
        .status()
        .expect("start git");
    let has = |word: &str| args.iter().any(|a| a == word);
    let seat = has("worktree")
        && has("add")
        && args
            .iter()
            .any(|a| a.to_string_lossy().contains("base-job-"));
    if seat && beside.join("hold").exists() {
        std::fs::write(beside.join("held"), "").expect("write held");
        // Not forever: a test that fails must not leave this behind.
        for _ in 0..3000 {
            if !beside.join("hold").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1))
}
