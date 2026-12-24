//! What this computer has left: memory, cores and disk space.
//!
//! Windows: the smaller of free physical memory and what may still be committed, since either one
//! running out makes allocations fail. The second one grows by itself while the page file can, so
//! plans count on that ([`Machine::room`]). Linux: `MemAvailable`, or what is left of the tightest
//! memory limit of a cgroup around this process (containers, CI, WSL). macOS: the kernel's own
//! memory pressure level.

use std::path::Path;

const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Machine {
    pub total: u64,
    pub available: u64,
    /// What checks may be planned with, before [`Machine::reserve`]. More than `available` where
    /// the system can make room by itself.
    pub room: u64,
    pub cores: usize,
    /// These numbers come from a limit that this user can change, such as a cgroup of their own.
    /// Running into it says nothing about the computer.
    pub own_limit: bool,
}

impl Machine {
    /// `None` when this system does not say.
    pub fn read() -> Option<Machine> {
        #[cfg(debug_assertions)]
        if let Some(fake) = pretended() {
            return fake;
        }
        let (total, available, own_limit) = os::memory()?;
        let available = available.min(total);
        Some(Machine {
            total,
            available,
            room: os::room().unwrap_or(available),
            cores: cores(),
            own_limit,
        })
    }

    /// What stays free for the person's other programs even if all checks need the most they ever
    /// did at the same moment. That is rare, so there is usually more.
    pub fn reserve(&self) -> u64 {
        (self.total / 20).clamp(GB, 4 * GB).min(self.total / 4)
    }

    /// Below this the computer is short of memory: a program that fails to get some has met the
    /// real limit.
    pub fn low(&self) -> u64 {
        (self.total / 20).clamp(256 * MB, GB).min(self.total / 4)
    }

    /// Below this the computer is about to stop answering.
    pub fn critical(&self) -> u64 {
        self.low() / 2
    }
}

/// How much the page files may still grow. `setting`: the lines of `PagingFiles` in the registry,
/// `now`: their size, `disk`: the size of the disk and what is free on it. Zero when in doubt.
///
/// A file that Windows manages grows to three times the memory or an eighth of the disk, whichever
/// is less, once nine tenths of the limit are in use (Microsoft Learn, "Introduction to the page
/// file").
#[cfg_attr(not(windows), allow(dead_code))]
fn page_file_growth(setting: &[String], total: u64, now: u64, disk: (u64, u64)) -> u64 {
    let (size, free) = disk;
    let most: u64 = setting
        .iter()
        .map(|line| {
            let mut words = line.split_whitespace();
            let file = words.next().unwrap_or_default();
            let numbers: Option<Vec<u64>> = words.map(|w| w.parse().ok()).collect();
            match numbers.as_deref() {
                Some([] | [0, 0]) if !file.is_empty() => (3 * total).max(4 * GB).min(size / 8),
                Some([_, most]) => most * MB,
                _ => 0,
            }
        })
        .sum();
    most.saturating_sub(now).min(free / 2)
}

/// What Windows has room for: `free` memory, and `commit` that may still be promised to programs.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_room(total: u64, free: u64, commit: u64, growth: u64) -> u64 {
    let planned = Machine {
        total,
        available: free,
        room: free,
        cores: 1,
        own_limit: false,
    };
    // The reserve is about free memory. It comes off later, so it is added to the other here.
    let commit = (commit + growth).saturating_sub(planned.low());
    free.min(commit + planned.reserve())
}

/// The cores this process may use: a container's share counts.
pub fn cores() -> usize {
    std::thread::available_parallelism().map_or_else(|_| num_cpus::get(), usize::from)
}

/// Below this much free disk space, a failed write is the computer's fault.
pub const LOW_DISK: u64 = 200 * MB;

/// Free space for this user on the disk of `path`.
pub fn disk_free(path: &Path) -> Option<u64> {
    #[cfg(debug_assertions)]
    if let Some(mb) = std::env::var("PRECI_TEST_DISK_MB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Some(mb * MB);
    }
    os::disk_free(path)
}

/// Test hook (debug builds only): a file with total and available memory in MB and the cores. It
/// is read anew each time, so that a test can let the memory run out.
#[cfg(debug_assertions)]
fn pretended() -> Option<Option<Machine>> {
    let file = std::env::var_os("PRECI_TEST_MACHINE")?;
    let text = std::fs::read_to_string(file).ok()?;
    let numbers: Vec<u64> = text
        .split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect();
    let [total, available, cores] = numbers[..] else {
        return Some(None);
    };
    Some(Some(Machine {
        total: total * MB,
        available: available * MB,
        room: available * MB,
        cores: cores as usize,
        own_limit: false,
    }))
}

