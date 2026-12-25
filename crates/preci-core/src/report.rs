//! The result of a run: per-check outcomes, failures, guard flags and the exit code.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::{CheckKind, GuardMode, Mode, OnInconclusive, OnNoResources};

/// `"r_"` followed by 8 lowercase hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Passed,
    Failed,
    TimedOut,
    Cached,
    Skipped(SkipReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    PathsUnaffected,
    RemoteOnly,
    OsMismatch,
    DependencyFailed,
    /// The check's `when` is false for this change.
    Condition,
    /// Its command, or that of a check it needs, is new on the default branch and waits for a
    /// person's approval. It never counts as passed. [`CheckResult::not_started`] names the command.
    NotApproved,
}

/// How a failure relates to the base branch and to history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Novelty {
    New,
    BaseFailing,
    Flaky,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub check: String,
    pub kind: CheckKind,
    pub test_id: Option<String>,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub message: String,
    pub detail: Option<String>,
    /// First and last line (1-based, inclusive) of this failure in the check's log.
    pub log_lines: Option<(u64, u64)>,
    pub novelty: Novelty,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardRule {
    TestCountDrop,
    SkipMarkerAdded,
    TestFileDeleted,
    AssertionsReduced,
    ProtectedFileEdited,
    SuppressionAdded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardFlag {
    pub rule: GuardRule,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub message: String,
}

/// Whether the config that ran matches the base-branch config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compliance {
    Compliant,
    Stale,
    Modified,
    Unknown,
}

/// Why a check never got to run: preci could not start it, so it says nothing about the code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotStarted {
    /// The program that was to be started.
    pub program: String,
    /// What is wrong, such as "`vitest` is not installed, or not on your PATH".
    pub reason: String,
    /// What to do about it, as an instruction without a full stop.
    pub fix: String,
    /// It waits for a person, and it is proven that neither its name nor its command was ever
    /// approved here. Only such a check doesn't hold a push.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub new_check: bool,
}

/// Around the name of the source in [`NotStarted::waiting`].
const WAITS: (&str, &str) = (
    "a person has not approved its command from ",
    " on this computer yet",
);

impl NotStarted {
    /// The reason of a check whose command waits for a person. `from`: where the command comes from.
    pub fn waiting(from: &str) -> String {
        format!("{}{from}{}", WAITS.0, WAITS.1)
    }

    /// Where the command comes from, when it waits for a person.
    pub fn waits_from(&self) -> Option<&str> {
        self.reason.strip_prefix(WAITS.0)?.strip_suffix(WAITS.1)
    }

    pub fn not_installed(program: &str) -> NotStarted {
        NotStarted {
            program: program.to_string(),
            reason: format!("`{program}` is not installed, or not on your PATH"),
            fix: "Install it, or install the project's dependencies if it is one of them".into(),
            new_check: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub status: CheckStatus,
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
    pub log_path: PathBuf,
    pub failures: Vec<Failure>,
    pub tests_run: Option<u32>,
    /// Set when the check could not start, or a program it calls is missing. Its status is then
    /// `Failed`: a check that did not run has not passed. With `failures` it did run, and tripped
    /// over the missing program as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_started: Option<NotStarted>,
    /// What a `kind: eval` check measured. When its verdict fails, `status` is `Failed` as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval: Option<EvalResult>,
    /// Failed tests that the org's quarantine file excuses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quarantined: Vec<String>,
    /// The last day of each entry in `quarantined`, as `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub quarantine_ends: BTreeMap<String, String>,
    /// The build host that ran the check. `None` means this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_on: Option<String>,
    /// The check failed, `preci fix` has a command for it, and that part is on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fixable: bool,
    /// What the check used of this computer, and what it lacked. `None` when nothing was measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceUse>,
    /// What the base says about a failed check. `None` when the check found something new, when the
    /// base wasn't asked, and for all other checks. It never changes `status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_base: Option<OnBase>,
    /// The rules of an org or a central repo require the check. A push needs its result then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub central: bool,
}

/// Whether a failed check fails in the same way on the base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnBase {
    /// All that it found is there too, so none of it is from this change. It doesn't hold a push.
    Same,
    /// preci can't tell, for this reason. The failure counts like a new one.
    Unclear { why: String },
    /// The rules of an org or a central repo require the check, so it counts whatever the base does.
    Required,
}

/// What a check used of the computer it ran on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceUse {
    /// The most memory that the check and everything it started used at one time.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub peak_bytes: u64,
    /// How long it waited for its turn on this computer.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub waited_ms: u64,
    /// The variables and flags with which preci limited its tools, such as `CARGO_BUILD_JOBS=4`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<String>,
    /// The first try seemed to lack memory, so the check ran again, alone.
    /// This is the result of the second try.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub retried: bool,
    /// Set when the check has no result because something ran out. Its status is `Failed` then: a
    /// check without a result has not passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shortage: Option<Shortage>,
    /// The output of a failed check looks as if something ran out, but preci did not measure that.
    /// One sentence without a full stop. It stays a failure like any other.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    Memory,
    Disk,
    /// The push waits only so long, and the check wasn't finished by then.
    Time,
}

