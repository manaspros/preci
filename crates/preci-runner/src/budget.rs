//! One memory budget for every preci of this user on this computer.
//!
//! Each preci process has two files in the budget folder: `<id>.json` says what it runs and waits
//! for, and `<id>.alive` stays locked for as long as the process lives. The system drops that lock
//! when the process ends, however it ends, so whoever can take it knows that the owner is gone
//! and clears its files away. A third file, `lock`, is held for the moment it takes to look and
//! decide. If any of this can't be used, preci plans with its own checks only: a problem with the
//! folder must not keep a check from running.
//!
//! The line is first come, first served. A check that fits may pass one that doesn't fit yet, but
//! each waiting check is passed at most [`MOST_PASSES`] times. Then everything behind it waits, so
//! that room for it comes free. `line.json` keeps that count and when each check last asked.
//!
//! No deadlock: when nothing runs, the first in line starts whatever it needs, a check never holds
//! one place while it waits for another, and a preci inside a check ([`INSIDE`]) counts as part of
//! that check. Two commands of one pipeline ([`Typed`]) don't wait for each other, and nothing waits
//! for a server to end. A waiter that no longer asks, such as a suspended process, holds nobody up.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::machine::Machine;
use preci_core::lock::LockFile;

/// Set for every check: the id of the preci that started it.
pub const INSIDE: &str = "PRECI_INSIDE";

/// How often others may pass one check that waits.
const MOST_PASSES: u32 = 3;
/// A waiter asks several times a second. One that hasn't for this long keeps no place.
const SILENT: Duration = Duration::from_secs(10);
/// Checks that share the cores between them. With more, each would get too few to be of use.
const SHARERS: usize = 4;
/// Tries to get the lock on the folder, 5 ms apart. Counted, not timed: while the computer sleeps,
/// or is so loaded that nobody gets anywhere, the holder needs the time as well.
const TRIES: u32 = 600;
/// So many questions in a row without the lock mean that its holder is stuck.
const STUCK: u32 = 10;

/// Memory as a function of the workers that a tool starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Need {
    pub base: u64,
    pub per_worker: u64,
}

impl Need {
    pub fn with(&self, workers: usize) -> u64 {
        self.base
            .saturating_add(self.per_worker.saturating_mul(workers as u64))
    }
}

/// Whether a command ends by itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ends {
    /// A check or a build.
    #[default]
    Yes,
    /// Nobody can tell: it may be a server.
    Unsure,
    /// A dev server or a watcher.
    No,
}

/// What is special about a command that somebody typed (`preci --`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Typed {
    pub ends: Ends,
    /// The pipe that it reads from and the one that it writes to: the same text for both ends of a
    /// pipe, and an empty one when the system doesn't tell which pipe it is.
    pub input: Option<String>,
    pub output: Option<String>,
    /// The shells above it.
    pub shells: Vec<u32>,
}

impl Typed {
    /// Whether both are part of one pipeline. If one waits for the other to end, neither does: a pipe
    /// fills up when nobody reads it. Something else may be between them.
    fn is_piped_with(&self, other: &Typed) -> bool {
        let differ = |a: &Option<String>, b: &Option<String>| {
            a != b || a.as_deref().is_none_or(str::is_empty)
        };
        // Two that only share the pipes of their shell are beside each other.
        let feeds = |a: &Typed, b: &Typed| {
            a.output.is_some()
                && b.input.is_some()
                && differ(&a.output, &b.output)
                && differ(&a.input, &b.input)
        };
        self.shells.iter().any(|id| other.shells.contains(id))
            && (feeds(self, other) || feeds(other, self))
    }
}

/// One check that runs, or waits to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub n: u64,
    /// The process that owns it.
    pub owner: String,
    /// The run it belongs to, for `preci wait` and `preci status`.
    pub run: String,
    /// For people: `test of web`.
    pub what: String,
    /// Milliseconds since 1970.
    pub since: u64,
    pub running: bool,
    pub need: Need,
    /// `need` is from an earlier run, not a guess before the first one.
    #[serde(default)]
    pub measured: bool,
    /// Never start more workers than this.
    pub most_workers: usize,
    /// Nothing may run beside it.
    pub alone: bool,
    /// The person limits the cores of this computer: the workers of all that run stay within it.
    #[serde(default)]
    pub limited: bool,
    /// Once it runs: the workers that its tools were asked to start at most.
    #[serde(default)]
    pub workers: usize,
    /// Once it runs: what it may use and what it uses now.
    pub planned: u64,
    pub used: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed: Option<Typed>,
    /// While it waits: how many others passed it, and when it last asked. From `line.json`.
    #[serde(skip)]
    pub passed: u32,
    #[serde(skip)]
    pub asked: u64,
}

impl Claim {
    fn ends(&self) -> Ends {
        self.typed.as_ref().map_or(Ends::Yes, |t| t.ends)
    }

    fn key(&self) -> String {
        format!("{}/{}", self.owner, self.n)
    }
}

/// What the line knows about one waiter. Whoever holds the lock may change it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct Place {
    passed: u32,
    asked: u64,
}

type Line = BTreeMap<String, Place>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Start {
        workers: usize,
        planned: u64,
    },
    Wait(Waiting),
    /// Others hold the folder right now, so nothing is known. Ask again.
    Busy,
}

