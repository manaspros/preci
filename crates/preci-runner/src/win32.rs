//! The Win32 calls that tell how much memory and disk is left and what a job object uses, and that set
//! its limits.
//!
//! Besides `preci_core::proc` this is the only `unsafe` in the workspace (see DECISIONS). Every
//! call fills a plain struct that lives on this stack for the length of the call. No pointer is
//! kept and no memory is freed here.
#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::JobObjects::{
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_PRIORITY_CLASS,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32EnumProcesses, K32GetPerformanceInfo, K32GetProcessMemoryInfo, PERFORMANCE_INFORMATION,
    PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RegGetValueW};
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetPriorityClass, IDLE_PRIORITY_CLASS,
    NORMAL_PRIORITY_CLASS, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, SetPriorityClass,
};
use windows_sys::Win32::System::WindowsProgramming::QueryProcessCycleTime;

fn size<T>() -> u32 {
    u32::try_from(std::mem::size_of::<T>()).expect("these structs are small")
}

/// Physical memory, how much of it is free, and how much may still be committed.
pub(crate) fn memory() -> Option<(u64, u64, u64)> {
    let mut info = PERFORMANCE_INFORMATION::default();
    // SAFETY: `info` is a valid, writable struct of the size passed.
    let ok = unsafe { K32GetPerformanceInfo(&mut info, size::<PERFORMANCE_INFORMATION>()) };
    if ok == 0 {
        return None;
    }
    let bytes = |pages: usize| pages as u64 * info.PageSize as u64;
    Some((
        bytes(info.PhysicalTotal),
        bytes(info.PhysicalAvailable),
        bytes(info.CommitLimit.saturating_sub(info.CommitTotal)),
    ))
}

pub(crate) fn disk_free(path: &Path) -> Option<u64> {
    disk(path).map(|(_, free)| free)
}

/// The size of the disk of `path` and what is free on it, as this user may use it.
fn disk(path: &Path) -> Option<(u64, u64)> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut free, mut size) = (0u64, 0u64);
    // SAFETY: `wide` ends in a zero and outlives the call; `free` and `size` are writable; the
    // last result is optional and not asked for.
    let ok =
        unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut size, std::ptr::null_mut()) };
    (ok != 0).then_some((size, free))
}

