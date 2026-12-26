//! git that can be made to hang once it has made a build host's seat, so that a test can end the
//! job right then. Copy it to `git` in a folder first on `PATH`. Beside it, the file `real-git`
//! names the git to run, and while `hold` exists a `git worktree add` of a seat does not return;
//! `held` appears when one waits. Its files, not variables: the host passes few of those on.
//!
//! With the file `fail-at` beside it, the call with that number fails, counted from 1, and so does the
//! same question later, as when a file stays locked. The calls in between work. With the file `once`
//! only the one call fails. `fail-with` has the exit code in its first line, then what git says.
//! `call-1` and so on hold each call as JSON. `fail-on` is a text: every call that has it fails.
//!
//! With the file `like-2.30` it is as old as preci takes it: `rev-parse` prints an option that it
//! doesn't know, and goes on. `--path-format` came with git 2.31.

use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Duration;

fn main() -> ExitCode {
    let me = std::env::current_exe().expect("own path");
    let beside = me.parent().expect("own folder");
    let real = std::fs::read_to_string(beside.join("real-git")).expect("read real-git");
    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Ok(at) = std::fs::read_to_string(beside.join("fail-at")) {
        let call = format!("{args:?}");
        let number = number(beside, &call).to_string();
        let failing = std::fs::read_to_string(beside.join(format!("call-{}", at.trim())));
        let text = std::fs::read_to_string(beside.join("fail-on"));
        if at.trim() == number
            || text.is_ok_and(|text| call.contains(&text))
            || (!beside.join("once").exists() && failing.is_ok_and(|failing| failing == call))
        {
            let answer = std::fs::read_to_string(beside.join("fail-with")).unwrap_or_default();
            let (code, said) = answer
                .split_once('\n')
                .unwrap_or(("128", "fatal: made to fail"));
            eprintln!("{said}");
            return ExitCode::from(code.parse::<u8>().expect("an exit code"));
        }
    }
    if beside.join("like-2.30").exists() && args.iter().any(|a| a == "rev-parse") {
        args.retain(|arg| {
            let unknown = arg.to_string_lossy().starts_with("--path-format");
            if unknown {
                println!("{}", arg.to_string_lossy());
            }
            !unknown
        });
    }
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

/// Which call this is, which is written down. Two at once get different numbers. A call's file
/// appears with all of its content: git in the background may note a call while a test reads them.
fn number(beside: &Path, call: &str) -> usize {
    let whole = beside.join(format!("noting-{}", std::process::id()));
    std::fs::write(&whole, call).expect("write the call");
    let mut n = 1;
    // A link is not made over a file that is there.
    while let Err(e) = std::fs::hard_link(&whole, beside.join(format!("call-{n}"))) {
        assert_eq!(e.kind(), ErrorKind::AlreadyExists, "note the call: {e}");
        n += 1;
    }
    let _ = std::fs::remove_file(&whole);
    n
}
