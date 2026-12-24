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

use std::ffi::OsStr;
use std::io;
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
    let mut cmd = Command::new(program);
    clear_repo_env(&mut cmd);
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

/// What a small program of the system prints. `None` after 2 seconds: when memory is short even
/// such a program can hang, and nothing here may wait for it.
#[cfg(unix)]
pub fn told_by(cmd: &mut std::process::Command) -> Option<String> {
    use std::io::Read;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.read_to_end(&mut bytes);
        let _ = tell.send(bytes);
    });
    let bytes = told.recv_timeout(std::time::Duration::from_secs(2));
    if bytes.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    Some(String::from_utf8_lossy(&bytes.ok()?).into_owned())
}

/// A few Win32 calls: for [`spawn_detached`], see the module docs of [`super`], and to look at other
/// processes for [`crate::starter`]. The only other `unsafe` is `preci_runner::win32`.
#[cfg(windows)]
#[allow(unsafe_code)]
pub mod windows {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationProcess, PROCESSINFOCLASS, ProcessBasicInformation,
        ProcessCommandLineInformation,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, FILETIME, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
        SetHandleInformation, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_ANY, RegGetValueW,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    /// Keeps the process known, also after its end, so its id can't come to mean another one.
    pub(crate) fn open(id: u32) -> Option<OwnedHandle> {
        // SAFETY: takes no pointers. A null result is checked before use.
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                id,
            )
        };
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` was just opened by us and nobody else closes it.
        Some(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    pub(crate) fn has_ended(process: &OwnedHandle) -> bool {
        // SAFETY: the handle is open, and a wait of 0 ms only looks.
        unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    /// When the process started, in units of 100 nanoseconds.
    pub(crate) fn started_at(process: &OwnedHandle) -> Option<u64> {
        let mut times = [FILETIME::default(); 4];
        let [start, end, kernel, user] = &mut times;
        // SAFETY: the handle is open and all four structs are writable.
        let ok = unsafe { GetProcessTimes(process.as_raw_handle(), start, end, kernel, user) };
        (ok != 0)
            .then(|| (u64::from(times[0].dwHighDateTime) << 32) | u64::from(times[0].dwLowDateTime))
    }

    /// Fills `words` with what Windows knows of that kind, and returns the number of bytes.
    fn ask(process: &OwnedHandle, what: PROCESSINFOCLASS, words: &mut [usize]) -> Option<usize> {
        let size = u32::try_from(std::mem::size_of_val(words)).ok()?;
        let mut filled = 0u32;
        // SAFETY: the handle is open, `words` is writable for `size` bytes and aligned for the
        // pointers in both kinds of answers, and `filled` is writable.
        let status = unsafe {
            NtQueryInformationProcess(
                process.as_raw_handle(),
                what,
                words.as_mut_ptr().cast(),
                size,
                &mut filled,
            )
        };
        (status >= 0).then_some(filled as usize)
    }

    /// The id of the process that started this one. It may have ended, and another one have it now.
    pub(crate) fn parent_of(process: &OwnedHandle) -> Option<u32> {
        // PROCESS_BASIC_INFORMATION: six fields of the size of a pointer, the parent last.
        let mut info = [0usize; 6];
        ask(process, ProcessBasicInformation, &mut info)?;
        u32::try_from(info[5]).ok().filter(|id| *id != 0)
    }

    pub(crate) fn command_line(process: &OwnedHandle) -> Option<String> {
        // UNICODE_STRING: its length in bytes, and a pointer to the text, which comes right after
        // it. No command line has more than 32767 characters.
        let head = 2 * std::mem::size_of::<usize>();
        let mut answer = vec![0usize; (head + 2 * 32_768) / std::mem::size_of::<usize>()];
        let filled = ask(process, ProcessCommandLineInformation, &mut answer)?;
        let bytes: Vec<u8> = answer.iter().flat_map(|w| w.to_ne_bytes()).collect();
        let length = usize::from(u16::from_ne_bytes([bytes[0], bytes[1]]));
        let text = bytes.get(head..head + length)?;
        let text: Vec<u16> = text
            .chunks_exact(2)
            .map(|two| u16::from_ne_bytes([two[0], two[1]]))
            .collect();
        (filled >= head).then(|| String::from_utf16_lossy(&text))
    }

    /// Whether the registry has the value `name` under `key`, for the computer or for the user.
    /// Anything but a plain "no" counts as yes.
    pub fn registry_has(key: &str, name: &str) -> bool {
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (key, name) = (wide(key), wide(name));
        [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER].iter().any(|root| {
            // SAFETY: both names end in a zero and outlive the call; no data is asked for, only
            // whether the value is there.
            let error = unsafe {
                RegGetValueW(
                    *root,
                    key.as_ptr(),
                    name.as_ptr(),
                    RRF_RT_ANY,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            error != ERROR_FILE_NOT_FOUND
        })
    }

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
