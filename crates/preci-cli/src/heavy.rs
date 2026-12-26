//! A check that is heavy on this computer and that hosted CI runs too gets one line that offers
//! `preci ci-only`. The line is said once per check and computer, and again only when the time of
//! the check changes a lot. A person's no ends it. See `docs/design/DECISIONS.md`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use preci_core::config::{CheckDef, Where, parse_config};
use preci_core::git::Repo;
use preci_core::lock::LockFile;
use preci_core::paths::PreciPaths;
use preci_core::report::{CheckResult, CheckStatus, Resource, RunReport};
use preci_discover::DiscoveredCheck;
use preci_index::Index;
use serde::{Deserialize, Serialize};

/// From this long a check counts as long.
const LONG_MS: u64 = 2 * 60 * 1000;
/// So many long runs in a row make it heavy.
const IN_A_ROW: usize = 3;
/// A wait for memory from this long counts.
const WAITED_MS: u64 = 60 * 1000;
/// The runs that are looked at.
const RUNS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    Slow,
    Waited,
    RanOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Heavy {
    /// The usual time, the median of the last runs.
    ms: u64,
    why: Why,
}

/// What was said, or answered, about one check.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
struct Told {
    /// The lowest and the highest usual time that it was said for.
    low: u64,
    high: u64,
    keep: bool,
}

type Said = BTreeMap<String, Told>;

fn long_ms() -> u64 {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("PRECI_TEST_HEAVY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return ms;
    }
    LONG_MS
}

/// A run of the check on this computer that says something about how heavy it is.
fn ran_here(c: &CheckResult) -> bool {
    use CheckStatus::{Failed, Passed, TimedOut};
    matches!(c.status, Passed | Failed | TimedOut) && c.ran_on.is_none() && !c.could_not_start()
}

fn median(runs: &[&CheckResult]) -> u64 {
    // For tests of the binary: real times change with the load of the computer.
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("PRECI_TEST_USUAL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return ms;
    }
    let mut ms: Vec<u64> = runs.iter().take(IN_A_ROW).map(|c| c.duration_ms).collect();
    ms.sort_unstable();
    ms.get(ms.len() / 2).copied().unwrap_or(0)
}

/// Whether the check is heavy. `runs`: its runs on this computer, the newest first.
fn weigh(runs: &[&CheckResult], long: u64) -> Option<Heavy> {
    let out_of_memory = |c: &CheckResult| {
        c.resources.as_ref().is_some_and(|r| {
            r.retried
                || r.shortage
                    .as_ref()
                    .is_some_and(|s| s.of == Resource::Memory)
        })
    };
    let waited = |c: &&CheckResult| {
        c.resources
            .as_ref()
            .is_some_and(|r| r.waited_ms >= WAITED_MS)
    };
    let usual = |why| {
        Some(Heavy {
            ms: median(runs),
            why,
        })
    };
    if runs.first().is_some_and(|c| out_of_memory(c)) {
        return usual(Why::RanOut);
    }
    if runs.len() >= 2 && runs.iter().take(2).all(waited) {
        return usual(Why::Waited);
    }
    // The oldest run is left out: a first build is cold. A check that failed early says nothing.
    let rest = &runs[..runs.len().saturating_sub(1)];
    let told: Vec<&CheckResult> = rest
        .iter()
        .copied()
        .filter(|c| c.status != CheckStatus::Failed || c.duration_ms >= long)
        .collect();
    let slow = told.len() >= IN_A_ROW && told.iter().take(IN_A_ROW).all(|c| c.duration_ms >= long);
    slow.then(|| Heavy {
        ms: median(&told),
        why: Why::Slow,
    })
}

/// Say it when it was never said, or the usual time is double the highest or half the lowest time
/// that it was said for. So a computer that is busy now and then doesn't bring it back each time.
fn worth_saying(told: Option<&Told>, heavy: Heavy) -> bool {
    told.is_none_or(|t| !t.keep && (heavy.ms >= t.high.saturating_mul(2) || heavy.ms <= t.low / 2))
}

fn took(ms: u64) -> String {
    match ms / 1000 {
        secs @ 0..=99 => format!("{secs}s"),
        secs => format!("{} min", (secs + 30) / 60),
    }
}