/// How often the kernel has killed a process because memory ran out. `None` where it doesn't say.
pub fn kernel_kills() -> Option<u64> {
    #[cfg(target_os = "linux")]
    return linux::kernel_kills();
    #[cfg(not(target_os = "linux"))]
    None
}

#[cfg(windows)]
mod os {
    use std::path::Path;

    pub(super) fn memory() -> Option<(u64, u64, bool)> {
        let (total, free, commit_free) = crate::win32::memory()?;
        Some((total, free.min(commit_free), false))
    }

    pub(super) fn room() -> Option<u64> {
        let (total, free, commit) = crate::win32::memory()?;
        let growth = match crate::win32::page_files() {
            Some((setting, now, disk)) => super::page_file_growth(setting, total, now, disk),
            None => 0,
        };
        Some(super::windows_room(total, free, commit, growth))
    }

    pub(super) use crate::win32::disk_free as disk_free_of;

    pub(super) fn disk_free(path: &Path) -> Option<u64> {
        disk_free_of(path)
    }
}

#[cfg(unix)]
mod os {
    use std::path::Path;

    pub(super) fn room() -> Option<u64> {
        None
    }

    #[cfg(target_os = "linux")]
    pub(super) use super::linux::memory;

    #[cfg(not(target_os = "linux"))]
    pub(super) fn memory() -> Option<(u64, u64, bool)> {
        let mut cmd = preci_core::proc::command("sysctl");
        cmd.args(["-n", "hw.memsize", "kern.memorystatus_level"]);
        super::of_sysctl(&super::told_by(&mut cmd)?)
    }

    pub(super) fn disk_free(path: &Path) -> Option<u64> {
        let s = rustix::fs::statvfs(path).ok()?;
        Some(s.f_bavail.saturating_mul(s.f_frsize))
    }
}

/// What a small program of the system prints. `None` after 2 seconds: when memory is short even
/// such a program can hang, and nothing here may wait for it.
#[cfg(unix)]
pub(crate) fn told_by(cmd: &mut std::process::Command) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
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

/// `hw.memsize` in bytes and `kern.memorystatus_level`, the percentage that is still free.
#[cfg_attr(any(windows, target_os = "linux"), allow(dead_code))]
fn of_sysctl(text: &str) -> Option<(u64, u64, bool)> {
    let mut lines = text.lines().map(|l| l.trim().parse::<u64>().ok());
    let total = lines.next()??;
    let percent = lines.next()??.min(100);
    Some((total, total / 100 * percent, false))
}

