//! Lets checks run only while they fit this computer, and says what happened when they didn't.
//!
//! One [`Governor`] serves a preci process. It joins the line of all preci processes of this user
//! ([`crate::budget`]), knows what each check needed before ([`crate::history`]), gives its tools
//! a share of the cores ([`crate::tame`]) and runs a check that ran out of memory once more,
//! alone, with fewer workers where it had more than one.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use preci_core::config::CheckDef;
use preci_core::report::{Resource, ResourceUse, Shortage, size_of};

use crate::budget::{Answer, Budget, Claim, INSIDE, Need, Slot, Typed, Waiting, inside_another};
use crate::history::{self, Known};
use crate::machine::Machine;
use crate::tame::{self, Limits};

/// How long a check waits for the checks of other preci runs.
const WAIT_LIMIT: Duration = Duration::from_secs(10 * 60);
const ASK_AGAIN: Duration = Duration::from_millis(300);
/// The most that one pause between two questions adds to the wait. A longer one means that the
/// computer slept, and the others with it.
const LONGEST_PAUSE: Duration = Duration::from_secs(5);
/// At first, because checks that become ready together start one after the other.
const ASK_SOON: Duration = Duration::from_millis(30);

pub struct Governor {
    dir: Option<PathBuf>,
    budget: Arc<Budget>,
    /// The id that checks find in [`INSIDE`].
    inside: String,
    wait_limit: Duration,
    /// Taken instead of a look at this computer.
    machine: Option<Machine>,
    /// The cores that the checks may use of those that are there.
    most_cores: usize,
}

/// The run that asks, as other runs and people see it.
#[derive(Clone)]
pub struct Governed {
    pub governor: Arc<Governor>,
    /// The id of the run.
    pub run: String,
    /// For people: the repo or worktree.
    pub place: String,
    /// The same for every worktree of a repo.
    pub scope: String,
}

impl Governor {
    /// `dir`: the folder that every preci of this user shares. Without one, only the checks of
    /// this process are weighed against each other.
    pub fn new(dir: Option<PathBuf>) -> Arc<Governor> {
        Governor::on(None, dir)
    }

    /// Plan as if this computer had what `machine` says.
    #[doc(hidden)]
    pub fn on(machine: Option<Machine>, dir: Option<PathBuf>) -> Arc<Governor> {
        Governor::limited(machine, dir, None)
    }

    /// [`Governor::on`] with at most `most` of the cores for the checks, as the person chose.
    pub fn limited(
        machine: Option<Machine>,
        dir: Option<PathBuf>,
        most: Option<usize>,
    ) -> Arc<Governor> {
        // Our memory is part of what the outer check was given. If we waited in line for it to
        // end, neither would.
        let inside = dir.as_deref().is_some_and(inside_another);
        let budget = Budget::open(dir.as_deref().filter(|_| !inside));
        let outer = std::env::var(INSIDE).ok().filter(|_| inside);
        Arc::new(Governor {
            inside: outer.unwrap_or_else(|| budget.id.clone()),
            budget: Arc::new(budget),
            dir,
            wait_limit: wait_limit(),
            machine,
            most_cores: most.map_or(usize::MAX, |n| n.max(1)),
        })
    }

    pub fn is_inside_another(&self) -> bool {
        self.inside != self.budget.id
    }
}

fn wait_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("PRECI_TEST_WAIT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    WAIT_LIMIT
}

/// One check on its way through the line.
pub(crate) struct Turn {
    by: Governed,
    key: String,
    known: Option<Known>,
    own_limit: Option<u64>,
    /// What it needs, as far as the kind of tool says it.
    guess: Need,
    what: String,
    typed: Option<Typed>,
    slot: Option<Arc<Slot>>,
    /// Set for the second try.
    retry: Option<Retry>,
    /// What an outer preci gave this check. More would be more than it has.
    most: usize,
    waited: Duration,
}

struct Retry {
    workers: usize,
    js_heap_mb: Option<u64>,
}