fn words(name: &str, heavy: Heavy, agent: bool) -> String {
    let command = preci_digest::command::ci_only(name);
    let what = match heavy.why {
        Why::Slow => format!("usually takes {} here", took(heavy.ms)),
        Why::Waited => "waited for its turn here".to_string(),
        Why::RanOut => "ran out of memory here".to_string(),
    };
    match agent {
        true => format!(
            "preci: `{name}` {what} and a workflow of this repo runs it too. Left to hosted CI, it counts as hosted minutes and no longer runs before a push, so ask the user first. Yes: `{command}`. No: `{command} --keep`."
        ),
        false => format!(
            "preci: `{name}` {what} and a workflow of this repo runs it too. To leave it to hosted CI, where it counts as hosted minutes: `{command}`. To keep it here and not be asked again: `{command} --keep`."
        ),
    }
}

fn said_file(repo: &Repo) -> PathBuf {
    PreciPaths::for_repo(repo).state.join("heavy.json")
}

/// `None`: the file is there and can't be read, so nobody knows what was answered.
fn read_said(repo: &Repo) -> Option<Said> {
    match std::fs::read(said_file(repo)) {
        Ok(text) => serde_json::from_slice(&text).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Said::new()),
        Err(_) => None,
    }
}

/// Held from reading the file to writing it, so that no other preci writes in between.
fn lock_said(repo: &Repo) -> Result<LockFile, String> {
    let file = said_file(repo).with_extension("lock");
    let open = || {
        std::fs::create_dir_all(PreciPaths::for_repo(repo).state)?;
        let mut options = std::fs::File::options();
        let file = options
            .create(true)
            .truncate(false)
            .write(true)
            .open(&file)?;
        let lock = LockFile::new(file);
        lock.lock()?;
        Ok::<_, std::io::Error>(lock)
    };
    open().map_err(|e| e.to_string())
}

fn write_said(repo: &Repo, said: &Said) -> Result<(), String> {
    let file = said_file(repo);
    let dir = file.parent().map(std::fs::create_dir_all);
    dir.transpose().map_err(|e| e.to_string())?;
    let text = serde_json::to_string(said).map_err(|e| e.to_string())?;
    preci_core::atomic::write_users(&file, &text).map_err(|e| e.to_string())
}

/// The person wants `name` to run here: don't offer it again.
pub(crate) fn keep(repo: &Repo, name: &str) -> Result<(), String> {
    let _lock = lock_said(repo)?;
    let Some(mut said) = read_said(repo) else {
        let file = preci_core::paths::shown(&said_file(repo));
        return Err(format!("{file} can't be read. Delete that file"));
    };
    said.entry(name.to_string()).or_default().keep = true;
    write_said(repo, &said)
}

/// The checks of the file in this folder, or the found ones where it has none: those that
/// `preci ci-only` can change. A check of shared rules is none.
fn own_checks(repo: &Repo) -> Option<Vec<(String, CheckDef)>> {
    let checks = match std::fs::read_to_string(repo.root.join(".preci.yml")) {
        Ok(text) => parse_config(&text).ok()?.checks,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let found = preci_discover::discover_detected(repo).ok()?;
            return Some(found.into_iter().map(|c| (c.name, c.def)).collect());
        }
        Err(_) => return None,
    };
    Some(checks.into_iter().collect())
}

/// Whether a workflow surely runs the check on each change.
pub(crate) fn hosted(repo: &Repo, def: &CheckDef) -> bool {
    let main = crate::hosted_mark::default_branch(repo).map_or_else(|| "main".into(), |(_, n)| n);
    preci_discover::hosted_runs(
        &repo.root,
        &def.run,
        def.cwd.as_deref(),
        &def.replaces,
        &main,
    )
}

/// The checks of this result that did not finish in time and that a workflow runs, too.
pub(crate) fn hosted_unfinished(repo: &Repo, checks: &[CheckResult]) -> Vec<String> {
    if !checks.iter().any(CheckResult::unfinished) {
        return vec![];
    }
    let own = own_checks(repo).unwrap_or_default();
    own.into_iter()
        .filter(|(name, def)| {
            def.r#where == Where::Local
                && checks.iter().any(|c| c.name == *name && !c.central)
                && hosted(repo, def)
        })
        .map(|(name, _)| name)
        .collect()
}

