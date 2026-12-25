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

pub use held::{
    Adopted, Held, HeldChild, Input, NeverStarted, adopt, held_pipe_limit, read_beside,
};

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

/// A small program of the system. On macOS by its whole path: preci may be started with a `PATH` that
/// doesn't have it, or that has another one of this name.
pub fn system(name: &str) -> Command {
    let at = match name {
        "ps" => "/bin/ps",
        "lsof" => "/usr/sbin/lsof",
        "plutil" => "/usr/bin/plutil",
        "sysctl" => "/usr/sbin/sysctl",
        other => other,
    };
    command(if cfg!(target_os = "macos") { at } else { name })
}

/// What a small program of the system prints. `None` after 2 seconds: when memory is short even
/// such a program can hang, and nothing here may wait for it.
pub fn told_by(cmd: &mut std::process::Command) -> Option<String> {
    answer_of(cmd).map(|(_, said)| said)
}

/// The same with its exit code.
pub fn answer_of(cmd: &mut std::process::Command) -> Option<(Option<i32>, String)> {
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
    let code = child.wait().ok().and_then(|status| status.code());
    Some((code, String::from_utf8_lossy(&bytes.ok()?).into_owned()))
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
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
        RegGetValueW,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_VM_READ, QueryFullProcessImageNameW, WaitForSingleObject,
    };

    /// Keeps the process known, also after its end, so its id can't come to mean another one.
    pub(crate) fn open(id: u32) -> Option<OwnedHandle> {
        open_to(id, PROCESS_SYNCHRONIZE)
    }

    fn open_to(id: u32, also: u32) -> Option<OwnedHandle> {
        // SAFETY: takes no pointers. A null result is checked before use.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | also, 0, id) };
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
            .as_chunks::<2>()
            .0
            .iter()
            .map(|two| u16::from_ne_bytes(*two))
            .collect();
        (filled >= head).then(|| String::from_utf16_lossy(&text))
    }

    /// The file of the program.
    pub(crate) fn program_file(process: &OwnedHandle) -> Option<std::path::PathBuf> {
        let mut text = vec![0u16; 32_768];
        let mut length = u32::try_from(text.len()).ok()?;
        // SAFETY: the handle is open, `text` is writable for `length` letters, and so is `length`.
        let ok = unsafe {
            QueryFullProcessImageNameW(process.as_raw_handle(), 0, text.as_mut_ptr(), &mut length)
        };
        (ok != 0).then(|| String::from_utf16_lossy(&text[..length as usize]).into())
    }

    /// The folder a process is in, and its environment as `NAME=value`. Windows has no call for
    /// this, so it is read where every process keeps it: the process environment block names its
    /// parameters, and these name both. No variables when only they can't be read.
    #[cfg(target_pointer_width = "64")]
    pub(crate) fn folder_and_variables(id: u32) -> Option<(std::path::PathBuf, Vec<String>)> {
        const PARAMETERS: usize = 0x20;
        const FOLDER: usize = 0x38;
        const VARIABLES: usize = 0x80;
        const VARIABLES_SIZE: usize = 0x3f0;
        let process = open_to(id, PROCESS_VM_READ)?;
        let mut info = [0usize; 6];
        ask(&process, ProcessBasicInformation, &mut info)?;
        let number = |at| Some(u64::from_ne_bytes(read(&process, at, 8)?.try_into().ok()?));
        let address = |at| usize::try_from(number(at)?).ok().filter(|a| *a != 0);
        let parameters = address(info[1].checked_add(PARAMETERS)?)?;
        // A length in bytes, and at 8 the pointer.
        let length = usize::from(u16::from_ne_bytes(
            read(&process, parameters + FOLDER, 2)?.try_into().ok()?,
        ));
        let folder = read(&process, address(parameters + FOLDER + 8)?, length)?;
        let variables = || {
            let size = usize::try_from(number(parameters + VARIABLES_SIZE)?).ok()?;
            let at = address(parameters + VARIABLES)?;
            read(&process, at, size.min(1 << 20))
        };
        let text = |bytes: Vec<u8>| {
            let letters: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|two| u16::from_ne_bytes(*two))
                .collect();
            String::from_utf16_lossy(&letters)
        };
        let variables = text(variables().unwrap_or_default())
            .split('\0')
            .map(String::from)
            .collect();
        Some((text(folder).into(), variables))
    }

    #[cfg(not(target_pointer_width = "64"))]
    pub(crate) fn folder_and_variables(_id: u32) -> Option<(std::path::PathBuf, Vec<String>)> {
        None
    }

    #[cfg(target_pointer_width = "64")]
    fn read(process: &OwnedHandle, at: usize, length: usize) -> Option<Vec<u8>> {
        let mut bytes = vec![0u8; length];
        let mut done = 0usize;
        // SAFETY: the handle is open, `bytes` is writable for `length` bytes, and an address that is
        // not there in the other process is an error and no fault in this one.
        let ok = unsafe {
            ReadProcessMemory(
                process.as_raw_handle(),
                at as *const _,
                bytes.as_mut_ptr().cast(),
                length,
                &mut done,
            )
        };
        (ok != 0 && done == length).then_some(bytes)
    }

    /// The text of the value `name` under `key` in the registry of the computer, or in that of the
    /// user. An error also when it is there and is no text.
    pub fn registry_text(of_user: bool, key: &str, name: &str) -> std::io::Result<Option<String>> {
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (key, name) = (wide(key), wide(name));
        let root = if of_user {
            HKEY_CURRENT_USER
        } else {
            HKEY_LOCAL_MACHINE
        };
        let ask = |letters: *mut u16, bytes: &mut u32| {
            // SAFETY: both names end in a zero and outlive the call. `letters` is null, or writable
            // for `bytes` bytes, and `bytes` is writable.
            unsafe {
                RegGetValueW(
                    root,
                    key.as_ptr(),
                    name.as_ptr(),
                    RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                    std::ptr::null_mut(),
                    letters.cast(),
                    bytes,
                )
            }
        };
        let mut bytes = 0;
        let mut error = ask(std::ptr::null_mut(), &mut bytes);
        if error == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        let mut letters = vec![0u16; bytes as usize / 2 + 1];
        if error == 0 {
            error = ask(letters.as_mut_ptr(), &mut bytes);
        }
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error.cast_signed()));
        }
        letters.truncate(bytes as usize / 2);
        let text = String::from_utf16_lossy(&letters);
        Ok(Some(text.trim_end_matches('\0').to_string()))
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

#[cfg(all(test, windows))]
mod tests {
    use super::windows::registry_text;

    /// Only values that every Windows has, and only read.
    #[test]
    fn reads_text_from_the_registry() {
        const VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        let root = registry_text(false, VERSION, "SystemRoot").unwrap();
        let expected = std::env::var("SystemRoot").unwrap();
        assert!(root.unwrap().eq_ignore_ascii_case(&expected));
        // REG_EXPAND_SZ.
        let temp = registry_text(true, "Environment", "TEMP").unwrap().unwrap();
        assert!(temp.contains('%') || temp.contains('\\'), "{temp}");
        assert_eq!(registry_text(false, VERSION, "preci-none").unwrap(), None);
        assert_eq!(
            registry_text(false, r"SOFTWARE\preci-none", "x").unwrap(),
            None
        );
        // A number.
        assert!(registry_text(false, VERSION, "InstallDate").is_err());
    }
}