type PageFiles = (&'static [String], u64, (u64, u64));

/// The setting for the page files, their size now, and the disk of the first one.
pub(crate) fn page_files() -> Option<PageFiles> {
    static SETTING: OnceLock<Vec<String>> = OnceLock::new();
    let setting = SETTING.get_or_init(|| paging_files().unwrap_or_default());
    // `?:` lets Windows choose. That is the system's own disk.
    let drive = match setting.first()?.get(..2)? {
        "?:" => std::env::var("SystemDrive").ok()?,
        drive => drive.to_string(),
    };
    let mut info = PERFORMANCE_INFORMATION::default();
    // SAFETY: `info` is a valid, writable struct of the size passed.
    let ok = unsafe { K32GetPerformanceInfo(&mut info, size::<PERFORMANCE_INFORMATION>()) };
    let now = info.CommitLimit.saturating_sub(info.PhysicalTotal) as u64 * info.PageSize as u64;
    let disk = disk(Path::new(&format!("{drive}\\")))?;
    (ok != 0).then_some((setting.as_slice(), now, disk))
}

fn paging_files() -> Option<Vec<String>> {
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management");
    let name = wide("PagingFiles");
    let mut text = [0u16; 1024];
    let mut bytes = size::<[u16; 1024]>();
    // SAFETY: both names end in a zero and outlive the call; `text` is writable for `bytes` bytes;
    // the type of the value is optional and not asked for.
    let error = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    let text = String::from_utf16_lossy(text.get(..bytes as usize / 2)?);
    let lines = text.split('\0').filter(|l| !l.is_empty());
    (error == 0).then(|| lines.map(str::to_string).collect())
}

fn limits_of(job: HANDLE) -> Option<JOBOBJECT_EXTENDED_LIMIT_INFORMATION> {
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: `job` is borrowed from a live job object by the callers; `info` is a writable struct
    // of the size passed and of the type that this information class fills.
    let ok = unsafe {
        QueryInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw mut info).cast::<c_void>(),
            size::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(info)
}

/// The most memory that the processes of `job` had committed at one time.
pub(crate) fn job_peak(job: &impl AsHandle) -> Option<u64> {
    limits_of(job.as_handle().as_raw_handle()).map(|i| i.PeakJobMemoryUsed as u64)
}

/// Let allocations in `job` fail above `bytes`. Its other limits stay.
pub(crate) fn limit_job(job: &impl AsHandle, bytes: u64) -> bool {
    change_limits(job, |info| {
        info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
        info.JobMemoryLimit = usize::try_from(bytes).unwrap_or(usize::MAX);
    })
}

/// Whether a job around this process sets its priority, as the job of a lifted check does.
/// `None`: Windows doesn't say.
pub(crate) fn priority_is_limited() -> Option<bool> {
    // One at a time: the second would take the first one's try for the priority to restore.
    static ONE: Mutex<()> = Mutex::new(());
    let own = limits_of(std::ptr::null_mut());
    if own
        .is_some_and(|i| i.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_PRIORITY_CLASS != 0)
    {
        return Some(true);
    }
    // That was the innermost job only, and cargo and others make one of their own inside. So try:
    // under a limit of any job around, asking for another priority changes nothing.
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    // SAFETY: the handle of this process needs no closing, and the calls take no pointers.
    unsafe {
        let me = GetCurrentProcess();
        let was = GetPriorityClass(me);
        let other = match was {
            IDLE_PRIORITY_CLASS => BELOW_NORMAL_PRIORITY_CLASS,
            _ => IDLE_PRIORITY_CLASS,
        };
        if was == 0 || SetPriorityClass(me, other) == 0 {
            return None;
        }
        let now = GetPriorityClass(me);
        SetPriorityClass(me, was);
        (now != 0).then_some(now == was)
    }
}

/// Under a limit from outside, a creation flag counts for nothing. A limit of `job` itself does:
/// below normal, for all of it, until it is lifted. A program in it can then set no other priority,
/// not a lower one either, so without a limit from outside `job` gets none.
pub(crate) fn hold_low(job: &impl AsHandle, limited_outside: bool) -> bool {
    limited_outside
        && change_limits(job, |info| {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
            info.BasicLimitInformation.PriorityClass = BELOW_NORMAL_PRIORITY_CLASS;
        })
}

/// Normal priority for all of `job`, and for what it starts later. Its other limits stay.
pub(crate) fn lift_job(job: &impl AsHandle) -> bool {
    change_limits(job, |info| {
        info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
        info.BasicLimitInformation.PriorityClass = NORMAL_PRIORITY_CLASS;
    })
}

fn change_limits(
    job: &impl AsHandle,
    change: impl FnOnce(&mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION),
) -> bool {
    let handle = job.as_handle().as_raw_handle();
    let Some(mut info) = limits_of(handle) else {
        return false;
    };
    change(&mut info);
    // SAFETY: as in `limits_of`; the struct is only read.
    let ok = unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast::<c_void>(),
            size::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>(),
        )
    };
    ok != 0
}

/// The processor time that all processes of `job` have got, those that ended as well.
pub(crate) fn job_time(job: &impl AsHandle) -> Option<Duration> {
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: as in `limits_of`, with the struct of this information class.
    let ok = unsafe {
        QueryInformationJobObject(
            job.as_handle().as_raw_handle(),
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast::<c_void>(),
            size::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>(),
            std::ptr::null_mut(),
        )
    };
    // In units of 100 nanoseconds.
    let units = u64::try_from(info.TotalUserTime + info.TotalKernelTime).ok()?;
    (ok != 0).then(|| Duration::from_micros(units / 10))
}

const MOST_PROCESSES: usize = 1024;

/// `JOBOBJECT_BASIC_PROCESS_ID_LIST` with room for more than one id.
#[repr(C)]
struct ProcessIds {
    assigned: u32,
    listed: u32,
    ids: [usize; MOST_PROCESSES],
}