/// Why a check doesn't start yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Waiting {
    /// 1 for the next in line.
    pub place: usize,
    /// It waits for a free core, not for memory.
    pub cores: bool,
    /// What runs now.
    pub for_: Vec<String>,
    /// Something of another preci runs, and nothing of this one.
    pub for_others_only: bool,
    /// Those of `for_` that may be servers.
    pub unsure: Vec<String>,
}

/// The cores of a limit that what may be a server holds among `running`: half of it at most, so
/// that it never keeps every check waiting. One that turns out to be a server holds none.
fn maybe_servers(running: &[&Claim], machine: &Machine) -> usize {
    let unsure = running.iter().filter(|c| c.ends() == Ends::Unsure);
    let held: usize = unsure.map(|c| c.workers).sum();
    held.min(machine.cores / 2)
}

/// The cores that `running` leaves free for `me`, where the person limits them. Else all.
fn free_cores(me: &Claim, running: &[&Claim], machine: &Machine) -> usize {
    if !me.limited {
        return usize::MAX;
    }
    let ends = running.iter().filter(|c| c.ends() != Ends::Unsure);
    let taken: usize = ends.map(|c| c.workers).sum();
    let taken = taken.saturating_add(maybe_servers(running, machine));
    machine.cores.max(1).saturating_sub(taken)
}

/// Whether too few cores are free to start `me` beside `running`: fewer than two, where there are
/// two that what may be a server doesn't hold.
fn no_core_left(me: &Claim, running: &[&Claim], machine: &Machine) -> bool {
    let left = machine
        .cores
        .saturating_sub(maybe_servers(running, machine));
    let least = left.min(me.most_workers).clamp(1, 2);
    !running.is_empty() && free_cores(me, running, machine) < least
}

/// The workers and the memory `me` would start with beside `running`. `None`: it doesn't fit.
/// `kept`: memory that others may still take.
fn fits(
    me: &Claim,
    running: &[&Claim],
    kept: u64,
    sharers: usize,
    machine: &Machine,
) -> Option<(usize, u64)> {
    let most = me.most_workers.clamp(1, machine.cores.max(1));
    // Two at least where there are two and the memory has room: with one, a build takes twice as
    // long, and checks that wait for one lock, such as two of cargo, take as long as one after the
    // other.
    let mut workers = machine
        .cores
        .div_ceil(sharers.clamp(1, SHARERS))
        .max(2)
        .clamp(1, most);
    if no_core_left(me, running, machine) {
        return None;
    }
    // One check always runs, also when servers hold every core.
    workers = workers.min(free_cores(me, running, machine).max(1));
    let promised: u64 = running
        .iter()
        .map(|c| c.planned.saturating_sub(c.used))
        .sum();
    let free = machine
        .room
        .saturating_sub(machine.reserve())
        .saturating_sub(promised)
        .saturating_sub(kept);
    // With nothing beside it, waiting would not make more room. Fewer workers may help. Down to one
    // only when an earlier run showed that two don't fit: two would end for lack of memory and run
    // again. A guess is too careful for that, and one worker takes twice the time.
    let fewest = if running.is_empty() {
        if me.measured && me.need.with(1) <= free {
            1
        } else {
            workers.min(2)
        }
    } else {
        workers.div_ceil(2).max(2).min(workers)
    };
    while workers > fewest && me.need.with(workers) > free {
        workers -= 1;
    }
    let need = me.need.with(workers);
    if running.is_empty() {
        return Some((workers, need));
    }
    // One that takes most of the computer runs alone, also when there seems to be room now.
    let room = machine.total.saturating_sub(machine.reserve());
    let big = |bytes: u64| bytes > room / 5 * 3;
    let alone = me.alone || big(need) || running.iter().any(|c| c.alone || big(c.planned));
    (!alone && need <= free).then_some((workers, need))
}

/// The claims that wait before `me`, in order.
fn before<'a>(me: &Claim, claims: &'a [Claim], now: u64) -> Vec<&'a Claim> {
    let order = |c: &Claim| (c.since, c.owner.clone(), c.n);
    let silent =
        |c: &Claim| u128::from(now.saturating_sub(c.asked.max(c.since))) > SILENT.as_millis();
    let mut found: Vec<&Claim> = claims
        .iter()
        .filter(|c| !c.running && order(c) < order(me) && !silent(c))
        .collect();
    found.sort_by_key(|c| order(c));
    found
}

