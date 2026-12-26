//! Starting `preci` from a test without it ever seeing the real home folder.
//!
//! [`preci_command`] is the one way a test starts preci, and [`sandboxed`] the one way it starts
//! a program that may be a copy of preci or may run its hooks, such as git. Both point every
//! folder preci uses at a throwaway one, and set `PRECI_TEST_ROOT`, which makes a debug `preci`
//! refuse to start when one of those folders is not under the temp folder. A test may still
//! point them at temp folders of its own.
//!
//! git reaches no server but one on this computer: preci asks the remote of a repo for its default
//! branch, and many fixtures have an address on github.com.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

thread_local! {
    /// One home for each thread, so for each test: what one command installs, the next one of
    /// the same test finds, and other tests do not.
    static HOME: TempDir = tempfile::Builder::new()
        .prefix("preci-home-")
        .tempdir()
        .expect("create a throwaway home");
}

/// The `preci` that cargo built for the running integration test of `preci-cli`. Other packages
/// use [`crate::built_preci`].
pub fn preci_exe() -> PathBuf {
    assert_cmd::cargo::cargo_bin("preci")
}

/// [`preci_exe`], sandboxed.
pub fn preci_command() -> Command {
    sandboxed(preci_exe())
}

/// A command for `program` whose home, and preci's, Claude Code's, Codex's and Copilot's config folders,
/// are
/// throwaway folders. None of them exists yet, except the home itself. It doesn't look like a
/// command of a coding agent, also when an agent runs the tests.
pub fn sandboxed(program: impl AsRef<OsStr>) -> Command {
    // Release builds do not know PRECI_HOME, and on Windows HOME does not move the home folder.
    if cfg!(all(windows, not(debug_assertions))) {
        panic!(
            "on Windows these tests need a debug build, or preci would use the real home folder: \
         run them without --release"
        );
    }
    crate::ended::keep_failures();
    let mut cmd = Command::new(program);
    HOME.with(|home| point_at(&mut cmd, home.path()));
    cmd
}

fn point_at(cmd: &mut Command, home: &Path) {
    for name in preci_core::agent::variables() {
        cmd.env_remove(name);
    }
    // Without them, these agents have their folders in the home folder.
    for name in ["GROK_HOME", "QWEN_HOME"] {
        cmd.env_remove(name);
    }
    cmd.env_remove("CLAUDE_PID");
    cmd.env("PRECI_TEST_ROOT", std::env::temp_dir())
        // An agent that runs these tests is not one that runs preci.
        .env("PRECI_TEST_TOP", std::process::id().to_string())
        .env("PRECI_TEST_USER_HOME", home)
        .env("PRECI_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("PRECI_CONFIG_DIR", home.join("preci-config"))
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("COPILOT_HOME", home.join(".copilot"))
        .env("GIT_ALLOW_PROTOCOL", "file:git:http");
}
