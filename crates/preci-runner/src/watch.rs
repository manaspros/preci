//! Watches the memory of one check and of the computer while the check runs, and on Windows whether
//! the check gets any processor time.

use std::path::PathBuf;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::machine::{Machine, disk_free, kernel_kills};
use crate::trouble::Stopped;

/// Reading a number of the system is cheap on Windows and Linux. macOS has to start a program.
const LOOK: Duration = if cfg!(any(windows, target_os = "linux")) {
    Duration::from_millis(100)
} else {
    Duration::from_millis(1000)
};
/// Adding up the processes of a check costs more.
const COUNT: Duration = Duration::from_millis(500);
/// How long the computer may be at its end before preci stops the check. The system pages out and
/// recovers by itself from anything shorter.
const PATIENCE: Duration = Duration::from_secs(3);

/// Everything a check started, as far as its memory goes.
#[derive(Clone)]
pub(crate) enum Meter {
    #[cfg(windows)]
    Job(process_wrap::tokio::JobObjectHandle),
    #[cfg(unix)]
    Group(u32),
    #[allow(dead_code)]
    Nothing,
}

impl Meter {
    fn now(&self) -> Option<u64> {
        match self {
            #[cfg(windows)]
            Meter::Job(job) => crate::win32::job_now(job),
            #[cfg(unix)]
            Meter::Group(id) => group_now(*id),
            Meter::Nothing => None,
        }
    }

    /// The system's own record, where it keeps one.
    fn peak(&self) -> Option<u64> {
        match self {
            #[cfg(windows)]
            Meter::Job(job) => crate::win32::job_peak(job),
            _ => None,
        }
    }

    /// On Windows allocations fail a little above the limit, so that no burst gets past us. On
    /// other systems only looking helps.
    fn limit(&self, bytes: u64) {
        #[cfg(windows)]
        if let Meter::Job(job) = self {
            crate::win32::limit_job(job, bytes + bytes / 16);
        }
        let _ = bytes;
    }
}

#[cfg(target_os = "linux")]
fn group_now(group: u32) -> Option<u64> {
    let page = rustix::param::page_size() as u64;
    let mut all = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let stat = std::fs::read_to_string(entry.path().join("stat")).ok();
        if let Some((parent, group)) = stat.and_then(|s| parent_and_group(&s)) {
            all.push((id, parent, group));
        }
    }
    let pages = |id: &u32| {
        let text = std::fs::read_to_string(format!("/proc/{id}/statm")).ok();
        text.and_then(|s| own_pages(&s)).unwrap_or(0)
    };
    Some(of_check(&all, group).iter().map(pages).sum::<u64>() * page)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn group_now(group: u32) -> Option<u64> {
    let mut cmd = preci_core::proc::system("ps");
    cmd.args(["-axo", "pgid=,rss="]);
    Some(sum_of_ps(&crate::machine::told_by(&mut cmd)?, group))
}

/// The parent and the process group in `/proc/<pid>/stat`. The name before them may hold spaces
/// and brackets.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parent_and_group(stat: &str) -> Option<(u32, u32)> {
    let after = &stat[stat.rfind(')')? + 1..];
    let mut words = after.split_whitespace().skip(1);
    Some((words.next()?.parse().ok()?, words.next()?.parse().ok()?))
}

/// The processes of a check: those of its group, and all that they started, also in a group of its
/// own, as pnpm does for a script. `all`: each process with its parent and its group.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn of_check(all: &[(u32, u32, u32)], group: u32) -> std::collections::HashSet<u32> {
    let mut children = std::collections::HashMap::<u32, Vec<u32>>::new();
    for (id, parent, _) in all {
        children.entry(*parent).or_default().push(*id);
    }
    let mut next: Vec<u32> = all.iter().filter(|p| p.2 == group).map(|p| p.0).collect();
    let mut found = std::collections::HashSet::new();
    while let Some(id) = next.pop() {
        if found.insert(id) {
            next.extend(children.get(&id).into_iter().flatten());
        }
    }
    found
}

/// Resident pages that no other process shares, from `/proc/<pid>/statm`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn own_pages(statm: &str) -> Option<u64> {
    let mut n = statm.split_whitespace().map(|n| n.parse::<u64>().ok());
    let resident = n.nth(1)??;
    Some(resident.saturating_sub(n.next()??))
}