/// Whether `me` may start, given every claim of this user (`me` among them).
pub fn decide(me: &Claim, claims: &[Claim], machine: &Machine, now: u64) -> Answer {
    let running: Vec<&Claim> = claims
        .iter()
        .filter(|c| c.running && c.key() != me.key())
        .collect();
    let partner = |c: &&&Claim| match (&me.typed, &c.typed) {
        (Some(me), Some(c)) => me.is_piped_with(c),
        _ => false,
    };
    if running.iter().any(|c| partner(&c)) {
        let least = (1, me.need.with(1));
        let (workers, planned) = fits(me, &running, 0, claims.len(), machine).unwrap_or(least);
        return Answer::Start { workers, planned };
    }
    // A server never makes room by ending, and what runs beside it may need it. So nothing waits for
    // it, but what it takes is taken.
    let (servers, running): (Vec<&Claim>, Vec<&Claim>) =
        running.into_iter().partition(|c| c.ends() == Ends::No);
    let left = |c: &&Claim| c.planned.saturating_sub(c.used);
    let kept: u64 = servers.iter().map(left).sum();
    let before = before(me, claims, now);
    // Only those that fit side by side share the cores. One that has to wait takes none.
    let room = machine
        .room
        .saturating_sub(machine.reserve())
        .saturating_sub(kept);
    let waiting = claims
        .iter()
        .filter(|c| !c.running && c.key() != me.key() && c.ends() != Ends::No);
    let mut taken: u64 = running.iter().map(left).sum();
    let beside = std::iter::once(me)
        .chain(waiting)
        .take_while(|c| {
            taken = taken.saturating_add(c.need.with(1));
            taken <= room
        })
        .count();
    let sharers = running.len() + beside.max(1);
    let fits = |c: &Claim| fits(c, &running, kept, sharers, machine);
    // One that can start does so first, and one that was passed often enough is passed no more.
    let must_wait = before
        .iter()
        .any(|c| c.passed >= MOST_PASSES || fits(c).is_some());
    if !must_wait && let Some((workers, planned)) = fits(me) {
        return Answer::Start { workers, planned };
    }
    let ahead = if running.is_empty() {
        &before
    } else {
        &running
    };
    Answer::Wait(Waiting {
        place: before.len() + 1,
        cores: no_core_left(me, &running, machine),
        for_: ahead.iter().map(|c| c.what.clone()).collect(),
        for_others_only: ahead.iter().all(|c| c.owner != me.owner),
        unsure: ahead
            .iter()
            .filter(|c| c.ends() == Ends::Unsure)
            .map(|c| c.what.clone())
            .collect(),
    })
}

pub(crate) fn now_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// The place where the claims of all processes meet.
pub(crate) struct Budget {
    /// `None`: only this process counts.
    shared: Option<Shared>,
    pub(crate) id: String,
    mine: Mutex<Vec<Claim>>,
    /// Used when there is no folder.
    line: Mutex<Line>,
    next: AtomicU64,
    /// The others don't know the latest claims yet, because the folder was busy.
    unpublished: AtomicBool,
    /// Questions in a row that found the folder busy.
    busy: AtomicU32,
}

struct Shared {
    dir: PathBuf,
    /// Locked until this process ends.
    _alive: LockFile,
}

/// The time, or a little later: no two calls in this process get the same one, however fast they
/// follow each other.
fn own_ms() -> u64 {
    static LAST: Mutex<u64> = Mutex::new(0);
    let mut last = lock(&LAST);
    *last = now_ms().max(*last + 1);
    *last
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Budget {
    pub(crate) fn open(dir: Option<&Path>) -> Budget {
        let id = format!("{}-{:x}", std::process::id(), own_ms());
        Budget {
            shared: dir.and_then(|dir| Shared::open(dir, &id).ok()),
            id,
            mine: Mutex::default(),
            line: Mutex::default(),
            next: AtomicU64::new(1),
            unpublished: AtomicBool::new(false),
            busy: AtomicU32::new(0),
        }
    }

    /// Join the line. The claim goes when the returned value does.
    pub(crate) fn join(self: &Arc<Self>, mut claim: Claim) -> Slot {
        claim.n = self.next.fetch_add(1, Ordering::Relaxed);
        claim.owner.clone_from(&self.id);
        claim.since = now_ms();
        let n = claim.n;
        lock(&self.mine).push(claim);
        self.publish();
        Slot {
            budget: Arc::clone(self),
            n,
        }
    }

    fn publish(&self) {
        if let Some(shared) = &self.shared {
            let done = shared.with_lock(|| {
                let mine = lock(&self.mine).clone();
                shared.write(&self.id, &mine)
            });
            self.unpublished.store(done.is_err(), Ordering::Relaxed);
        }
    }
}

impl Drop for Budget {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            let _ = std::fs::remove_file(shared.dir.join(format!("{}.json", self.id)));
            // Windows removes it once the lock is gone; else the next preci does.
            let _ = std::fs::remove_file(shared.dir.join(format!("{}.alive", self.id)));
        }
    }
}

/// A place in the line, and later the right to run.
pub(crate) struct Slot {
    budget: Arc<Budget>,
    n: u64,
}

impl Slot {
    /// Ask once. `Start` has already taken the memory from the budget.
    pub(crate) fn ask(&self, machine: &Machine) -> Answer {
        let decide_now = |others: Vec<Claim>, line: &mut Line| {
            let now = now_ms();
            let mut mine = lock(&self.budget.mine);
            let mut all: Vec<Claim> = mine.iter().cloned().chain(others).collect();
            let Some(me) = mine.iter_mut().find(|c| c.n == self.n) else {
                return Answer::Wait(Waiting::default());
            };
            line.retain(|key, _| all.iter().any(|c| !c.running && c.key() == *key));
            line.entry(me.key()).or_default().asked = now;
            for c in &mut all {
                let place = line.get(&c.key()).copied().unwrap_or_default();
                (c.passed, c.asked) = (place.passed, place.asked);
            }
            let answer = decide(me, &all, machine, now);
            if let Answer::Start { workers, planned } = answer {
                for passed in before(me, &all, now) {
                    line.entry(passed.key()).or_default().passed += 1;
                }
                line.remove(&me.key());
                me.running = true;
                me.planned = planned;
                me.workers = workers;
            }
            answer
        };
        let Some(shared) = &self.budget.shared else {
            return decide_now(Vec::new(), &mut lock(&self.budget.line));
        };
        let asked = shared.with_lock(|| {
            let mut line = shared.line();
            let answer = decide_now(shared.others(&self.budget.id), &mut line);
            shared.write_line(&line)?;
            let unpublished = &self.budget.unpublished;
            if matches!(answer, Answer::Start { .. }) || unpublished.load(Ordering::Relaxed) {
                shared.write(&self.budget.id, &lock(&self.budget.mine))?;
                unpublished.store(false, Ordering::Relaxed);
            }
            Ok(answer)
        });
        let busy = &self.budget.busy;
        match asked {
            Ok(answer) => {
                busy.store(0, Ordering::Relaxed);
                answer
            }
            // To plan as if nobody else ran would start too much when the computer is busiest.
            Err(e)
                if e.kind() == io::ErrorKind::TimedOut
                    && busy.fetch_add(1, Ordering::Relaxed) < STUCK =>
            {
                Answer::Busy
            }
            Err(_) => decide_now(Vec::new(), &mut lock(&self.budget.line)),
        }
    }