/// Why a check has no result: the memory, the disk space or the time ran out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortage {
    pub of: Resource,
    /// `false`: something killed the check, and that it was for memory is a guess.
    pub proven: bool,
    /// preci measured that the computer itself had too little left. Only this lets a push go ahead
    /// unchecked. A limit that someone set, or a tool's own limit, doesn't count.
    pub computer: bool,
    /// What happened, in one sentence without a full stop.
    pub why: String,
    /// The programs that used most memory at that time, such as `node 3.1 GB`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub running: Vec<String>,
}

impl Shortage {
    /// `not enough memory`, as every view calls it.
    pub fn title(&self) -> &'static str {
        match (self.of, self.proven) {
            (Resource::Disk, _) => "not enough disk space",
            (Resource::Memory, true) => "not enough memory",
            (Resource::Memory, false) => "was killed, perhaps for memory",
            (Resource::Time, _) => "not finished in time",
        }
    }
}

/// `4.2 GB` or `310 MB`.
pub fn size_of(bytes: u64) -> String {
    let mb = bytes as f64 / (1u64 << 20) as f64;
    if mb >= 1000.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{mb:.0} MB")
    }
}

/// What changed in the working tree between the start and the end of a run, by content.
///
/// A push sends commits, so only `HEAD` and the files in it can make a result untrue. Other files
/// are listed too: many checks write reports that nobody ignores.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputChanges {
    /// The commit `HEAD` moved to. Files are not compared in that case.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Files of the commit that were edited, deleted or restored.
    pub tracked: Vec<String>,
    /// Files of the commit that changed now and also the last time the same checks ran, so a check
    /// is taken to write them itself. They do not invalidate the run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rewritten: Vec<String>,
    /// Those of `tracked` and `rewritten` that only became executable: their content is still the
    /// one of the commit. `npm ci` does that to the programs of a package that is a folder of the
    /// repo.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub executable: Vec<String>,
    /// Files that are not in the commit and appeared, changed or went away.
    pub untracked: Vec<String>,
}

impl InputChanges {
    pub fn is_empty(&self) -> bool {
        !self.invalidates() && self.rewritten.is_empty() && self.untracked.is_empty()
    }

    /// True when the run cannot vouch for the code: what it started with is not what is there now.
    pub fn invalidates(&self) -> bool {
        self.head.is_some() || !self.tracked.is_empty()
    }

    /// Add what a second look found.
    pub fn merge(&mut self, other: InputChanges) {
        self.head = other.head.or(self.head.take());
        for (mine, theirs) in [
            (&mut self.tracked, other.tracked),
            (&mut self.rewritten, other.rewritten),
            (&mut self.executable, other.executable),
            (&mut self.untracked, other.untracked),
        ] {
            mine.extend(theirs);
            mine.sort();
            mine.dedup();
        }
    }

    /// Every file of the commit that changed.
    pub fn of_commit(&self) -> impl Iterator<Item = &String> {
        self.tracked.iter().chain(&self.rewritten)
    }

    /// Take the changed files for the checks' own output when all of them are `known`, the ones
    /// that changed during the last run of the same checks. One other file makes them all count.
    pub fn settle(&mut self, known: &BTreeSet<String>) {
        self.tracked.append(&mut self.rewritten);
        self.tracked.sort();
        self.tracked.dedup();
        if self.head.is_none() && self.tracked.iter().all(|f| known.contains(f)) {
            self.rewritten = std::mem::take(&mut self.tracked);
        }
    }