/// Whether the check lacked memory or time in this run.
fn fell_short(c: &CheckResult) -> bool {
    let short = |of| matches!(of, Resource::Memory | Resource::Time);
    c.not_checked().is_some_and(|s| short(s.of)) || c.resources.as_ref().is_some_and(|r| r.retried)
}

/// The line for this result, if one of its checks is heavy, runs on hosted CI too and was not
/// said before. It counts as said from now, so call this only where the line is shown. Under a
/// failed result the reader is to see the failure, so only a check that lacked memory or time
/// is named there. A line longer than `room` is not said.
pub(crate) fn line(repo: &Repo, report: &RunReport, agent: bool, room: usize) -> Option<String> {
    let failed = report.exit_code() != 0;
    let index = Index::open(&PreciPaths::for_repo(repo).index_db).ok()?;
    let history = index.recent_reports(RUNS).ok()?;
    let long = long_ms();
    let checks = own_checks(repo)?;
    let _lock = lock_said(repo).ok()?;
    let mut said = read_said(repo)?;
    let found = report
        .checks
        .iter()
        .filter(|c| !c.central && (!failed || fell_short(c)))
        .filter_map(|c| {
            let def = &checks.iter().find(|(n, _)| *n == c.name)?.1;
            if def.r#where != Where::Local {
                return None;
            }
            let runs: Vec<&CheckResult> = history
                .iter()
                .filter_map(|r| r.checks.iter().find(|x| x.name == c.name))
                .filter(|x| ran_here(x))
                .collect();
            let heavy = weigh(&runs, long)?;
            let new = worth_saying(said.get(&c.name), heavy);
            (new && hosted(repo, def)).then_some((c.name.clone(), heavy))
        })
        .max_by_key(|(_, heavy)| heavy.ms)?;
    let (name, heavy) = found;
    let words = words(&name, heavy, agent);
    if words.chars().count() > room {
        return None;
    }
    let told = said.entry(name).or_default();
    told.low = match told.high {
        0 => heavy.ms,
        _ => told.low.min(heavy.ms),
    };
    told.high = told.high.max(heavy.ms);
    // A line that can't be remembered would come with every run.
    write_said(repo, &said).ok()?;
    Some(words)
}

/// `text` with the line under it. What an agent reads stays within the digest's limit: the line
/// gives way, not a part of the result.
pub(crate) fn under(repo: &Repo, report: &RunReport, agent: bool, text: String) -> String {
    let gap = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    // Both ends of line count.
    let room = match agent {
        true => preci_digest::MAX_CHARS.saturating_sub(text.chars().count() + gap.len() + 1),
        false => usize::MAX,
    };
    match line(repo, report, agent, room) {
        Some(line) => {
            format!("{text}{gap}{line}\n")
        }
        None => text,
    }
}

/// A check that the repo itself shows to be heavy, before it ever ran here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Likely {
    pub name: String,
    pub why: &'static str,
    /// A workflow runs it on each change, so leaving it there loses nothing.
    pub hosted: bool,
}