#[cfg_attr(any(windows, target_os = "linux"), allow(dead_code))]
fn sum_of_ps(text: &str, group: u32) -> u64 {
    let kb = |line: &str| {
        let mut n = line.split_whitespace().map(|n| n.parse::<u64>().ok());
        let same = n.next()?? == u64::from(group);
        let rss = n.next()??;
        same.then_some(rss)
    };
    text.lines().filter_map(kb).sum::<u64>() * 1024
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Seen {
    pub peak: u64,
    pub least: Option<Machine>,
    pub least_disk: Option<u64>,
    /// The largest programs when memory was short.
    pub programs: Vec<String>,
    pub kernel_killed: bool,
}

pub(crate) struct Watcher {
    end: Sender<()>,
    thread: JoinHandle<Seen>,
}

impl Watcher {
    /// `uses` hears what the check uses now, about once a second. The receiver gets a message when
    /// the check has to be stopped.
    pub(crate) fn start(
        meter: Meter,
        own_limit: Option<u64>,
        disk: PathBuf,
        uses: impl Fn(u64) + Send + 'static,
    ) -> (Option<Watcher>, oneshot::Receiver<Stopped>) {
        if let Some(limit) = own_limit {
            meter.limit(limit);
        }
        let (end, ended) = channel::<()>();
        let (stop, stopped) = oneshot::channel();
        let mut stop = Some(stop);
        let run = move || {
            let kills_before = kernel_kills();
            let mut seen = Seen::default();
            let mut now = 0;
            let mut told = 0u64;
            let mut counted: Option<Instant> = None;
            let mut low_since: Option<Instant> = None;
            let mut rounds = 0u32;
            #[cfg(windows)]
            let mut pace = match &meter {
                Meter::Job(job) => Some(crate::starve::Pace::new(job.clone())),
                Meter::Nothing => None,
            };
            loop {
                let ends = !matches!(ended.recv_timeout(LOOK), Err(RecvTimeoutError::Timeout));
                if let Some(peak) = meter.peak() {
                    seen.peak = seen.peak.max(peak);
                }
                let machine = Machine::read();
                if let Some(m) = machine
                    && seen.least.is_none_or(|l| m.available < l.available)
                {
                    seen.least = Some(m);
                }
                // Free disk space changes slowly, and right after a failure it still shows.
                if ends || rounds.is_multiple_of(10) {
                    let free = disk_free(&disk);
                    seen.least_disk = seen.least_disk.into_iter().chain(free).min();
                }
                rounds = rounds.wrapping_add(1);
                if ends {
                    break;
                }
                #[cfg(windows)]
                if let Some(pace) = &mut pace {
                    pace.look();
                }
                if counted.is_none_or(|at| at.elapsed() >= COUNT) {
                    counted = Some(Instant::now());
                    now = meter.now().unwrap_or(0);
                    seen.peak = seen.peak.max(now);
                    if now.abs_diff(told) > 16 << 20 {
                        told = now;
                        uses(now);
                    }
                }
                if own_limit.is_some_and(|limit| now > limit)
                    && let Some(stop) = stop.take()
                {
                    let _ = stop.send(Stopped::OwnLimit);
                }
                let Some(m) = machine else { continue };
                // Stopping a small check would free nothing worth having.
                if m.available < m.critical() && now > m.critical() / 2 {
                    let since = *low_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= PATIENCE
                        && let Some(stop) = stop.take()
                    {
                        let _ = stop.send(Stopped::Computer);
                    }
                } else {
                    low_since = None;
                }
                if m.available < m.low() && seen.programs.is_empty() {
                    seen.programs = largest_programs();
                }
            }
            seen.kernel_killed = kernel_kills() > kills_before;
            seen
        };
        let thread = std::thread::Builder::new()
            .name("preci-watch".into())
            .spawn(run)
            .ok();
        (thread.map(|thread| Watcher { end, thread }), stopped)
    }

    pub(crate) fn finish(self) -> Seen {
        let _ = self.end.send(());
        self.thread.join().unwrap_or_default()
    }
}

/// `node 3.1 GB`, the three that use most, all processes of one name together.
fn largest_programs() -> Vec<String> {
    // No `tasklist`: on a computer short of memory it has been seen to hang for minutes.
    #[cfg(windows)]
    return largest(crate::win32::programs().into_iter());
    #[cfg(unix)]
    {
        let mut cmd = preci_core::proc::system("ps");
        cmd.args(["-axo", "rss=,comm="]);
        let text = crate::machine::told_by(&mut cmd).unwrap_or_default();
        largest(text.lines().filter_map(of_ps))
    }
}

fn largest(all: impl Iterator<Item = (String, u64)>) -> Vec<String> {
    let mut sums = std::collections::HashMap::<String, u64>::new();
    for (name, kb) in all {
        *sums.entry(name).or_default() += kb;
    }
    let mut sums: Vec<_> = sums.into_iter().collect();
    sums.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    sums.iter()
        .take(3)
        .map(|(name, kb)| format!("{name} {}", preci_core::report::size_of(kb * 1024)))
        .collect()
}

#[cfg_attr(windows, allow(dead_code))]
fn of_ps(line: &str) -> Option<(String, u64)> {
    let (kb, path) = line.trim().split_once(char::is_whitespace)?;
    let name = path.trim().rsplit('/').next()?.to_string();
    Some((name, kb.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_linux_and_macos_say_about_a_group() {
        assert_eq!(
            parent_and_group("12 (a b) c) S 1 77 77 0 -1"),
            Some((1, 77))
        );
        assert_eq!(own_pages("1000 300 120 5 0 80 0"), Some(180));
        assert_eq!(sum_of_ps("  7  100\n 77 20\n 77   5\n", 77), 25 * 1024);
    }

    /// pnpm starts a script in a process group of its own.
    #[test]
    fn a_check_is_all_that_it_started_also_in_another_group() {
        // (process, parent, group)
        let all = [
            (10, 1, 10),
            (11, 10, 10),
            (12, 11, 12),
            (13, 12, 13),
            (20, 1, 20),
            (21, 20, 20),
        ];
        let mut got: Vec<u32> = of_check(&all, 10).into_iter().collect();
        got.sort_unstable();
        assert_eq!(got, [10, 11, 12, 13]);
        // The leader is gone and another process took its children in: the group still counts.
        let orphan = [(11, 1, 10), (12, 11, 12)];
        assert_eq!(of_check(&orphan, 10).len(), 2);
    }

    #[test]
    fn names_the_largest_programs() {
        let list = [("node", 1 << 20), ("node", 1 << 20), ("a", 8)];
        let got = largest(list.into_iter().map(|(n, kb)| (n.to_string(), kb)));
        assert_eq!(got, ["node 2.0 GB", "a 0 MB"]);
        let got = largest(
            ["  2048 /usr/bin/ld", "1024 cc1"]
                .into_iter()
                .filter_map(of_ps),
        );
        assert_eq!(got, ["ld 2 MB", "cc1 1 MB"]);
        assert!(!largest_programs().is_empty());
    }
}