    /// Whether all of `files`, and at least one, only became executable.
    pub fn only_executable(&self, files: &[String]) -> bool {
        !files.is_empty() && files.iter().all(|f| self.executable.contains(f))
    }

    /// `HEAD moved to 1a2b3c4`, `a.rs, b.rs and 2 more changed` or `a.js became executable`.
    /// `None` when the run is valid.
    pub fn summary(&self) -> Option<String> {
        if let Some(head) = &self.head {
            return Some(format!("HEAD moved to {}", &head[..head.len().min(7)]));
        }
        let how = match self.only_executable(&self.tracked) {
            true => "became executable",
            false => "changed",
        };
        (!self.tracked.is_empty()).then(|| format!("{} {how}", name_some(&self.tracked)))
    }
}

/// What to do about a check that writes a file of the commit with new bytes each time.
pub const STOP_REWRITING: &str = "To stop that for good, have the check write the file only when its content changes, or take it out of git (`git rm --cached <file>`, then add it to .gitignore).";

/// The first three of `files`, and how many more there are.
pub fn name_some(files: &[String]) -> String {
    let named = files[..files.len().min(3)].join(", ");
    match files.len().saturating_sub(3) {
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

impl CheckResult {
    /// True when the check says nothing about the code, because it could not start.
    pub fn could_not_start(&self) -> bool {
        self.not_started.is_some() && self.failures.is_empty()
    }

    /// Whether the time of a push was over before the check was done.
    pub fn unfinished(&self) -> bool {
        self.not_checked().is_some_and(|s| s.of == Resource::Time)
    }

    /// Why the check has no result, when the memory, the disk or the time ran out. `None` when it found real
    /// problems before that: they count.
    pub fn not_checked(&self) -> Option<&Shortage> {
        let shortage = self.resources.as_ref()?.shortage.as_ref()?;
        (self.status == CheckStatus::Failed && self.failures.is_empty()).then_some(shortage)
    }
}

/// A check that is turned off, so it says nothing about the code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffCheck {
    pub name: String,
    /// The file that turned it off, and where that file is.
    pub by: String,
    pub reason: String,
    /// Checks under other names that ran the same command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub again: Vec<String>,
}

/// How the checks of a run were chosen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Chosen {
    /// Those that the changed files need, by their `paths`.
    #[default]
    Changed,
    /// All of them, whatever changed: `preci run --all`, or a run on a clean copy of a commit.
    All,
    /// Those that someone named, for example with `--only`.
    Named,
}