/// What a check that may start now gets.
#[derive(Default)]
pub(crate) struct Share {
    pub workers: usize,
    /// All that the computer has.
    pub cores: usize,
    pub limits: Limits,
    pub inside: Option<String>,
}

impl Turn {
    /// Join the line now, so that the checks that become ready together know of each other.
    pub(crate) fn join(
        by: &Governed,
        name: &str,
        def: &CheckDef,
        root: &Path,
        typed: Option<Typed>,
        get: impl Fn(&str) -> Option<String>,
    ) -> Turn {
        let most = tame::outer_workers(def, &get).unwrap_or(usize::MAX);
        let key = history::key(&by.scope, name, def);
        let dir = by.governor.dir.as_deref();
        let known = dir.and_then(|d| history::recall(d, &key));
        let machine = by.governor.machine.or_else(Machine::read);
        let cores = machine.map_or_else(crate::machine::cores, |m| m.cores);
        let mut guess = history::guess(def);
        if tame::runs_cargo(def)
            && let Some(jobs) = tame::own_cargo_jobs(def, root, cores, tame::theirs(&get))
        {
            // It starts that many, whatever its share is, so a smaller share needs no less.
            guess = Need {
                base: guess.with(jobs),
                per_worker: 0,
            };
        }
        let mut turn = Turn {
            guess,
            by: by.clone(),
            key,
            known,
            own_limit: def.memory,
            what: format!("{name} of {}", by.place),
            typed,
            slot: None,
            retry: None,
            most,
            waited: Duration::ZERO,
        };
        turn.enter();
        turn
    }

    fn enter(&mut self) {
        let known = self.known.as_ref().filter(|k| k.peak > 0);
        let mut need = known.map_or(self.guess, |k| k.need(self.guess));
        if let Some(limit) = self.own_limit
            && need.with(crate::machine::cores()) > limit
        {
            need = Need {
                base: limit,
                per_worker: 0,
            };
        }
        let remembered = self.known.as_ref().and_then(|k| k.most_workers);
        let claim = Claim {
            n: 0,
            owner: String::new(),
            run: self.by.run.clone(),
            what: self.what.clone(),
            since: 0,
            running: false,
            need,
            measured: known.is_some(),
            most_workers: match &self.retry {
                Some(retry) => retry.workers,
                None => remembered.unwrap_or(usize::MAX),
            }
            .min(self.most),
            alone: self.retry.is_some(),
            limited: self.by.governor.most_cores != usize::MAX,
            workers: 0,
            planned: 0,
            used: 0,
            typed: self.typed.clone(),
            passed: 0,
            asked: 0,
        };
        self.slot = Some(Arc::new(self.by.governor.budget.join(claim)));
    }