    /// Start whatever the others have been promised.
    pub(crate) fn insist(&self, planned: u64) {
        if let Some(me) = lock(&self.budget.mine).iter_mut().find(|c| c.n == self.n) {
            me.running = true;
            me.planned = planned;
            me.workers = 1;
        }
        self.budget.publish();
    }

    pub(crate) fn uses(&self, bytes: u64) {
        if let Some(me) = lock(&self.budget.mine).iter_mut().find(|c| c.n == self.n) {
            me.used = bytes;
        }
        self.budget.publish();
    }

    /// What else runs now, for people.
    pub(crate) fn beside(&self) -> Vec<String> {
        let mine = lock(&self.budget.mine).clone();
        let others = match &self.budget.shared {
            Some(s) => s
                .with_lock(|| Ok(s.others(&self.budget.id)))
                .unwrap_or_default(),
            None => Vec::new(),
        };
        mine.iter()
            .filter(|c| c.n != self.n)
            .chain(&others)
            .filter(|c| c.running)
            .map(|c| c.what.clone())
            .collect()
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        lock(&self.budget.mine).retain(|c| c.n != self.n);
        self.budget.publish();
    }
}

impl Shared {
    fn open(dir: &Path, id: &str) -> io::Result<Shared> {
        std::fs::create_dir_all(dir)?;
        // Without this the whole run would plan alone, so it is worth some patience.
        hold_within(dir, TRIES * STUCK, || {
            let alive = LockFile::new(open(&dir.join(format!("{id}.alive")))?);
            // Never a wait: every other preci needs the folder that is held here.
            alive.try_lock()?;
            Ok(Shared {
                dir: dir.to_path_buf(),
                _alive: alive,
            })
        })
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        hold(&self.dir, f)
    }

    fn write(&self, id: &str, claims: &[Claim]) -> io::Result<()> {
        std::fs::write(
            self.dir.join(format!("{id}.json")),
            serde_json::to_vec(claims)?,
        )
    }