impl Chosen {
    fn is_changed(&self) -> bool {
        *self == Chosen::Changed
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReport {
    pub id: RunId,
    pub commit: String,
    pub base: Option<String>,
    /// A remote had the base when the run started. Without that, a check that was skipped because
    /// the change since the base doesn't need it may never have looked at the base either.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub base_pushed: bool,
    /// RFC 3339 timestamp.
    pub started_at: String,
    pub duration_ms: u64,
    pub checks: Vec<CheckResult>,
    pub guard: Vec<GuardFlag>,
    /// Guard flags a person approved with `preci approve` for exactly this run's inputs. Kept
    /// for the audit trail; they do not count towards the exit code.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved: Vec<GuardFlag>,
    /// What changed while the checks ran.
    #[serde(default, skip_serializing_if = "InputChanges::is_empty")]
    pub changed_during_run: InputChanges,
    /// What the flags in `guard` did to this run. Reports saved before this field existed count
    /// as `block`, the setting they were most likely made with.
    #[serde(default = "guard_blocks")]
    pub guard_mode: GuardMode,
    /// The config's `mode`. `None` in reports saved before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    pub compliance: Compliance,
    pub config_hash: String,
    /// What a push does when the computer lacked the memory or disk space for a check.
    #[serde(default, skip_serializing_if = "OnNoResources::is_push")]
    pub on_no_resources: OnNoResources,
    /// The checks that did not run because they are turned off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub off: Vec<OffCheck>,
    /// That the shared checks did not run, and why. `None` when they did, or when there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_missing: Option<String>,
    /// Which version of the checks a push was checked with, and when its own change to them counts.
    /// `None` when it changes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_change: Option<String>,
    /// What else the reader has to know to understand the result, one short line each: a setting
    /// of `.preci.yml` that changes nothing, or shared checks that are an old copy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks_notes: Vec<String>,
    /// Tells apart the worktrees of a repo, by a hash of the folder. `None` when the checks ran on
    /// a clean copy of a commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Someone chose some of the checks, for example with `--only`, so this says nothing about the
    /// others.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    /// Not written when it is the usual way, so that an old report reads and writes back as it was.
    #[serde(default, skip_serializing_if = "Chosen::is_changed")]
    pub checks_chosen: Chosen,
    /// What the run checked, as [`crate::git::Repo::files_id`] gives it: the tree id that the files
    /// had when the run started. `None` in reports saved before this field existed, and when git
    /// could not tell. Nothing takes such a run for one of a commit or of the files as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// The same at the end of the run, when the checks wrote files that git doesn't ignore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_after: Option<String>,
}

/// `1 check`, `2 checks`: a count with its noun in the right form.
pub fn count_of(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

fn is_zero(n: &u8) -> bool {
    *n == 0
}

fn guard_blocks() -> GuardMode {
    GuardMode::Block
}

impl RunReport {
    /// Whether the run checked the files with this id: see [`crate::git::Repo::files_id`]. What the
    /// checks wrote themselves makes no difference.
    pub fn is_about(&self, files: &str) -> bool {
        [&self.tree, &self.tree_after]
            .into_iter()
            .any(|id| id.as_deref() == Some(files))
    }

    /// True when no check ran and none was served from the cache: the run found out nothing.
    pub fn nothing_ran(&self) -> bool {
        self.checks
            .iter()
            .all(|c| matches!(c.status, CheckStatus::Skipped(_)))
    }

    /// How many checks did not run because no changed file matches their `paths`.
    pub fn left_out_by_paths(&self) -> usize {
        let left = CheckStatus::Skipped(SkipReason::PathsUnaffected);
        self.checks.iter().filter(|c| c.status == left).count()
    }

    fn nothing_ran_summary(&self) -> String {
        let untouched = !self.checks.is_empty() && self.left_out_by_paths() == self.checks.len();
        match self.checks.len() {
            0 => "no checks ran".to_string(),
            n if untouched => format!(
                "nothing needed to run, no changed file matches the `paths` of {}",
                count_of(n, "check")
            ),
            n => format!("no checks ran, {n} skipped"),
        }
    }

    /// `3 checks passed`, `2 checks passed, 1 skipped`, `1 of 3 checks failed`, `1 of 3 checks
    /// could not start` or `nothing needed to run, ...`: the same words everywhere a run is
    /// shown. A check that was skipped or is off is never counted as passed.
    pub fn checks_summary(&self) -> String {
        let mut text = self.ran_summary();
        if !self.off.is_empty() {
            text.push_str(&format!(", {} off", self.off.len()));
        }
        if self.shared_missing.is_some() {
            text.push_str(", shared checks not run");
        }
        text
    }

    fn ran_summary(&self) -> String {
        if self.nothing_ran() {
            return self.nothing_ran_summary();
        }
        let skipped = self
            .checks
            .iter()
            .filter(|c| matches!(c.status, CheckStatus::Skipped(_)))
            .count();
        let waiting = self.waiting().count();
        let mut suffix = match skipped - waiting {
            0 => String::new(),
            n => format!(", {n} skipped"),
        };
        if waiting > 0 {
            suffix.push_str(&format!(", {waiting} not approved yet"));
        }
        let total = count_of(self.checks.len(), "check");
        let (unchecked, rest): (Vec<_>, Vec<_>) = self
            .checks
            .iter()
            .filter(|c| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut))
            .partition(|c| c.not_checked().is_some());
        let (not_started, failed): (Vec<_>, Vec<_>) =
            rest.into_iter().partition(|c| c.could_not_start());
        let bad: Vec<String> = [
            (failed.len(), "failed"),
            (not_started.len(), "could not start"),
            (unchecked.len(), "not checked"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .enumerate()
        .map(|(i, (n, what))| match i {
            0 => format!("{n} of {total} {what}"),
            _ => format!("{n} {what}"),
        })
        .collect();
        let outcome = if bad.is_empty() {
            format!("{} passed", count_of(self.checks.len() - skipped, "check"))
        } else {
            bad.join(", ")
        };
        format!("{outcome}{suffix}")
    }

    /// True when guard flags hold the push. Under `mode: async` the push has already gone ahead,
    /// so they only fail the run.
    pub fn guard_holds_push(&self) -> bool {
        self.guard_blocked() && self.mode != Some(Mode::Async)
    }

    /// True when guard flags fail the run (exit code 2) and a person can approve them: there are
    /// some and the config lets them block. See [`RunReport::guard_holds_push`] for the push.
    pub fn guard_blocked(&self) -> bool {
        self.guard_mode == GuardMode::Block && !self.guard.is_empty()
    }

    /// True when the only thing wrong is that this computer lacked the memory, disk space or time
    /// for a check: nothing failed, the guard holds nothing, and the code did not change. Checks that
    /// depend on such a check did not run either.
    pub fn only_short(&self) -> bool {
        let bad =
            |c: &&CheckResult| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut);
        let mut bad = self.checks.iter().filter(bad).peekable();
        bad.peek().is_some()
            && bad.all(|c| c.not_checked().is_some_and(|s| s.computer))
            && !self.guard_blocked()
            && !self.changed_during_run.invalidates()
    }

    /// True when a push goes ahead although not everything was checked. The run is no pass. Never
    /// while a check that central rules require has no result.
    ///
    /// `on_no_resources` is about memory and disk space.
    ///
    /// So does one that only fails like the base: see [`OnBase::Same`].
    pub fn lets_push_through(&self) -> bool {
        let goes = |c: &CheckResult| match (&c.on_base, c.not_checked()) {
            (Some(OnBase::Same), _) => c.status == CheckStatus::Failed,
            (_, Some(short)) => {
                short.computer && (self.on_no_resources.is_push() || c.unfinished())
            }
            _ => false,
        };
        let bad =
            |c: &&CheckResult| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut);
        let mut bad = self.checks.iter().filter(bad).peekable();
        // In the other modes nothing holds a push, so this doesn't either.
        let holds = matches!(self.mode, None | Some(Mode::Block));
        let old = self.checks.iter().any(|c| c.on_base == Some(OnBase::Same));
        let not_run = CheckStatus::Skipped(SkipReason::DependencyFailed);
        // "Nothing new" can't be said while something didn't run.
        if old && self.checks.iter().any(|c| c.status == not_run) {
            return false;
        }
        (bad.peek().is_some() || self.waiting().next().is_some())
            && self.held_by_waiting().is_empty()
            && bad.all(goes)
            && (self.missing_central().next().is_none() || !holds)
            && !self.guard_blocked()
            && !self.changed_during_run.invalidates()
    }

    /// The waiting checks that hold the push. A check goes without the approval only when it is
    /// new, the base is on a remote, and something else can be checked here.
    pub fn held_by_waiting(&self) -> Vec<&str> {
        let cannot = [
            SkipReason::OsMismatch,
            SkipReason::RemoteOnly,
            SkipReason::NotApproved,
        ]
        .map(CheckStatus::Skipped);
        let checks_something = self.checks.iter().any(|c| !cannot.contains(&c.status));
        let proven = self.base_pushed && checks_something;
        let new = |c: &CheckResult| c.not_started.as_ref().is_some_and(|why| why.new_check);
        self.waiting()
            .filter(|c| !(proven && new(c)))
            .map(|c| c.name.as_str())
            .collect()
    }

    /// True when a push goes ahead although checks failed, because the base fails in the same way.
    pub fn only_old(&self) -> bool {
        let old = |c: &CheckResult| c.on_base == Some(OnBase::Same);
        self.checks.iter().any(old) && self.lets_push_through()
    }

    /// The checks that central rules require and that have no result: they wait for a person or for a
    /// check that failed, or they were not finished when the push stopped waiting.
    pub fn missing_central(&self) -> impl Iterator<Item = &CheckResult> {
        let missing = |c: &&CheckResult| {
            let reasons = [SkipReason::NotApproved, SkipReason::DependencyFailed];
            c.central && (reasons.map(CheckStatus::Skipped).contains(&c.status) || c.unfinished())
        };
        self.checks.iter().filter(missing)
    }

    /// True when somebody has to repair something that this change broke: it isn't old, and it isn't
    /// only that a check has no result.
    pub fn has_new_problems(&self) -> bool {
        let new = |c: &CheckResult| {
            matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut)
                && c.not_checked().is_none()
                && c.on_base != Some(OnBase::Same)
        };
        self.checks.iter().any(new) || self.guard_blocked() || self.changed_during_run.invalidates()
    }

    /// The checks that wait for a person's approval.
    pub fn waiting(&self) -> impl Iterator<Item = &CheckResult> {
        let waits = CheckStatus::Skipped(SkipReason::NotApproved);
        self.checks.iter().filter(move |c| c.status == waits)
    }

    /// True when all that ran is fine, and only a person's approval is missing for the others.
    pub fn only_waits(&self) -> bool {
        let bad = |c: &CheckResult| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut);
        self.waiting().next().is_some()
            && !self.checks.iter().any(bad)
            && !self.guard_blocked()
            && !self.changed_during_run.invalidates()
    }