fn processes_of(job: &impl AsHandle) -> Option<Vec<u32>> {
    let mut list = ProcessIds {
        assigned: 0,
        listed: 0,
        ids: [0; MOST_PROCESSES],
    };
    // SAFETY: `list` has the layout that this information class fills, and its size is passed. With
    // more processes than fit the call fails.
    let ok = unsafe {
        QueryInformationJobObject(
            job.as_handle().as_raw_handle(),
            JobObjectBasicProcessIdList,
            (&raw mut list).cast::<c_void>(),
            size::<ProcessIds>(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    let listed = (list.listed as usize).min(MOST_PROCESSES);
    let ids = list.ids[..listed].iter();
    Some(ids.filter_map(|id| u32::try_from(*id).ok()).collect())
}

/// What the processes of `job` have committed now.
pub(crate) fn job_now(job: &impl AsHandle) -> Option<u64> {
    let committed = |id: u32| committed_by(&open(id)?);
    Some(processes_of(job)?.into_iter().filter_map(committed).sum())
}

/// How far the processes of `job` have run. It counts every moment on a processor, unlike the times
/// of a process, which Windows adds up in steps of 16 ms.
pub(crate) fn job_cycles(job: &impl AsHandle) -> HashMap<u32, u64> {
    let ids = processes_of(job).unwrap_or_default().into_iter();
    ids.filter_map(|id| Some((id, cycles_of(&open(id)?)?)))
        .collect()
}

fn cycles_of(process: &OwnedHandle) -> Option<u64> {
    let mut cycles = 0;
    // SAFETY: the handle is open and `cycles` is writable.
    let ok = unsafe { QueryProcessCycleTime(process.as_raw_handle(), &mut cycles) };
    (ok != 0).then_some(cycles)
}

/// Every program that this user may ask about, with the memory it has committed in KB.
pub(crate) fn programs() -> Vec<(String, u64)> {
    let mut ids = [0u32; 4096];
    let mut filled = 0u32;
    // SAFETY: `ids` is writable and its size in bytes is passed; `filled` is writable.
    let ok = unsafe { K32EnumProcesses(ids.as_mut_ptr(), size::<[u32; 4096]>(), &mut filled) };
    if ok == 0 {
        return Vec::new();
    }
    let count = (filled as usize / std::mem::size_of::<u32>()).min(ids.len());
    ids[..count]
        .iter()
        .filter_map(|id| {
            let process = open(*id)?;
            Some((name(&process)?, committed_by(&process)? / 1024))
        })
        .collect()
}

/// `node` for `C:\...\node.exe`.
fn name(process: &OwnedHandle) -> Option<String> {
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    // SAFETY: `path` is writable for `length` characters, and the call writes no more than that.
    let ok = unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &mut length)
    };
    if ok == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(path.get(..length as usize)?);
    Some(Path::new(&path).file_stem()?.to_string_lossy().into_owned())
}

fn open(id: u32) -> Option<OwnedHandle> {
    // SAFETY: takes no pointers. A null result is checked before use.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` was just opened by us and nobody else closes it.
    Some(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn committed_by(process: &OwnedHandle) -> Option<u64> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    // SAFETY: the documentation allows the longer struct here; its size is passed.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            process.as_raw_handle(),
            (&raw mut counters).cast(),
            size::<PROCESS_MEMORY_COUNTERS_EX>(),
        )
    };
    (ok != 0).then_some(counters.PrivateUsage as u64)
}

#[cfg(test)]
mod tests {
    use process_wrap::tokio::{CommandWrap, JobObject, JobObjectChild, KillOnDrop};
    use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

    use super::*;

    #[tokio::test]
    async fn a_lift_changes_the_priority_and_leaves_the_other_limits() {
        let mut wrap = CommandWrap::with_new("cmd", |cmd| {
            cmd.args(["/c", "ping -n 30 127.0.0.1 >nul"]);
        });
        wrap.wrap(KillOnDrop);
        wrap.wrap(JobObject);
        let child = wrap.spawn().unwrap();
        let child: &dyn std::any::Any = child.as_ref();
        let job = child.downcast_ref::<JobObjectChild>().unwrap().job_handle();
        let limits = || limits_of(job.as_handle().as_raw_handle()).unwrap();

        assert!(limit_job(job, 512 << 20));
        // Without a limit from outside, a program in the job stays free to choose its priority.
        assert!(!hold_low(job, false));
        let free = limits().BasicLimitInformation.LimitFlags;
        assert_eq!(free & JOB_OBJECT_LIMIT_PRIORITY_CLASS, 0);
        assert!(hold_low(job, true));
        let both = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_JOB_MEMORY;
        let low = limits();
        assert_eq!(low.BasicLimitInformation.LimitFlags & both, both);
        assert_eq!(
            low.BasicLimitInformation.PriorityClass,
            BELOW_NORMAL_PRIORITY_CLASS
        );

        assert!(lift_job(job));
        let lifted = limits();
        assert_eq!(lifted.BasicLimitInformation.LimitFlags & both, both);
        assert_eq!(lifted.JobMemoryLimit, 512 << 20);
        assert_eq!(
            lifted.BasicLimitInformation.PriorityClass,
            NORMAL_PRIORITY_CLASS
        );
    }
}