    /// Wait until the check may start. `tell` hears each time its place in the line changes.
    pub(crate) async fn wait(
        &mut self,
        def: &CheckDef,
        root: &Path,
        get: impl Fn(&str) -> Option<String>,
        tell: impl Fn(String),
    ) -> Result<Share, Shortage> {
        let started = Instant::now();
        let slot = Arc::clone(
            self.slot
                .as_ref()
                .expect("a turn starts by joining the line"),
        );
        let mut told: Option<Waiting> = None;
        let mut behind_others = Duration::ZERO;
        let mut asked = Instant::now();
        let (machine, workers) = loop {
            let Some(machine) = self.by.governor.machine.or_else(Machine::read) else {
                // Nothing to plan with. Then only the cores are shared out.
                slot.insist(0);
                break (
                    None,
                    crate::machine::cores().min(self.by.governor.most_cores),
                );
            };
            // The checks share what the person gave them. The tools are told so below, against
            // what the computer really has.
            let shared = Machine {
                cores: machine.cores.min(self.by.governor.most_cores),
                ..machine
            };
            let answer = slot.ask(&shared);
            behind_others += counted(asked.elapsed());
            asked = Instant::now();
            let waiting = match answer {
                Answer::Start { workers, .. } => break (Some(machine), workers),
                Answer::Wait(waiting) => waiting,
                Answer::Busy => {
                    tokio::time::sleep(ASK_AGAIN).await;
                    continue;
                }
            };
            if told.as_ref() != Some(&waiting) {
                tell(line_of(&waiting));
                told = Some(waiting.clone());
            }
            // Cores come free when a check ends. Only one that may be a server can hold them for
            // ever, and then the check goes on as it would without memory.
            if waiting.for_others_only && (!waiting.cores || !waiting.unsure.is_empty()) {
                if behind_others >= self.by.governor.wait_limit {
                    let need = self.least_need();
                    if machine.room > need.saturating_add(machine.low()) {
                        slot.insist(need);
                        break (Some(machine), 1);
                    }
                    self.waited += started.elapsed();
                    return Err(Shortage {
                        of: Resource::Memory,
                        proven: true,
                        computer: !machine.own_limit,
                        why: format!(
                            "it waited {} for memory. It needs about {}, and this computer has {} left",
                            minutes(behind_others),
                            size_of(need),
                            size_of(machine.available)
                        ),
                        running: waiting.for_,
                    });
                }
            } else {
                behind_others = Duration::ZERO;
            }
            let pause = if started.elapsed() < Duration::from_secs(1) {
                ASK_SOON
            } else {
                ASK_AGAIN
            };
            tokio::time::sleep(pause).await;
        };
        self.waited += started.elapsed();
        // Also where nothing is planned, and all cores are the answer.
        let workers = workers.min(self.most).min(self.by.governor.most_cores);
        let cores = machine.map_or_else(crate::machine::cores, |m| m.cores);
        let heap = match &self.retry {
            Some(retry) => retry.js_heap_mb,
            None => self.known.as_ref().and_then(|k| k.js_heap_mb),
        };
        Ok(Share {
            workers,
            cores,
            limits: tame::limits(def, root, workers, cores, heap, get),
            inside: Some(self.by.governor.inside.clone()),
        })
    }

    fn least_need(&self) -> u64 {
        let known = self.known.as_ref().filter(|k| k.peak > 0);
        let need = known.map_or(self.guess, |k| k.need(self.guess));
        need.with(1).min(self.own_limit.unwrap_or(u64::MAX))
    }

    pub(crate) fn slot(&self) -> Option<Arc<Slot>> {
        self.slot.clone()
    }

    pub(crate) fn usual_peak(&self) -> Option<u64> {
        self.known.as_ref().and_then(Known::usual_peak)
    }

    pub(crate) fn beside(&self) -> Vec<String> {
        self.slot.as_ref().map(|s| s.beside()).unwrap_or_default()
    }

    /// Give the memory back.
    pub(crate) fn leave(&mut self) {
        self.slot = None;
    }

    /// Queue again after `shortage`, once: alone, and with a quarter of the workers.
    pub(crate) fn again(&mut self, workers: usize, js_heap: bool) -> bool {
        if self.retry.is_some() {
            return false;
        }
        self.leave();
        let machine = js_heap.then(|| self.by.governor.machine.or_else(Machine::read));
        let js_heap_mb = machine.flatten().map(|m| heap_mb(m.available, m.total));
        self.retry = Some(Retry {
            workers: (workers / 4).max(1),
            js_heap_mb,
        });
        self.enter();
        true
    }

    /// After a shortage without a second try: the next run starts with a quarter of the workers.
    pub(crate) fn fewer_next(&self, peak: u64, workers: usize) {
        if let Some(dir) = self.by.governor.dir.as_deref() {
            history::remember(dir, &self.key, |known| {
                known.measured(peak, workers, self.guess);
                known.most_workers = Some((workers / 4).max(1));
                known.limited_at = crate::budget::now_ms();
            });
        }
    }