/// The likely heavy ones of the checks that would run here.
pub(crate) fn likely(repo: &Repo, found: &[DiscoveredCheck]) -> Vec<Likely> {
    found
        .iter()
        .filter(|c| c.is_check() && c.def.r#where == Where::Local)
        .filter_map(|c| {
            let def = &c.def;
            Some(Likely {
                name: c.name.clone(),
                why: preci_discover::likely_heavy(&repo.root, def)?,
                hosted: hosted(repo, def),
            })
        })
        .collect()
}

impl Likely {
    /// The check in the list of `preci init`.
    pub(crate) fn item(&self) -> String {
        match self.hosted {
            true => self.name.clone(),
            false => format!("{} (no workflow runs it)", self.name),
        }
    }
}

/// What `preci init` and the setup say about them.
pub(crate) fn likely_text(likely: &[Likely]) -> String {
    let mut text = String::from("Likely heavy on this computer:\n");
    for l in likely {
        let there = match l.hosted {
            true => "a workflow of this repo runs it too",
            false => "no hosted workflow runs it, so left to hosted CI it would not run at all",
        };
        text.push_str(&format!("  {}: {}; {there}\n", l.name, l.why));
    }
    if let Some(first) = likely.iter().find(|l| l.hosted) {
        text.push_str(&format!(
            "To leave one to hosted CI, where it counts as hosted minutes and no longer runs before a push, run `{}`. If you are an agent, ask the user first.\n",
            preci_digest::command::ci_only(&first.name)
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use preci_core::report::ResourceUse;

    use super::*;

    const LONG: u64 = 100;

    fn run(status: CheckStatus, ms: u64) -> CheckResult {
        serde_json::from_value(serde_json::json!({
            "name": "e2e", "status": status, "duration_ms": ms, "exit_code": 0,
            "log_path": "l", "failures": [], "tests_run": null,
        }))
        .unwrap()
    }

    fn passed(ms: &[u64]) -> Vec<CheckResult> {
        ms.iter().map(|ms| run(CheckStatus::Passed, *ms)).collect()
    }

    fn weighed(runs: &[CheckResult]) -> Option<Heavy> {
        weigh(&runs.iter().collect::<Vec<_>>(), LONG)
    }

    fn slow(ms: u64) -> Option<Heavy> {
        Some(Heavy { ms, why: Why::Slow })
    }

    #[test]
    fn long_several_times_in_a_row_but_not_counting_the_first_run() {
        // The newest first. The last one is the first that ever ran.
        assert_eq!(weighed(&passed(&[300, 200, 250, 900])), slow(250));
        assert_eq!(weighed(&passed(&[300, 200, 900])), None);
        assert_eq!(weighed(&passed(&[300, 20, 250, 900])), None);
        assert_eq!(weighed(&passed(&[20, 300, 200, 250, 900])), None);
    }

    #[test]
    fn a_check_that_failed_early_does_not_end_the_row() {
        let mut runs = passed(&[300, 200, 250, 900]);
        runs.insert(1, run(CheckStatus::Failed, 3));
        assert_eq!(weighed(&runs), slow(250));
    }

    #[test]
    fn memory_counts_at_once_when_it_ran_out_and_twice_when_it_waited() {
        let with = |resources| {
            let mut c = run(CheckStatus::Passed, 10);
            c.resources = Some(resources);
            c
        };
        let ran_again = with(ResourceUse {
            retried: true,
            ..ResourceUse::default()
        });
        assert_eq!(weighed(&[ran_again]).map(|h| h.why), Some(Why::RanOut));
        let waited = with(ResourceUse {
            waited_ms: WAITED_MS,
            ..ResourceUse::default()
        });
        assert_eq!(weighed(std::slice::from_ref(&waited)), None);
        let twice = [waited.clone(), waited];
        assert_eq!(weighed(&twice).map(|h| h.why), Some(Why::Waited));
    }

    #[test]
    fn it_is_said_again_only_when_the_time_changed_a_lot_and_never_after_a_no() {
        let heavy = |ms| Heavy { ms, why: Why::Slow };
        let told = Told {
            low: 200,
            high: 200,
            keep: false,
        };
        assert!(worth_saying(None, heavy(200)));
        assert!(!worth_saying(Some(&told), heavy(300)));
        assert!(worth_saying(Some(&told), heavy(400)));
        assert!(worth_saying(Some(&told), heavy(100)));
        let no = Told { keep: true, ..told };
        assert!(!worth_saying(Some(&no), heavy(4000)));
        // Said for 200 and for 400: only outside of both.
        let both = Told { high: 400, ..told };
        for ms in [200, 300, 400, 799, 101] {
            assert!(!worth_saying(Some(&both), heavy(ms)), "{ms}");
        }
        assert!(worth_saying(Some(&both), heavy(800)));
        assert!(worth_saying(Some(&both), heavy(100)));
    }

    /// A laptop that is busy now and then: the same two times must not ask again and again.
    #[test]
    fn a_time_that_goes_back_and_forth_is_not_said_each_time() {
        let (_fx, repo, _report) = heavy_repo();
        let index = Index::open(&PreciPaths::for_repo(&repo).index_db).unwrap();
        let mut n = 4;
        let mut offered = |ms: u64| {
            // Two runs, so that the usual time is this one.
            let mut report = None;
            for _ in 0..2 {
                n += 1;
                let next: RunReport = serde_json::from_value(serde_json::json!({
                    "id": format!("r_{n:08}"), "commit": "c", "base": null,
                    "started_at": format!("2026-12-26T00:01:{n:02}Z"), "duration_ms": 1,
                    "checks": [run(CheckStatus::Passed, ms)], "guard": [],
                    "compliance": "compliant", "config_hash": "h",
                }))
                .unwrap();
                index.save_report(&next).unwrap();
                report = Some(next);
            }
            line(&repo, &report.unwrap(), true, usize::MAX).is_some()
        };
        assert!(offered(180_000));
        assert!(offered(400_000), "it doubled: worth a word");
        for _ in 0..2 {
            assert!(!offered(180_000), "said for this already");
            assert!(!offered(400_000), "said for this already");
        }
        assert!(offered(900_000), "slower than it was ever said for");
    }

    /// A repo whose check `e2e` took three minutes in its last runs, and that a workflow runs.
    fn heavy_repo() -> (preci_testkit::FixtureRepo, Repo, RunReport) {
        let fx = preci_testkit::fixture("empty");
        fx.write(
            ".preci.yml",
            "version: 1\nchecks:\n  e2e:\n    run: [e2e]\n",
        );
        fx.write(
            ".github/workflows/ci.yml",
            "on: [push]\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: e2e\n",
        );
        let repo = Repo::discover(fx.dir.path()).unwrap().unwrap();
        let index = Index::open(&PreciPaths::for_repo(&repo).index_db).unwrap();
        let report = |n: u32| -> RunReport {
            serde_json::from_value(serde_json::json!({
                "id": format!("r_0000000{n}"), "commit": "c", "base": null,
                "started_at": format!("2026-12-26T00:00:0{n}Z"), "duration_ms": 1,
                "checks": [run(CheckStatus::Passed, 180_000)], "guard": [],
                "compliance": "compliant", "config_hash": "h",
            }))
            .unwrap()
        };
        for n in 1..=4 {
            index.save_report(&report(n)).unwrap();
        }
        (fx, repo, report(4))
    }

    #[test]
    fn under_a_full_digest_the_line_gives_way_and_does_not_count_as_said() {
        let (_fx, repo, report) = heavy_repo();
        let max = preci_digest::MAX_CHARS;
        let line = words(
            "e2e",
            Heavy {
                ms: 180_000,
                why: Why::Slow,
            },
            true,
        );
        // The digest, its end of line, the line and its end of line.
        let most = max - line.chars().count() - 1;
        let full = format!("{}\n", "x".repeat(most));
        assert_eq!(under(&repo, &report, true, full.clone()), full);
        assert!(
            read_said(&repo).unwrap().is_empty(),
            "not shown, so not said"
        );
        let fits = format!("{}\n", "x".repeat(most - 1));
        let out = under(&repo, &report, true, fits.clone());
        assert_eq!(out, format!("{fits}{line}\n"));
        assert_eq!(out.chars().count(), max);
        assert!(read_said(&repo).unwrap().contains_key("e2e"));
    }

    #[test]
    fn a_person_has_no_limit() {
        let (_fx, repo, report) = heavy_repo();
        let long = format!("{}\n", "x".repeat(5000));
        assert!(under(&repo, &report, false, long).contains("preci ci-only e2e"));
    }

    #[test]
    fn under_a_failure_there_is_no_offer_unless_the_check_ran_out_of_memory() {
        let (_fx, repo, mut report) = heavy_repo();
        report.checks[0].status = CheckStatus::Failed;
        assert_eq!(line(&repo, &report, true, usize::MAX), None);
        assert!(read_said(&repo).unwrap().is_empty());
        report.checks[0].resources = Some(ResourceUse {
            retried: true,
            ..ResourceUse::default()
        });
        assert!(line(&repo, &report, true, usize::MAX).is_some());
    }

    #[test]
    fn a_check_left_to_hosted_ci_gets_no_offer() {
        let (fx, repo, report) = heavy_repo();
        fx.write(
            ".preci.yml",
            "version: 1\nchecks:\n  e2e:\n    run: [e2e]\n    where: remote\n",
        );
        assert_eq!(line(&repo, &report, true, usize::MAX), None);
    }

    #[test]
    fn a_broken_file_is_left_alone_and_nothing_is_said() {
        let (_fx, repo, report) = heavy_repo();
        std::fs::create_dir_all(said_file(&repo).parent().unwrap()).unwrap();
        std::fs::write(said_file(&repo), "{broken").unwrap();
        assert_eq!(line(&repo, &report, true, usize::MAX), None);
        assert!(keep(&repo, "e2e").is_err());
        assert_eq!(
            std::fs::read_to_string(said_file(&repo)).unwrap(),
            "{broken"
        );
    }

    #[test]
    fn a_no_waits_for_a_writer_before_it() {
        let (_fx, repo, _report) = heavy_repo();
        std::fs::create_dir_all(said_file(&repo).parent().unwrap()).unwrap();
        let other = std::fs::File::create(said_file(&repo).with_extension("lock")).unwrap();
        other.lock().unwrap();
        std::thread::scope(|scope| {
            let no = scope.spawn(|| keep(&repo, "e2e"));
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(!no.is_finished(), "it must not write beside another");
            other.unlock().unwrap();
            no.join().unwrap().unwrap();
        });
    }

    #[test]
    fn without_a_preci_yml_only_checks_that_ci_only_can_change_are_named() {
        let (fx, repo, _report) = heavy_repo();
        let git = |args: &[&str]| {
            let done = preci_testkit::sandboxed("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(fx.dir.path())
                .output()
                .unwrap();
            assert!(done.status.success(), "{done:?}");
        };
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "checks"]);
        std::fs::remove_file(fx.dir.path().join(".preci.yml")).unwrap();
        let names = own_checks(&repo).unwrap_or_default();
        assert!(names.iter().all(|(n, _)| n != "e2e"), "{names:?}");
    }

    #[test]
    fn the_text_offers_only_what_hosted_ci_runs_and_says_to_ask() {
        let one = |name: &str, hosted| Likely {
            name: name.into(),
            why: "runs tests in a browser",
            hosted,
        };
        let text = likely_text(&[one("a", false), one("b", true)]);
        assert!(
            text.contains("a: runs tests in a browser; no hosted workflow"),
            "{text}"
        );
        assert!(text.contains("`preci ci-only b`"), "{text}");
        assert!(text.contains("ask the user first"), "{text}");
        assert!(!likely_text(&[one("a", false)]).contains("preci ci-only"));
    }

    #[test]
    fn an_unfinished_check_is_hosted_only_when_a_workflow_runs_it() {
        use preci_core::report::Shortage;
        let (fx, repo, _report) = heavy_repo();
        let mut cut = run(CheckStatus::Failed, 180_000);
        cut.resources = Some(ResourceUse {
            shortage: Some(Shortage {
                of: Resource::Time,
                proven: true,
                computer: true,
                why: "over 25 minutes".into(),
                running: vec![],
            }),
            ..ResourceUse::default()
        });
        let checks = [cut];
        assert_eq!(hosted_unfinished(&repo, &checks), ["e2e"]);
        fx.write(".github/workflows/ci.yml", "on: push\njobs: {}\n");
        assert!(hosted_unfinished(&repo, &checks).is_empty());
    }

    #[test]
    fn the_list_of_init_says_which_check_no_workflow_runs() {
        let one = |hosted| Likely {
            name: "e2e".into(),
            why: "runs tests in a browser",
            hosted,
        };
        assert_eq!(one(true).item(), "e2e");
        assert_eq!(one(false).item(), "e2e (no workflow runs it)");
    }

    #[test]
    fn the_line_for_an_agent_says_to_ask_the_person() {
        let heavy = Heavy {
            ms: 6 * 60 * 1000,
            why: Why::Slow,
        };
        let agent = words("e2e", heavy, true);
        assert!(agent.contains("usually takes 6 min here"), "{agent}");
        assert!(agent.contains("ask the user first"), "{agent}");
        assert!(agent.contains("counts as hosted minutes"), "{agent}");
        assert!(agent.ends_with("`preci ci-only e2e --keep`."), "{agent}");
        assert!(!agent.contains('\n'));
        let person = words("e2e", heavy, false);
        assert!(!person.contains("ask the user"), "{person}");
        assert!(person.contains("counts as hosted minutes"), "{person}");
    }
}