    /// True when every check without a result was cut off by the limit of the push.
    pub fn only_unfinished(&self) -> bool {
        let mut short = self.checks.iter().filter(|c| c.not_checked().is_some());
        short.clone().next().is_some() && short.all(CheckResult::unfinished)
    }

    /// Process exit code: 0 pass, 1 checks failed, 2 a person has to approve something (a guard flag,
    /// or the command of a check), 3 timeout.
    ///
    /// Guard flags only produce 2 under [`GuardMode::Block`]; otherwise they are reported but do
    /// not change the code. A failed check outranks a timeout, so 3 means "timed out and
    /// nothing else went wrong". Code that changed during the run gives 1 as well: nobody may
    /// take the run for a pass.
    pub fn exit_code(&self) -> i32 {
        if self.guard_blocked() {
            return 2;
        }
        if self.checks.iter().any(|c| c.status == CheckStatus::Failed) {
            return 1;
        }
        if self
            .checks
            .iter()
            .any(|c| c.status == CheckStatus::TimedOut)
        {
            return 3;
        }
        if self.only_waits() {
            return 2;
        }
        i32::from(self.changed_during_run.invalidates())
    }
}

/// What an eval found out about the change, compared with the base branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalVerdict {
    Passed,
    /// The score dropped by more than `max_drop`, and chance doesn't explain it.
    Regressed,
    /// Too few cases, or too much noise, to tell.
    Inconclusive,
    /// The score is under `min_score`.
    BelowMinimum,
    /// Not everything was measured, for example because the budget was spent. Never a pass.
    Partial,
    /// The base branch doesn't have this eval, so there is nothing to compare with.
    NoBase,
}