    /// Keep what this run showed for the next one.
    pub(crate) fn learn(&self, passed: bool, peak: u64, ms: u64, workers: usize) {
        // What worked is what the check had, which can be fewer than it asked for.
        let Some(dir) = self.by.governor.dir.as_deref() else {
            return;
        };
        let retry = self.retry.as_ref().filter(|_| passed);
        // 0: it was over before anyone looked. How it got through still counts.
        if peak == 0 && retry.is_none() {
            return;
        }
        if !passed && self.known.as_ref().is_some_and(|known| peak < known.peak) {
            // A check that fails early needs less than one that doesn't.
            return;
        }
        history::remember(dir, &self.key, |known| {
            if peak > 0 {
                known.measured(peak, workers, self.guess);
            }
            if passed {
                known.ms = ms;
            }
            if let Some(retry) = retry {
                known.most_workers = Some(retry.workers.min(workers));
                known.js_heap_mb = retry.js_heap_mb;
                known.limited_at = crate::budget::now_ms();
            }
        });
    }

    pub(crate) fn report(&self, peak: u64, limits: &Limits) -> ResourceUse {
        ResourceUse {
            peak_bytes: peak,
            // Asking takes a moment, too.
            waited_ms: match u64::try_from(self.waited.as_millis()).unwrap_or(u64::MAX) {
                ms if ms < 200 => 0,
                ms => ms,
            },
            limits: limits.shown(),
            retried: self.retry.is_some(),
            shortage: None,
            hint: None,
        }
    }
}

/// The heap for one Node.js process after it ran out of its own. Node takes up to 4 GB by itself,
/// depending on its version and the computer, and less in a container.
fn heap_mb(available: u64, total: u64) -> u64 {
    let mb = |bytes: u64| bytes >> 20;
    let heap = mb(available / 4 * 3).min(mb(total / 2));
    heap.clamp(2048, 8192).min(mb(total / 4 * 3))
}

fn minutes(d: Duration) -> String {
    match d.as_secs() {
        s if s < 90 => format!("{s} seconds"),
        s => format!("{} minutes", s / 60),
    }
}

fn line_of(w: &Waiting) -> String {
    let shown = w.for_.iter().take(3).map(|n| format!("`{n}`"));
    let more = match w.for_.len() {
        0..=3 => String::new(),
        n => format!(" and {} more", n - 3),
    };
    let server = match w.unsure.first() {
        Some(name) => {
            format!(
                ". If that is a server (`{name}`), it never makes room: stop it and start it without preci"
            )
        }
        None => String::new(),
    };
    let what = match w.cores {
        true => "a free core",
        false => "memory",
    };
    format!(
        "waiting for {what}, number {} in line, after {}{more}{server}",
        w.place,
        shown.collect::<Vec<_>>().join(", ")
    )
}