/// Pure parsing apart from the reads, so that it is tested on every system.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux {
    use std::path::{Path, PathBuf};

    /// Where the system shows the cgroups.
    pub(super) const MOUNT: &str = "/sys/fs/cgroup";

    pub(super) fn memory() -> Option<(u64, u64, bool)> {
        let info = std::fs::read_to_string("/proc/meminfo").ok()?;
        let groups = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        memory_in(&info, &groups, Path::new(MOUNT))
    }

    /// `info` is `/proc/meminfo`, `groups` is `/proc/self/cgroup`.
    pub(super) fn memory_in(info: &str, groups: &str, mount: &Path) -> Option<(u64, u64, bool)> {
        let total = kilobytes(info, "MemTotal:")?;
        let available = kilobytes(info, "MemAvailable:")?;
        let mut best = (total, available, false);
        for dir in folders(groups, mount) {
            let Some((limit, left)) = limit_of(&dir) else {
                continue;
            };
            // What a container sees as the root got its limit from outside, whoever may write the
            // file in there. That is all the computer there is for this process.
            let root = dir == mount || dir == mount.join("memory");
            let ours = !root && is_ours(&dir);
            // From the inside out. With the same room left, the outer limit is reached as well.
            if left < best.1 || (left == best.1 && !ours) {
                best = (limit.min(total), left, ours);
            }
        }
        Some(best)
    }

    pub(super) fn kilobytes(info: &str, key: &str) -> Option<u64> {
        let line = info.lines().find(|l| l.starts_with(key))?;
        let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kb * 1024)
    }

    /// The cgroups this process is in that control memory, from the innermost to the outermost.
    fn cgroups() -> Vec<PathBuf> {
        let text = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        folders(&text, Path::new(MOUNT))
            .into_iter()
            .filter(|dir| dir.is_dir())
            .collect()
    }

    pub(super) fn folders(proc_self_cgroup: &str, mount: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for line in proc_self_cgroup.lines() {
            let mut parts = line.splitn(3, ':').skip(1);
            let (Some(kinds), Some(path)) = (parts.next(), parts.next()) else {
                continue;
            };
            let root = match kinds {
                "" => mount.to_path_buf(),
                k if k.split(',').any(|k| k == "memory") => mount.join("memory"),
                _ => continue,
            };
            // In a container the path may be that of the host, which isn't there, or lead out of
            // what is mounted. The root is this process's own cgroup then.
            let inside = path.trim_start_matches('/');
            let full = match inside.split('/').any(|part| part == "..") {
                true => root.clone(),
                false => root.join(inside),
            };
            found.extend(
                full.ancestors()
                    .take_while(|dir| dir.starts_with(&root))
                    .map(Path::to_path_buf),
            );
        }
        found
    }

    /// The memory limit of `dir` and what is left of it.
    pub(super) fn limit_of(dir: &Path) -> Option<(u64, u64)> {
        let number = |name: &str| {
            let text = std::fs::read_to_string(dir.join(name)).ok()?;
            text.trim().parse::<u64>().ok()
        };
        let limit = number("memory.max").or_else(|| number("memory.limit_in_bytes"))?;
        // Version 1 writes "no limit" as a number close to the largest there is.
        if limit >= 1 << 60 {
            return None;
        }
        let used = number("memory.current").or_else(|| number("memory.usage_in_bytes"))?;
        let stat = std::fs::read_to_string(dir.join("memory.stat")).unwrap_or_default();
        // The kernel gives the file cache back before it kills anything.
        let cache = stat
            .lines()
            .find_map(|l| {
                l.strip_prefix("total_inactive_file ")
                    .or_else(|| l.strip_prefix("inactive_file "))
            })
            .and_then(|n| n.trim().parse::<u64>().ok())
            .unwrap_or(0);
        Some((limit, limit.saturating_sub(used.saturating_sub(cache))))
    }

    /// Whether this user could have set the limit of `dir`. Nothing is written.
    fn is_ours(dir: &Path) -> bool {
        ["memory.max", "memory.limit_in_bytes"].iter().any(|name| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(dir.join(name))
                .is_ok()
        })
    }

    pub(super) fn kernel_kills() -> Option<u64> {
        let count = |text: String| {
            let line = text.lines().find_map(|l| l.strip_prefix("oom_kill "))?;
            line.trim().parse::<u64>().ok()
        };
        // The outermost cgroup counts what happens in those inside it.
        let own = cgroups()
            .into_iter()
            .filter_map(|dir| std::fs::read_to_string(dir.join("memory.events")).ok())
            .filter_map(count)
            .max();
        let all = std::fs::read_to_string("/proc/vmstat").ok().and_then(count);
        own.max(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_computer_says_what_it_has() {
        let m = Machine::read().expect("a supported system");
        assert!(m.total > 256 * MB, "{m:?}");
        assert!(m.available > 0 && m.available <= m.total, "{m:?}");
        assert!(m.cores >= 1);
        assert!(m.critical() < m.low() && m.low() <= m.reserve(), "{m:?}");
        assert!(disk_free(Path::new(".")).unwrap() > 0);
    }

    #[test]
    fn the_reserve_leaves_a_small_computer_usable() {
        let of = |total| Machine {
            total,
            available: total,
            room: total,
            cores: 2,
            own_limit: false,
        };
        assert_eq!(of(2 * GB).reserve(), GB / 2);
        assert_eq!(of(16 * GB).reserve(), GB);
        assert_eq!(of(32 * GB).reserve(), 32 * GB / 20);
        assert_eq!(of(128 * GB).reserve(), 4 * GB);
    }

    #[test]
    fn a_page_file_that_windows_manages_can_grow() {
        let grows = |line: &str, now| {
            page_file_growth(&[line.to_string()], 32 * GB, now, (480 * GB, 100 * GB))
        };
        // Three times the memory, but at most an eighth of the disk and half of what is free there.
        assert_eq!(grows(r"?:\pagefile.sys", 6 * GB), 50 * GB);
        assert_eq!(grows(r"C:\pagefile.sys 0 0", 20 * GB), 40 * GB);
        // A size that somebody chose, in MB: the smallest and the largest.
        assert_eq!(grows(r"C:\pagefile.sys 1024 8192", 6 * GB), 2 * GB);
        assert_eq!(grows(r"C:\pagefile.sys 4096 4096", 4 * GB), 0);
        assert_eq!(grows("", 0), 0);
        assert_eq!(grows("nonsense x y", 0), 0);
        assert_eq!(page_file_growth(&[], 32 * GB, 0, (480 * GB, 100 * GB)), 0);
    }

    #[test]
    fn windows_plans_with_free_memory_while_the_page_file_can_grow() {
        // A laptop with 32 GB: 11 GB free, and 7 GB left to commit in a small page file.
        assert_eq!(windows_room(32 * GB, 11 * GB, 7 * GB, 40 * GB), 11 * GB);
        // One that can't grow is a real end. But the memory for the person's programs is kept
        // free only once, so of this limit just the last gigabyte stays.
        let reserve = 32 * GB / 20;
        assert_eq!(windows_room(32 * GB, 11 * GB, 7 * GB, 0) - reserve, 6 * GB);
        assert_eq!(windows_room(32 * GB, 3 * GB, 20 * GB, 0), 3 * GB);
    }

    #[test]
    fn macos_memory_pressure() {
        assert_eq!(
            of_sysctl("17179869184\n40\n"),
            Some((17_179_869_184, 17_179_869_184 / 100 * 40, false))
        );
        assert_eq!(of_sysctl("17179869184\n"), None);
    }

    #[test]
    fn linux_cgroup_folders_of_both_versions() {
        let v2 = linux::folders("0::/user.slice/a.scope\n", Path::new(linux::MOUNT));
        let v2: Vec<_> = v2
            .iter()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(
            v2,
            [
                "/sys/fs/cgroup/user.slice/a.scope",
                "/sys/fs/cgroup/user.slice",
                "/sys/fs/cgroup"
            ]
        );
        let v1 = linux::folders("5:cpu:/x\n4:memory:/docker/abc\n", Path::new(linux::MOUNT));
        assert_eq!(v1.len(), 3, "{v1:?}");
        assert!(v1[2].ends_with("memory"));
    }

    const INFO: &str = "MemTotal: 16000 kB\nMemAvailable: 9000 kB\n";

    /// A cgroup with a limit and nothing used, both in KB.
    fn limited(dir: &Path, kb: u64) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("memory.max"), (kb * 1024).to_string()).unwrap();
        std::fs::write(dir.join("memory.current"), "0").unwrap();
    }

    #[test]
    fn the_limit_of_a_container_was_set_from_outside() {
        let mount = tempfile::tempdir().unwrap();
        limited(mount.path(), 2000);
        // The file can be written, as for root. The path is `/`, or that of the host.
        for groups in ["0::/\n", "0::/docker/abc\n", "0::/../..\n"] {
            assert_eq!(
                linux::memory_in(INFO, groups, mount.path()),
                Some((2000 * 1024, 2000 * 1024, false)),
                "{groups}"
            );
        }
        // Version 1 has a folder for each kind.
        let old = tempfile::tempdir().unwrap();
        limited(&old.path().join("memory"), 2000);
        for groups in ["4:memory:/\n", "4:cpu,memory:/docker/abc\n"] {
            assert_eq!(
                linux::memory_in(INFO, groups, old.path()),
                Some((2000 * 1024, 2000 * 1024, false)),
                "{groups}"
            );
        }
    }

    #[test]
    fn a_limit_below_the_root_is_an_own_one_only_when_this_user_could_set_it() {
        let mount = tempfile::tempdir().unwrap();
        let inner = mount.path().join("agent/small");
        limited(mount.path(), 4000);
        limited(&inner, 1000);
        let read = || linux::memory_in(INFO, "0::/agent/small\n", mount.path());
        assert_eq!(read(), Some((1000 * 1024, 1000 * 1024, true)));
        // The same room is left in both: then the container is short, too.
        limited(&inner, 4000);
        assert_eq!(read(), Some((4000 * 1024, 4000 * 1024, false)));
        // Set by somebody else, such as the administrator of a host.
        limited(&inner, 1000);
        let file = inner.join("memory.max");
        let mut rights = std::fs::metadata(&file).unwrap().permissions();
        rights.set_readonly(true);
        std::fs::set_permissions(&file, rights.clone()).unwrap();
        // Root can write it all the same.
        let root = std::fs::OpenOptions::new().write(true).open(&file).is_ok();
        assert_eq!(read(), Some((1000 * 1024, 1000 * 1024, root)));
        #[allow(clippy::permissions_set_readonly_false)]
        rights.set_readonly(false);
        std::fs::set_permissions(&file, rights).unwrap();
    }

    #[test]
    fn linux_limits_leave_out_the_file_cache() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write("memory.max", "1000\n");
        write("memory.current", "900\n");
        write("memory.stat", "anon 1\ninactive_file 300\n");
        assert_eq!(linux::limit_of(dir.path()), Some((1000, 400)));
        write("memory.max", "max\n");
        assert_eq!(linux::limit_of(dir.path()), None);
        let info = "MemTotal:       100 kB\nMemAvailable:    40 kB\n";
        assert_eq!(linux::kilobytes(info, "MemAvailable:"), Some(40 * 1024));
    }
}