impl EvalVerdict {
    /// Whether the check fails, given its `on_inconclusive` setting.
    pub fn fails(self, on: OnInconclusive) -> bool {
        match self {
            EvalVerdict::Regressed | EvalVerdict::BelowMinimum | EvalVerdict::Partial => true,
            EvalVerdict::Inconclusive => on == OnInconclusive::Fail,
            EvalVerdict::Passed | EvalVerdict::NoBase => false,
        }
    }
}

/// The outcome of a `kind: eval` check. Scores are in basis points: 10000 is a score of 1.0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalResult {
    pub verdict: EvalVerdict,
    /// The reason in words. Stays on this machine, like `worst`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    /// Cases that both sides have, with the same input.
    pub pairs: u32,
    pub trials: u8,
    /// How sure `interval_bp` is, in percent. 0 in results from before this field existed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub confidence: u8,
    pub head_bp: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_bp: Option<i32>,
    /// The confidence interval of head minus base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_bp: Option<(i32, i32)>,
    /// The cases that dropped most. Their names can quote prompts, so they stay on this machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worst: Vec<CaseDrop>,
    /// Cases of the base branch that the change no longer has.
    #[serde(default)]
    pub removed: u32,
    /// Cases whose input the change edited, which can't be compared.
    #[serde(default)]
    pub changed: u32,
    pub tokens: u64,
    /// `None` when there are no prices to count with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub micro_usd: Option<u64>,
    /// The runs of the org's model proxy that made the calls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proxy_runs: Vec<String>,
}

/// One case, and its score on both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseDrop {
    pub case: String,
    pub base_bp: i32,
    pub head_bp: i32,
}