    /// Unreadable counts as empty: then the counting starts again.
    fn line(&self) -> Line {
        std::fs::read(self.dir.join(LINE).with_extension("json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn write_line(&self, line: &Line) -> io::Result<()> {
        std::fs::write(
            self.dir.join(LINE).with_extension("json"),
            serde_json::to_vec(line)?,
        )
    }

    fn others(&self, id: &str) -> Vec<Claim> {
        claims_in(&self.dir, Some(id))
    }
}

fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

/// Run `f` while no other preci looks at or changes the folder. The lock is held for milliseconds.
/// `TimedOut` when it can't be had for some seconds.
fn hold<T>(dir: &Path, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    hold_within(dir, TRIES, f)
}

fn hold_within<T>(dir: &Path, tries: u32, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let file = LockFile::new(open(&dir.join("lock"))?);
    for _ in 0..tries {
        match file.try_lock() {
            Ok(()) => return f(),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

/// Whether the preci with this id still runs.
fn lives(dir: &Path, id: &str) -> bool {
    let Ok(file) = OpenOptions::new()
        .write(true)
        .open(dir.join(format!("{id}.alive")))
    else {
        return false;
    };
    matches!(
        LockFile::new(file).try_lock(),
        Err(TryLockError::WouldBlock)
    )
}

/// The claims of all living processes except `me`. Clears away what the others left behind. Call
/// it with the lock held.
fn claims_in(dir: &Path, me: Option<&str>) -> Vec<Claim> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let (Some(id), Some(kind)) = (
            path.file_stem().and_then(|s| s.to_str()),
            path.extension().and_then(|s| s.to_str()),
        ) else {
            continue;
        };
        if !matches!(kind, "json" | "alive") || id == HISTORY || id == LINE || Some(id) == me {
            continue;
        }
        if !lives(dir, id) {
            let _ = std::fs::remove_file(&path);
        } else if kind == "json" {
            let text = std::fs::read(&path).unwrap_or_default();
            found.extend(serde_json::from_slice::<Vec<Claim>>(&text).unwrap_or_default());
        }
    }
    found
}

/// `history.json` in the same folder is no claim.
pub(crate) const HISTORY: &str = "history";
/// Neither is `line.json`.
const LINE: &str = "line";

/// What every preci of this user runs and waits for now. For `preci status` and `preci wait`.
pub fn look(dir: &Path) -> Vec<Claim> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut claims = hold(dir, || Ok(claims_in(dir, None))).unwrap_or_default();
    claims.sort_by_key(|c| (!c.running, c.since));
    claims
}

/// Whether this process was started by a check of a preci that still runs.
pub(crate) fn inside_another(dir: &Path) -> bool {
    std::env::var(INSIDE).is_ok_and(|id| {
        // The name of a file in `dir`, and nothing else.
        id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') && lives(dir, &id)
    })
}

pub(crate) fn with_folder<T>(dir: &Path, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    std::fs::create_dir_all(dir)?;
    hold(dir, f)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn machine(available: u64) -> Machine {
        Machine {
            total: 16 * GB,
            available: available * GB,
            room: available * GB,
            cores: 8,
            own_limit: false,
        }
    }

    fn claim(n: u64, owner: &str, gb: u64) -> Claim {
        Claim {
            n,
            owner: owner.into(),
            run: "r".into(),
            what: format!("{owner}{n}"),
            since: n,
            running: false,
            need: Need {
                base: gb * GB,
                per_worker: 0,
            },
            measured: false,
            most_workers: usize::MAX,
            alone: false,
            limited: false,
            workers: 0,
            planned: 0,
            used: 0,
            typed: None,
            passed: 0,
            asked: 0,
        }
    }

    fn typed(mut c: Claim, input: Option<&str>, output: Option<&str>, shell: u32) -> Claim {
        c.typed = Some(Typed {
            ends: Ends::Unsure,
            input: input.map(String::from),
            output: output.map(String::from),
            shells: vec![7, shell],
        });
        c
    }

    /// `a | b` in either order, also with something in between, and nothing else.
    #[test]
    fn only_commands_of_one_pipeline_start_beside_each_other() {
        let starts = |first: Claim, second: Claim| {
            let all = [running(first), second.clone()];
            matches!(
                decide(&second, &all, &machine(6), 5),
                Answer::Start { workers: 1, .. }
            )
        };
        let writer = |n| typed(claim(n, "a", 5), None, Some("p"), 1);
        let reader = |n, pipe| typed(claim(n, "b", 5), Some(pipe), Some("out"), 1);
        for pipe in ["p", "after tee", ""] {
            assert!(starts(writer(1), reader(2, pipe)), "{pipe}");
            assert!(starts(reader(1, pipe), writer(2)), "{pipe}");
        }
        // Both only have the pipes of their shell, or no pipe, or no shell in common.
        let beside = |n| typed(claim(n, "a", 5), Some("in"), Some("out"), 1);
        assert!(!starts(beside(1), beside(2)));
        assert!(!starts(
            typed(claim(1, "a", 5), None, Some("out"), 1),
            beside(2)
        ));
        assert!(!starts(
            typed(claim(1, "a", 5), None, None, 1),
            reader(2, "p")
        ));
        let mut elsewhere = writer(1);
        elsewhere.typed.as_mut().unwrap().shells = vec![9];
        assert!(!starts(elsewhere, reader(2, "p")));
        assert!(!starts(claim(1, "a", 5), reader(2, "p")));
    }

    #[test]
    fn nothing_waits_for_a_server_and_its_memory_still_counts() {
        let mut server = running(typed(claim(1, "s", 5), None, None, 1));
        let me = claim(2, "b", 5);
        let ask = |server: &Claim| decide(&me, &[server.clone(), me.clone()], &machine(9), 5);
        let Answer::Wait(waiting) = ask(&server) else {
            panic!("there is no room for both");
        };
        assert_eq!(waiting.unsure, ["s1"]);
        server.typed.as_mut().unwrap().ends = Ends::No;
        assert!(matches!(ask(&server), Answer::Start { .. }));
        // Beside a check that ends, what the server may still take is missing.
        let check = running(claim(3, "c", 1));
        let small = claim(4, "d", 3);
        let all = [server.clone(), check.clone(), small.clone()];
        assert!(matches!(
            decide(&small, &all, &machine(9), 5),
            Answer::Wait(_)
        ));
        let all = [check, small.clone()];
        assert!(matches!(
            decide(&small, &all, &machine(9), 5),
            Answer::Start { .. }
        ));
    }

    fn running(mut c: Claim) -> Claim {
        c.running = true;
        c.planned = c.need.base;
        c
    }

    fn starts(me: &Claim, all: &[Claim], m: &Machine, now: u64) -> bool {
        matches!(decide(me, all, m, now), Answer::Start { .. })
    }

    fn on(cores: usize) -> Machine {
        Machine {
            cores,
            ..machine(64)
        }
    }

    fn limited(n: u64, owner: &str) -> Claim {
        let mut c = claim(n, owner, 1);
        c.limited = true;
        c
    }

    fn holding(mut c: Claim, workers: usize) -> Claim {
        c.workers = workers;
        running(c)
    }

    #[test]
    fn with_a_limit_on_cores_a_check_that_finds_none_free_waits() {
        let me = limited(3, "c");
        let all = [
            holding(limited(1, "a"), 2),
            holding(limited(2, "b"), 2),
            me.clone(),
        ];
        let answer = decide(&me, &all, &on(4), 5);
        let Answer::Wait(waiting) = answer else {
            panic!("{answer:?}")
        };
        assert!(waiting.cores);
        // All that is free is one, and a check never gets fewer than two where there are two.
        let all = [holding(limited(1, "a"), 3), me.clone()];
        assert!(!starts(&me, &all, &on(4), 5));
        let all = [holding(limited(1, "a"), 2), me.clone()];
        assert!(matches!(
            decide(&me, &all, &on(4), 5),
            Answer::Start { workers: 2, .. }
        ));
    }

    #[test]
    fn without_a_limit_running_workers_keep_nobody_waiting() {
        let me = claim(2, "b", 1);
        let all = [holding(claim(1, "a", 1), 4), me.clone()];
        assert!(matches!(
            decide(&me, &all, &on(4), 5),
            Answer::Start { workers: 2, .. }
        ));
    }

    #[test]
    fn a_limit_on_cores_never_keeps_the_only_check_waiting() {
        // A server never ends, so nothing waits for its cores.
        let mut server = holding(typed(limited(1, "a"), None, None, 1), 4);
        server.typed.as_mut().unwrap().ends = Ends::No;
        let me = limited(2, "b");
        assert!(starts(&me, &[server, me.clone()], &on(4), 5));
        let me = limited(1, "a");
        assert!(starts(&me, std::slice::from_ref(&me), &on(1), 5));
    }

    #[test]
    fn a_check_never_gets_more_workers_than_are_free() {
        let me = limited(2, "b");
        let all = [holding(limited(1, "a"), 3), me.clone()];
        // Its share of the two would be three.
        assert!(matches!(
            decide(&me, &all, &on(5), 5),
            Answer::Start { workers: 2, .. }
        ));
    }

    #[test]
    fn what_may_be_a_server_holds_at_most_half_of_the_limit() {
        let maybe = |workers| holding(typed(limited(1, "a"), None, None, 1), workers);
        for (cores, held, free) in [(2, 2, 1), (4, 4, 2), (5, 5, 3), (1, 1, 1)] {
            let me = limited(2, "b");
            let answer = decide(&me, &[maybe(held), me.clone()], &on(cores), 5);
            let Answer::Start { workers, .. } = answer else {
                panic!("{cores}: {answer:?}")
            };
            assert!((1..=free.max(1)).contains(&workers), "{cores}: {workers}");
        }
        // Two of them together hold no more than one.
        let me = limited(3, "c");
        let mut other = maybe(2);
        other.owner = "d".into();
        assert!(starts(&me, &[maybe(2), other, me.clone()], &on(2), 5));
    }

    #[test]
    fn a_check_that_goes_ahead_after_waiting_holds_one_worker() {
        let folder = tempfile::tempdir().unwrap();
        let budget = Arc::new(Budget::open(Some(folder.path())));
        let slot = budget.join(limited(1, "a"));
        slot.insist(1);
        let claims = look(folder.path());
        assert_eq!(claims.len(), 1);
        assert_eq!((claims[0].running, claims[0].workers), (true, 1));
    }

    #[test]
    fn checks_start_together_only_while_they_fit() {
        let a = running(claim(1, "a", 5));
        let b = claim(2, "b", 5);
        assert!(starts(&b, &[a.clone(), b.clone()], &machine(14), 3));
        // 9 free, 1 stays free, 5 are promised to `a`.
        let answer = decide(&b, &[a.clone(), b.clone()], &machine(9), 3);
        let Answer::Wait(waiting) = answer else {
            panic!("{answer:?}")
        };
        assert_eq!(waiting.place, 1);
        assert_eq!(waiting.for_, ["a1"]);
        assert!(waiting.for_others_only);
        // `a` uses its share already, so the free memory no longer has to cover it.
        let used = Claim {
            used: 5 * GB,
            ..a.clone()
        };
        assert!(starts(&b, &[used, b.clone()], &machine(9), 3));
    }

    #[test]
    fn one_check_can_always_run_with_as_few_workers_as_it_takes() {
        let mut huge = claim(1, "a", 100);
        assert!(starts(&huge, &[huge.clone()], &machine(1), 1));
        huge.need = Need {
            base: GB,
            per_worker: GB,
        };
        let answer = decide(&huge, &[huge.clone()], &machine(6), 1);
        // 6 free less 1 leaves room for 1 + 4.
        assert_eq!(
            answer,
            Answer::Start {
                workers: 4,
                planned: 5 * GB
            }
        );
    }

    /// Four `cargo build` checks, measured on a laptop with 32 GB and 22 cores. Together they used
    /// 6.1 to 6.6 GB, because their peaks don't come at the same moment.
    #[test]
    fn four_builds_that_fit_start_together_with_all_their_workers() {
        const MB: u64 = 1 << 20;
        let laptop = Machine {
            total: 32_100 * MB,
            available: 7_055 * MB,
            room: 10_866 * MB,
            cores: 22,
            own_limit: false,
        };
        let mut all: Vec<Claim> = [(415, 291), (439, 307), (360, 252), (340, 238)]
            .iter()
            .zip(1..)
            .map(|((base, per_worker), n)| {
                let mut c = claim(n, "a", 0);
                c.need = Need {
                    base: base * MB,
                    per_worker: per_worker * MB,
                };
                c
            })
            .collect();
        for i in 0..all.len() {
            let answer = decide(&all[i], &all, &laptop, 5);
            let Answer::Start { workers, planned } = answer else {
                panic!("{i}: {answer:?}");
            };
            assert_eq!(workers, 6, "check {i}");
            all[i].running = true;
            all[i].planned = planned;
        }
        // One more would not fit, if they all needed the most at once.
        let mut fifth = claim(9, "a", 0);
        fifth.need.base = 2_000 * MB;
        all.push(fifth.clone());
        assert!(!starts(&fifth, &all, &laptop, 10));
    }

    /// Four larger builds, which no history tells of yet. Each used 3.3 GB with 6 workers, and all at
    /// once left the same laptop with 1 GB.
    #[test]
    fn four_unknown_builds_leave_the_computer_enough() {
        const MB: u64 = 1 << 20;
        let laptop = Machine {
            total: 32_100 * MB,
            available: 11_980 * MB,
            room: 11_980 * MB,
            cores: 22,
            own_limit: false,
        };
        let text = "version: 1\nchecks:\n  x:\n    run: [cargo, build]\n";
        let def = preci_core::config::parse_config(text).unwrap().checks["x"].clone();
        let mut all: Vec<Claim> = (1..=4).map(|n| claim(n, "a", 0)).collect();
        for c in &mut all {
            c.need = crate::history::guess(&def);
        }
        let mut used = 0;
        for i in 0..all.len() {
            if let Answer::Start { workers, planned } = decide(&all[i], &all, &laptop, 5) {
                all[i].running = true;
                all[i].planned = planned;
                used += workers as u64 * 3_380 * MB / 6;
            }
        }
        assert!(
            used + laptop.reserve() < laptop.available,
            "{} MB",
            used / MB
        );
    }

    #[test]
    fn a_heavy_check_runs_alone() {
        let small = running(claim(1, "a", 1));
        let heavy = claim(2, "b", 10);
        assert!(!starts(&heavy, &[small, heavy.clone()], &machine(15), 3));
        let heavy = running(heavy);
        let small = claim(3, "a", 1);
        assert!(!starts(&small, &[heavy, small.clone()], &machine(15), 3));
    }

    #[test]
    fn a_small_check_passes_a_big_one_only_so_often() {
        let run = running(claim(1, "a", 6));
        let mut big = claim(2, "b", 7);
        let small = claim(3, "c", 1);
        let may = |big: &Claim, now| {
            let all = [run.clone(), big.clone(), small.clone()];
            starts(&small, &all, &machine(10), now)
        };
        assert!(may(&big, 4));
        big.passed = MOST_PASSES;
        assert!(!may(&big, 4));
        // It has stopped asking, so nobody waits for it.
        assert!(may(&big, 60_000));
        big.asked = 59_000;
        assert!(!may(&big, 60_000));
    }

    #[test]
    fn one_that_fits_is_not_passed_whoever_asks_first() {
        let (a, b) = (claim(1, "a", 2), claim(2, "b", 2));
        let all = [a.clone(), b.clone()];
        // Nothing runs, and still the order counts.
        assert!(!starts(&b, &all, &machine(14), 3));
        assert!(starts(&a, &all, &machine(14), 3));
    }

    /// Six processes, one slot's worth of memory, and the last in line always asks first.
    #[test]
    fn six_waiters_start_in_the_order_they_came() {
        let dir = tempfile::tempdir().unwrap();
        let mut waiting: Vec<(usize, Slot)> = (0..6)
            .map(|i| {
                std::thread::sleep(Duration::from_millis(3));
                let budget = Arc::new(Budget::open(Some(dir.path())));
                (i, budget.join(claim(0, "", 6)))
            })
            .collect();
        let mut order = Vec::new();
        while !waiting.is_empty() {
            let started: Vec<usize> = (0..waiting.len())
                .rev()
                .filter(|i| matches!(waiting[*i].1.ask(&machine(10)), Answer::Start { .. }))
                .collect();
            assert_eq!(started.len(), 1, "one at a time");
            // Dropping it is the end of the check.
            order.push(waiting.remove(started[0]).0);
        }
        assert_eq!(order, [0, 1, 2, 3, 4, 5]);
    }

    /// Small checks keep coming, and the big one still gets its turn.
    #[test]
    fn a_big_one_does_not_starve() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            std::thread::sleep(Duration::from_millis(3));
            Arc::new(Budget::open(Some(dir.path())))
        };
        let machine = machine(10);
        let start = |slot: &Slot| matches!(slot.ask(&machine), Answer::Start { .. });
        let mut small = open().join(claim(0, "", 1));
        assert!(start(&small));
        let big = open().join(claim(0, "", 12));
        let mut passes = 0;
        for _ in 0..20 {
            if start(&big) {
                assert_eq!(passes, MOST_PASSES);
                return;
            }
            let next = open().join(claim(0, "", 1));
            if start(&next) {
                passes += 1;
                small = next;
            } else {
                // The last small one ends, and `next` stays in line behind the big one.
                drop(small);
                assert!(!start(&next), "it is the big one's turn");
                assert!(start(&big));
                assert_eq!(passes, MOST_PASSES);
                return;
            }
        }
        panic!("the big one never started");
    }

