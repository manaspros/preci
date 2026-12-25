//! Starting other processes: [`command`] for every child, [`spawn_detached`] for one that
//! outlives this process (a background run, the signoff status poster).
//!
//! # Why [`command`] and not `Command::new`
//!
//! git sets variables such as `GIT_DIR` for its hooks (always when pushing from a linked
//! worktree). A child that inherits them works on the user's repo wherever it is started: a
//! check whose tests make a temp repo and commit there would commit to the user's branch. So
//! every process preci starts gets an environment without them, and finds its repo from its
//! working directory. `tests/proc.rs` fails when product code builds a command another way.
//!
//! Settings are different: `git -c key=value` and `GIT_CONFIG_COUNT` name no repo, and containers
//! use them for `safe.directory` and tokens. Children keep those ([`SETTINGS_VARS`]), as git's own
//! submodule commands do. [`crate::git::Repo::discover`] is the one place that reads the variables
//! that name a repo, so that preci checks the repo git was told to use.
//!
//! # Why [`spawn_detached`] is not just `Command::spawn`
//!
//! On Windows, Rust passes `bInheritHandles = TRUE`, so the child inherits every inheritable
//! handle of this process, including the stdout/stderr pipes a host (Claude Code, Codex, git)
//! gave to the hook. Setting `Stdio::null()` does not change that. A host that reads the hook's
//! output to EOF (Node's `close` event) would then wait until the child exits. [`spawn_detached`]
//! clears the inherit flag on this process's own standard handles first. The caller is a
//! short-lived hook or CLI process, which keeps using those handles itself; only inheritance by
//! children is switched off. Unix is unchanged: file descriptors are not inherited past
//! `Stdio::null()`/`process_group`, and pipes are close-on-exec.

mod held;

pub use held::{Adopted, Held, HeldChild, Input, NeverStarted, adopt};

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// The variables that tie git to one repository: `git rev-parse --local-env-vars` without
/// [`SETTINGS_VARS`].
pub const REPO_LOCAL_VARS: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_INTERNAL_SUPER_PREFIX",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// What git also calls repo-local, but holds settings: `git -c`, and `GIT_CONFIG_COUNT` with its
/// `GIT_CONFIG_KEY_n` and `GIT_CONFIG_VALUE_n`. Every child keeps them.
pub const SETTINGS_VARS: &[&str] = &["GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"];

/// Test hook (debug builds only, R7): `PRECI_TEST_TRIPWIRE=process,config,index` ends preci with
/// exit code 97 as soon as it is about to do one of the named things: start a process, resolve
/// the config or open the index. It proves that the hooks' fast path does none of them.
pub fn tripwire(wire: &str) {
    #[cfg(debug_assertions)]
    if std::env::var("PRECI_TEST_TRIPWIRE").is_ok_and(|v| v.split(',').any(|w| w == wire)) {
        std::process::exit(97);
    }
    #[cfg(not(debug_assertions))]
    let _ = wire;
}

/// `Command::new(program)` without git's repo-local variables. Use this for every child.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let git = Path::new(program.as_ref()).file_stem() == Some(OsStr::new("git"));
    let mut cmd = Command::new(program);
    clear_repo_env(&mut cmd);
    // A replacement ref shows other content under the id of a commit or a file, and what preci
    // trusts it looks up by id.
    if git {
        cmd.arg("--no-replace-objects");
        // These change what a path means to git, and git sets them for its hooks.
        for var in [
            "GIT_LITERAL_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
        ] {
            cmd.env_remove(var);
        }
    }
    cmd
}

/// git with the caller's variables, to ask which repo they name. Only for finding the repo.
pub(crate) fn git_as_called() -> Command {
    tripwire("process");
    Command::new("git")
}

/// Remove git's repo-local variables from a command that [`command`] could not build. Call it
/// before setting variables the user asked for, so that those win.
pub fn clear_repo_env(cmd: &mut Command) {
    tripwire("process");
    for var in REPO_LOCAL_VARS {
        cmd.env_remove(var);
    }
}

/// Start `cmd` detached from this process: stdin/stdout/stderr are null, it gets its own
/// process group, and on Windows it has no console window (`CREATE_NEW_PROCESS_GROUP |
/// CREATE_NO_WINDOW`, deliberately not `DETACHED_PROCESS`, which would make every console
/// grandchild open a window) and does not inherit this process's standard handles.
pub fn spawn_detached(cmd: &mut Command) -> io::Result<Child> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        windows::disinherit_std_handles();
        cmd.creation_flags(0x0000_0200 | 0x0800_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()
}

/// Two Win32 calls, see the module docs of [`super`]. The only other `unsafe` is `preci_runner::win32`.
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    /// Make this process's stdin, stdout and stderr handles non-inheritable. Best effort: a
    /// missing handle or a failing call (for example a handle that is not ours to change) is
    /// ignored, and the child is started anyway.
    pub(super) fn disinherit_std_handles() {
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: `GetStdHandle` takes no pointers and only reads this process's handle
            // table. The result is checked for null and `INVALID_HANDLE_VALUE` before use.
            let handle = unsafe { GetStdHandle(which) };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                continue;
            }
            // SAFETY: `handle` is a standard handle of this process that stays valid for the
            // call; the mask is `HANDLE_FLAG_INHERIT` and the value 0 clears only that flag.
            // The call neither closes the handle nor touches memory.
            let _ = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}
