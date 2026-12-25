//! The job that ends preci's programs with preci, and what Windows says about processes.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::OnceLock;

use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE, TerminateProcess,
};
use windows_sys::Win32::System::WindowsProgramming::{
    SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION,
};

use super::Process;

fn open(id: u32, rights: u32) -> Option<OwnedHandle> {
    // SAFETY: no pointers; a handle that is not null is a new one that nothing else owns.
    unsafe {
        let handle = OpenProcess(rights, 0, id);
        (!handle.is_null()).then(|| OwnedHandle::from_raw_handle(handle))
    }
}

/// The job of this process. Windows closes its handle when preci ends, however it ends, and then
/// ends all that is in it. Nothing may leave it: the shell of git asks to whenever it is allowed.
/// preci's own calls turn the hooks of git off, so no preci that must go on is started from here.
fn job() -> Option<&'static OwnedHandle> {
    static JOB: OnceLock<Option<OwnedHandle>> = OnceLock::new();
    JOB.get_or_init(|| {
        // SAFETY: no name and no security attributes, so the handle is not inherited. A handle
        // that is not null is a new one that nothing else owns.
        let job = unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            (!job.is_null()).then(|| OwnedHandle::from_raw_handle(job))
        }?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the struct is the one of this information class, and its size is passed.
        let set = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        (set != 0).then_some(job)
    })
    .as_ref()
}

/// Best effort: a program that has ended cannot be put into a job, and need not be.
pub(super) fn tie(id: u32) {
    if let (Some(job), Some(process)) = (job(), open(id, PROCESS_SET_QUOTA | PROCESS_TERMINATE)) {
        // SAFETY: both handles are open.
        unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) };
    }
}

pub(super) fn end(id: u32) {
    if let Some(process) = open(id, PROCESS_TERMINATE) {
        // SAFETY: the handle is open.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
    }
}

/// All processes, as the Task Manager sees them.
pub(super) fn processes() -> Vec<Process> {
    const TOO_SMALL: i32 = 0xC000_0004_u32 as i32;
    // Of `u64`, so that each entry is aligned.
    let mut buffer = vec![0u64; 64 * 1024];
    loop {
        let mut needed = 0;
        let bytes = (buffer.len() * 8) as u32;
        // SAFETY: `buffer` is writable for `bytes` bytes, and `needed` is writable.
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                buffer.as_mut_ptr().cast(),
                bytes,
                &mut needed,
            )
        };
        match status {
            0 => break,
            TOO_SMALL => buffer.resize(needed as usize / 8 + 8 * 1024, 0),
            _ => return Vec::new(),
        }
    }
    let base = buffer.as_ptr().cast::<u8>();
    let mut all = Vec::new();
    let mut at = 0;
    loop {
        // SAFETY: Windows wrote an entry here: the first at the start, each other one where the
        // one before says. The threads of a process follow its entry.
        let (about, thread) = unsafe {
            let entry = base.add(at);
            let about = entry.cast::<SYSTEM_PROCESS_INFORMATION>().read_unaligned();
            let thread = (about.NumberOfThreads == 1).then(|| {
                let first = entry.add(size_of::<SYSTEM_PROCESS_INFORMATION>());
                first.cast::<SYSTEM_THREAD_INFORMATION>().read_unaligned()
            });
            (about, thread)
        };
        // The times of the start, in the program and in the system, which `windows-sys` leaves
        // unnamed.
        let time = |from: usize| {
            let bytes = about.Reserved1[from..from + 8].try_into();
            bytes.map_or(0, u64::from_le_bytes)
        };
        let ran = time(32) + time(40);
        all.push(Process {
            id: about.UniqueProcessId as u32,
            parent: about.Reserved2 as u32,
            started: time(24),
            // Waiting, because it is suspended.
            frozen: ran == 0
                && thread.is_some_and(|t| t.ThreadState == 5 && matches!(t.WaitReason, 5 | 12)),
        });
        if about.NextEntryOffset == 0 {
            return all;
        }
        at += about.NextEntryOffset as usize;
    }
}