    /// Three builds in a container with 1 GB and 2 cores: only one can run, so it gets both.
    #[test]
    fn those_that_cannot_run_beside_it_take_no_share_of_the_cores() {
        const MB: u64 = 1 << 20;
        let small = |total: u64| Machine {
            total: total * MB,
            available: total * MB,
            room: total * MB,
            cores: 2,
            own_limit: false,
        };
        let builds: Vec<Claim> = (1..=3)
            .map(|n| {
                let mut c = claim(n, "a", 0);
                c.need = Need {
                    base: 750 * MB,
                    per_worker: 525 * MB,
                };
                c
            })
            .collect();
        for total in [1024, 2048, 4096] {
            let answer = decide(&builds[0], &builds, &small(total), 5);
            let Answer::Start { workers, .. } = answer else {
                panic!("{answer:?}")
            };
            assert_eq!(workers, 2, "{total} MB");
        }
        // With many cores and room for one only, that one gets them all, not a third.
        let large = Machine {
            total: 4096 * MB,
            available: 4096 * MB,
            room: 2824 * MB,
            cores: 8,
            own_limit: false,
        };
        let mut lean = builds.clone();
        for c in &mut lean {
            c.need = Need {
                base: 1000 * MB,
                per_worker: 50 * MB,
            };
        }
        let answer = decide(&lean[0], &lean, &large, 5);
        let Answer::Start { workers, .. } = answer else {
            panic!("{answer:?}")
        };
        assert_eq!(workers, 8);
    }