/// How much of the time between two questions counts as waiting.
fn counted(since_last: Duration) -> Duration {
    since_last.min(LONGEST_PAUSE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_limit_on_cores_gives_each_tool_fewer_workers() {
        let gib = 1u64 << 30;
        let machine = Machine {
            total: 64 * gib,
            available: 32 * gib,
            room: 32 * gib,
            cores: 22,
            own_limit: false,
        };
        let def = preci_core::config::parse_config("version: 1\nchecks:\n  x:\n    run: [x]\n")
            .unwrap()
            .checks["x"]
            .clone();
        let dir = tempfile::tempdir().unwrap();
        for (most, workers, set) in [
            (None, 22, false),
            (Some(11), 11, true),
            (Some(99), 22, false),
        ] {
            let by = Governed {
                governor: Governor::limited(Some(machine), None, most),
                run: "r_1".into(),
                place: "here".into(),
                scope: "repo".into(),
            };
            let mut turn = Turn::join(&by, "t", &def, dir.path(), None, |_| None);
            let share = turn
                .wait(&def, dir.path(), |_| None, |_| {})
                .await
                .ok()
                .unwrap();
            assert_eq!(share.workers, workers, "{most:?}");
            let jobs = share.limits.env.get("CARGO_BUILD_JOBS").cloned();
            assert_eq!(jobs, set.then(|| "11".to_string()), "{most:?}");
        }
    }

    /// A wait for a core doesn't end like one for memory: only a command that may be a server
    /// could hold its cores for ever.
    #[tokio::test]
    async fn a_wait_for_a_core_ends_by_time_only_behind_what_may_be_a_server() {
        let gib = 1u64 << 30;
        let machine = Machine {
            total: 64 * gib,
            available: 32 * gib,
            room: 32 * gib,
            cores: 22,
            own_limit: false,
        };
        let def = preci_core::config::parse_config("version: 1\nchecks:\n  x:\n    run: [x]\n")
            .unwrap()
            .checks["x"]
            .clone();
        for server_like in [false, true] {
            let folder = tempfile::tempdir().unwrap();
            let turn = |run: &str, typed: Option<Typed>| {
                let mut governor =
                    Governor::limited(Some(machine), Some(folder.path().to_path_buf()), Some(4));
                Arc::get_mut(&mut governor).unwrap().wait_limit = Duration::from_millis(200);
                let by = Governed {
                    governor,
                    run: run.into(),
                    place: run.into(),
                    scope: run.into(),
                };
                Turn::join(&by, "t", &def, folder.path(), typed, |_| None)
            };
            let typed = server_like.then(|| Typed {
                ends: crate::budget::Ends::Unsure,
                ..Typed::default()
            });
            // What may be a server takes the whole limit, and counts with half of it. Two plain
            // checks hold two cores each.
            let mut running = vec![turn("r_1", typed)];
            if !server_like {
                running.push(turn("r_2", None));
            }
            for t in &mut running {
                assert!(t.wait(&def, folder.path(), |_| None, |_| {}).await.is_ok());
            }
            if server_like {
                // Half is left, so one more starts at once.
                let mut next = turn("r_2", None);
                let share = next.wait(&def, folder.path(), |_| None, |_| {}).await;
                assert_eq!(share.ok().unwrap().workers, 2);
                running.push(next);
            }
            let mut last = turn("r_3", None);
            let wait = last.wait(&def, folder.path(), |_| None, |_| {});
            let got = tokio::time::timeout(Duration::from_secs(3), wait).await;
            match server_like {
                false => assert!(got.is_err(), "the cores come free when a check ends"),
                true => assert_eq!(got.expect("it goes on").ok().unwrap().workers, 1),
            }
        }
    }

    /// Two that start together under one limit get a part of it each.
    #[tokio::test]
    async fn checks_that_start_together_divide_the_limit_on_cores() {
        let gib = 1u64 << 30;
        let machine = Machine {
            total: 64 * gib,
            available: 32 * gib,
            room: 32 * gib,
            cores: 22,
            own_limit: false,
        };
        let def = preci_core::config::parse_config("version: 1\nchecks:\n  x:\n    run: [x]\n")
            .unwrap()
            .checks["x"]
            .clone();
        let folder = tempfile::tempdir().unwrap();
        let by = Governed {
            governor: Governor::limited(Some(machine), Some(folder.path().to_path_buf()), Some(4)),
            run: "r_1".into(),
            place: "here".into(),
            scope: "repo".into(),
        };
        let mut both = ["a", "b"].map(|n| Turn::join(&by, n, &def, folder.path(), None, |_| None));
        for turn in &mut both {
            let share = turn.wait(&def, folder.path(), |_| None, |_| {});
            let share = tokio::time::timeout(Duration::from_secs(5), share).await;
            assert_eq!(share.expect("both fit").ok().unwrap().workers, 2);
        }
    }

    /// Two preci processes with one folder, as for two repos.
    #[tokio::test]
    async fn the_workers_of_two_processes_stay_within_the_limit_on_cores() {
        let gib = 1u64 << 30;
        let machine = Machine {
            total: 64 * gib,
            available: 32 * gib,
            room: 32 * gib,
            cores: 22,
            own_limit: false,
        };
        let def = preci_core::config::parse_config("version: 1\nchecks:\n  x:\n    run: [x]\n")
            .unwrap()
            .checks["x"]
            .clone();
        let folder = tempfile::tempdir().unwrap();
        let turn = |run: &str| {
            let by = Governed {
                governor: Governor::limited(
                    Some(machine),
                    Some(folder.path().to_path_buf()),
                    Some(2),
                ),
                run: run.into(),
                place: run.into(),
                scope: run.into(),
            };
            Turn::join(&by, "t", &def, folder.path(), None, |_| None)
        };
        let mut first = turn("r_1");
        let share = first.wait(&def, folder.path(), |_| None, |_| {}).await;
        assert_eq!(share.ok().unwrap().workers, 2);
        let mut second = turn("r_2");
        let told = std::sync::Mutex::new(String::new());
        let tell = |line: String| *told.lock().unwrap() = line;
        let early = second.wait(&def, folder.path(), |_| None, tell);
        let early = tokio::time::timeout(Duration::from_millis(1500), early).await;
        assert!(early.is_err(), "it must wait while no core is free");
        let said = told.lock().unwrap().clone();
        assert!(said.starts_with("waiting for a free core"), "{said}");
        first.leave();
        let share = second.wait(&def, folder.path(), |_| None, |_| {}).await;
        assert_eq!(share.ok().unwrap().workers, 2);
    }

    /// A check can be over before anyone looked at its memory.
    #[test]
    fn a_second_try_too_short_to_measure_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let by = Governed {
            governor: Governor::new(Some(dir.path().to_path_buf())),
            run: "r_1".into(),
            place: "here".into(),
            scope: "repo".into(),
        };
        let def = CheckDef {
            run: vec!["x".into()],
            shell: false,
            cwd: None,
            env: std::collections::BTreeMap::new(),
            timeout: None,
            depends_on: vec![],
            paths: vec![],
            report: None,
            parser: None,
            rerun_failed: 0,
            required: true,
            r#where: preci_core::config::Where::Local,
            os: vec![],
            kind: preci_core::config::CheckKind::Other,
            replaces: vec![],
            eval: None,
            host: None,
            when: None,
            memory: None,
            fix: None,
        };
        let mut turn = Turn::join(&by, "t", &def, dir.path(), None, |_| None);
        // Without a second try there is nothing to keep.
        turn.learn(true, 0, 50, 4);
        assert_eq!(history::recall(dir.path(), &turn.key), None);
        assert!(turn.again(4, false));
        turn.learn(false, 0, 50, 1);
        assert_eq!(history::recall(dir.path(), &turn.key), None);
        turn.learn(true, 0, 50, 1);
        let known = history::recall(dir.path(), &turn.key).unwrap();
        assert_eq!((known.most_workers, known.peak), (Some(1), 0));
    }

    #[test]
    fn a_larger_heap_for_node_stays_inside_the_computer() {
        const GIB: u64 = 1 << 30;
        assert_eq!(heap_mb(GIB / 2, GIB), 768);
        assert_eq!(heap_mb(GIB, 2 * GIB), 1536);
        assert_eq!(heap_mb(3 * GIB, 4 * GIB), 2048);
        assert_eq!(heap_mb(12 * GIB, 16 * GIB), 8192);
        assert_eq!(heap_mb(6 * GIB, 16 * GIB), 4608);
    }

    #[test]
    fn a_night_asleep_is_no_long_wait() {
        assert_eq!(counted(ASK_AGAIN), ASK_AGAIN);
        assert!(counted(Duration::from_secs(8 * 60 * 60)) < WAIT_LIMIT / 10);
    }

    /// The cargo jobs that an outer preci set are not the person's choice: fewer of them need less.
    #[test]
    fn an_outer_preci_s_cargo_jobs_do_not_fix_the_need() {
        let dir = tempfile::tempdir().unwrap();
        let by = Governed {
            governor: Governor::new(Some(dir.path().to_path_buf())),
            run: "r_1".into(),
            place: "here".into(),
            scope: "repo".into(),
        };
        let def =
            preci_core::config::parse_config("version: 1\nchecks:\n  x:\n    run: [cargo, test]\n")
                .unwrap()
                .checks["x"]
                .clone();
        let get = |name: &str| match name {
            "CARGO_BUILD_JOBS" => Some("1".to_string()),
            "PRECI_SET" => Some("CARGO_BUILD_JOBS=1".to_string()),
            _ => None,
        };
        let turn = Turn::join(&by, "t", &def, dir.path(), None, get);
        assert!(turn.guess.per_worker > 0, "{}", turn.guess.per_worker);
    }

    /// 2 GB and 2 cores: the guess for cargo says that two workers don't fit. It gets two all the
    /// same. When that ends for lack of memory, the second try has one, and what it showed decides
    /// from then on.
    #[tokio::test]
    async fn a_guess_keeps_two_workers_until_a_run_shows_better() {
        let dir = tempfile::tempdir().unwrap();
        let mb = 1 << 20;
        let machine = Machine {
            total: 2048 * mb,
            available: 2048 * mb,
            room: 2048 * mb,
            cores: 2,
            own_limit: false,
        };
        let by = Governed {
            governor: Governor::on(Some(machine), Some(dir.path().to_path_buf())),
            run: "r_1".into(),
            place: "here".into(),
            scope: "repo".into(),
        };
        let def =
            preci_core::config::parse_config("version: 1\nchecks:\n  x:\n    run: [cargo, test]\n")
                .unwrap()
                .checks["x"]
                .clone();
        let get = |_: &str| None;
        let mut first = Turn::join(&by, "t", &def, dir.path(), None, get);
        let share = first
            .wait(&def, dir.path(), get, |_| {})
            .await
            .ok()
            .unwrap();
        assert_eq!(share.workers, 2);
        // It ran out of memory: again, alone.
        assert!(first.again(share.workers, false));
        let then = first
            .wait(&def, dir.path(), get, |_| {})
            .await
            .ok()
            .unwrap();
        assert_eq!(then.workers, 1);
        first.learn(true, 900 * mb, 1, then.workers);
        first.leave();
        let mut next = Turn::join(&by, "t", &def, dir.path(), None, get);
        let share = next.wait(&def, dir.path(), get, |_| {}).await.ok().unwrap();
        assert_eq!(share.workers, 1, "history decides");
    }

    /// Inside a check of another preci, which said that it gave this one `outer` workers.
    #[tokio::test]
    async fn the_second_try_has_a_quarter_of_what_the_check_really_had() {
        for (outer, second) in [(12, 3), (5, 1), (2, 1), (1, 1)] {
            let dir = tempfile::tempdir().unwrap();
            let gib = 1 << 30;
            let machine = Machine {
                total: 64 * gib,
                available: 32 * gib,
                room: 32 * gib,
                cores: 22,
                own_limit: false,
            };
            let by = Governed {
                governor: Governor::on(Some(machine), Some(dir.path().to_path_buf())),
                run: "r_1".into(),
                place: "here".into(),
                scope: "repo".into(),
            };
            let def = preci_core::config::parse_config("version: 1\nchecks:\n  x:\n    run: [x]\n")
                .unwrap()
                .checks["x"]
                .clone();
            let get = |name: &str| match name {
                "GOMAXPROCS" => Some(outer.to_string()),
                "PRECI_SET" => Some(format!("GOMAXPROCS={outer}")),
                _ => None,
            };
            let mut turn = Turn::join(&by, "t", &def, dir.path(), None, get);
            let first = turn.wait(&def, dir.path(), get, |_| {}).await.ok().unwrap();
            assert_eq!(first.workers, outer, "it had what the outer preci gave");
            assert_eq!(first.limits.env.get("GOMAXPROCS"), None, "never raised");

            assert!(turn.again(first.workers, false));
            let then = turn.wait(&def, dir.path(), get, |_| {}).await.ok().unwrap();
            assert_eq!(then.workers, second);
            let lowered = (second < outer).then(|| second.to_string());
            assert_eq!(
                then.limits.env.get("GOMAXPROCS"),
                lowered.as_ref(),
                "{outer}"
            );

            turn.learn(true, 0, 1, then.workers);
            let known = history::recall(dir.path(), &turn.key).unwrap();
            assert_eq!(known.most_workers, Some(second));
        }
    }
}