    /// A second worker that does not fit would end in an out of memory kill and a second run.
    #[test]
    fn one_worker_when_two_are_measured_not_to_fit_and_one_does() {
        const MB: u64 = 1 << 20;
        // 1088 MB free beside the reserve of 1 GB.
        let small = Machine {
            total: 4096 * MB,
            available: 2112 * MB,
            room: 2112 * MB,
            cores: 2,
            own_limit: false,
        };
        let mut check = claim(1, "a", 0);
        check.need = Need {
            base: 400 * MB,
            per_worker: 500 * MB,
        };
        // On a guess it keeps two. What an earlier run showed counts.
        for (measured, expected) in [(false, 2), (true, 1)] {
            check.measured = measured;
            let answer = decide(&check, std::slice::from_ref(&check), &small, 5);
            let Answer::Start { workers, .. } = answer else {
                panic!("{answer:?}")
            };
            assert_eq!(workers, expected, "measured: {measured}");
        }
    }

    /// One of cargo's would start with one worker, wait for the lock of the other, and then build
    /// alone at half the speed.
    #[test]
    fn a_second_check_on_two_cores_waits_for_two_workers() {
        const MB: u64 = 1 << 20;
        let small = Machine {
            total: 4096 * MB,
            available: 4096 * MB,
            room: 4096 * MB,
            cores: 2,
            own_limit: false,
        };
        let build = |n| {
            let mut c = claim(n, "a", 0);
            c.need = Need {
                base: 750 * MB,
                per_worker: 525 * MB,
            };
            c
        };
        let mut first = running(build(1));
        first.planned = 1600 * MB;
        let me = build(2);
        let all = [first.clone(), me.clone()];
        assert!(!starts(&me, &all, &small, 5), "enough for one worker only");
        first.used = 1600 * MB;
        let answer = decide(&me, &[first, me.clone()], &small, 5);
        assert!(
            matches!(answer, Answer::Start { workers: 2, .. }),
            "{answer:?}"
        );
    }

    #[test]
    fn the_cores_are_shared() {
        let me = claim(1, "a", 0);
        let workers = |all: &[Claim]| match decide(&me, all, &machine(16), 1) {
            Answer::Start { workers, .. } => workers,
            other => panic!("{other:?}"),
        };
        assert_eq!(workers(std::slice::from_ref(&me)), 8);
        assert_eq!(workers(&[me.clone(), claim(2, "a", 0)]), 4);
        let many: Vec<Claim> = (1..20).map(|n| claim(n, "a", 0)).collect();
        assert_eq!(workers(&many), 2);
    }

    /// The computer is so busy that the lock on the folder can't be had in time.
    #[test]
    fn a_busy_folder_does_not_hide_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let one = Arc::new(Budget::open(Some(dir.path())));
        let two = Arc::new(Budget::open(Some(dir.path())));
        let a = one.join(claim(0, "", 5));
        assert!(matches!(a.ask(&machine(9)), Answer::Start { .. }));
        let busy = open(&dir.path().join("lock")).unwrap();
        busy.lock().unwrap();
        let b = two.join(claim(0, "", 5));
        let answer = b.ask(&machine(9));
        assert!(!matches!(answer, Answer::Start { .. }), "{answer:?}");
        drop(busy);
        // It joined while the folder was busy, and is seen once it asks again.
        assert!(matches!(b.ask(&machine(9)), Answer::Wait(_)));
        assert_eq!(look(dir.path()).len(), 2);
    }

    #[test]
    fn two_of_one_process_never_share_an_id() {
        let ids: std::collections::BTreeSet<String> =
            (0..1000).map(|_| Budget::open(None).id.clone()).collect();
        assert_eq!(ids.len(), 1000);
    }

    #[test]
    fn processes_see_each_other_and_a_dead_owner_is_cleared_away() {
        let dir = tempfile::tempdir().unwrap();
        let one = Arc::new(Budget::open(Some(dir.path())));
        let two = Arc::new(Budget::open(Some(dir.path())));
        assert_ne!(one.id, two.id);
        let a = one.join(claim(0, "", 6));
        let b = two.join(claim(0, "", 6));
        assert!(matches!(a.ask(&machine(10)), Answer::Start { .. }));
        assert!(matches!(b.ask(&machine(10)), Answer::Wait(_)));
        assert_eq!(b.beside().len(), 1);
        // As after a crash: the file stays, the lock doesn't.
        let left = std::fs::read(dir.path().join(format!("{}.json", one.id))).unwrap();
        let id = one.id.clone();
        drop(a);
        drop(one);
        std::fs::write(dir.path().join(format!("{id}.json")), left).unwrap();
        std::fs::write(dir.path().join(format!("{id}.alive")), "").unwrap();
        assert!(matches!(b.ask(&machine(10)), Answer::Start { .. }));
        assert!(!dir.path().join(format!("{id}.json")).exists());
        assert!(!dir.path().join(format!("{id}.alive")).exists());
    }
}
