use std::path::{Path, PathBuf};

use preci_core::config::CheckKind;
use preci_core::report::{
    CheckResult, CheckStatus, Compliance, Failure, Novelty, RunId, RunReport,
};
use preci_index::{Index, SearchQuery};

fn write_log(dir: &Path, name: &str, lines: &[String]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, lines.join("\n")).unwrap();
    p
}

fn filler(n: usize) -> Vec<String> {
    (1..=n)
        .map(|i| format!("line {i} nothing to see"))
        .collect()
}

fn report(id: &str, checks: Vec<CheckResult>) -> RunReport {
    RunReport {
        id: RunId(id.to_string()),
        commit: "abc123".into(),
        base: None,
        started_at: "2026-12-21T10:00:00Z".into(),
        duration_ms: 10,
        checks,
        guard: vec![],
        compliance: Compliance::Unknown,
        approved: vec![],
        changed_during_run: Default::default(),
        guard_mode: preci_core::config::GuardMode::Block,
        mode: None,
        config_hash: "h".into(),
        on_no_resources: Default::default(),
        off: vec![],
        shared_missing: None,
        checks_change: None,
        partial: false,
        checks_chosen: Default::default(),
        checks_notes: Vec::new(),
        worktree: None,
        tree: None,
        open_changes: None,
        tree_after: None,
        clean: false,
        own_notes: Vec::new(),
        tests_not_compared: None,
        base_pushed: false,
        hosted: Vec::new(),
    }
}

fn check(name: &str, status: CheckStatus, log: PathBuf, failures: Vec<Failure>) -> CheckResult {
    CheckResult {
        name: name.into(),
        status,
        duration_ms: 5,
        exit_code: Some(0),
        log_path: log,
        failures,
        tests_run: None,
        not_started: None,
        eval: None,
        quarantined: vec![],
        on_base: None,
        central: false,
        quarantine_ends: Default::default(),
        ran_on: None,
        fixable: false,
        resources: None,
    }
}

fn failure(check: &str, lines: Option<(u64, u64)>) -> Failure {
    Failure {
        check: check.into(),
        kind: CheckKind::Test,
        test_id: None,
        file: None,
        line: None,
        message: "boom".into(),
        detail: None,
        log_lines: lines,
        novelty: Novelty::New,
        fingerprint: "fp".into(),
    }
}

fn failing_log(dir: &Path) -> PathBuf {
    let mut lines = filler(100);
    lines[59] = "FAIL tests/login.test.ts: expired token rejected".into();
    write_log(dir, "unit.log", &lines)
}

fn q(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        ..SearchQuery::default()
    }
}

#[test]
fn search_finds_failing_line() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    let log = failing_log(dir.path());
    let r = report(
        "r_00000001",
        vec![check(
            "unit",
            CheckStatus::Failed,
            log,
            vec![failure("unit", Some((58, 62)))],
        )],
    );
    idx.ingest(&r, false).unwrap();
    let hits = idx.search(&q("expired token")).unwrap();
    assert!(!hits.is_empty());
    assert!(hits[0].snippet.contains("expired token"), "{:?}", hits[0]);
    assert_eq!(hits[0].run, "r_00000001");
    assert_eq!(hits[0].check, "unit");
    assert!(hits[0].snippet.chars().count() <= 300);
}

#[test]
fn path_substring_via_trigram() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    let log = failing_log(dir.path());
    let r = report(
        "r_00000001",
        vec![check("unit", CheckStatus::Failed, log, vec![])],
    );
    idx.ingest(&r, false).unwrap();
    let hits = idx.search(&q("login.test")).unwrap();
    assert!(!hits.is_empty());
    assert!(hits[0].snippet.contains("login.test"));
}

#[test]
fn log_range_capped() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    let log = write_log(dir.path(), "unit.log", &filler(500));
    let r = report(
        "r_00000001",
        vec![check("unit", CheckStatus::Failed, log, vec![])],
    );
    idx.ingest(&r, false).unwrap();
    let text = idx.log_range("r_00000001", "unit", 1, 10000).unwrap();
    assert_eq!(text.lines().count(), 200);
    assert!(text.starts_with("line 1 "));
    let small = idx.log_range("r_00000001", "unit", 10, 12).unwrap();
    assert_eq!(small.lines().count(), 3);
}

#[test]
fn prune_keeps_50() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    for i in 0..60 {
        let log = write_log(dir.path(), &format!("l{i}.log"), &filler(40));
        let r = report(
            &format!("r_{i:08x}"),
            vec![check("unit", CheckStatus::Failed, log, vec![])],
        );
        idx.ingest(&r, false).unwrap();
    }
    idx.prune(50, 500 * 1024 * 1024).unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    let n: i64 = conn
        .query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 50);
    assert!(idx.report("r_00000000").unwrap().is_none());
    assert!(idx.report("r_0000003b").unwrap().is_some());
    assert_eq!(idx.latest().unwrap().unwrap().id.0, "r_0000003b");
    let orphans: i64 = conn
        .query_row(
            "SELECT count(*) FROM chunks WHERE run NOT IN (SELECT id FROM runs)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(orphans, 0);
}

#[test]
fn concurrent_writers() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("index.db");
    let log = write_log(dir.path(), "unit.log", &filler(80));
    let mut handles = vec![];
    for t in 0..2 {
        let db = db.clone();
        let log = log.clone();
        handles.push(std::thread::spawn(move || {
            let idx = Index::open(&db).unwrap();
            for i in 0..20 {
                let r = report(
                    &format!("r_{t}{i:07x}"),
                    vec![check("unit", CheckStatus::Failed, log.clone(), vec![])],
                );
                idx.ingest(&r, false).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let conn = rusqlite::Connection::open(&db).unwrap();
    let n: i64 = conn
        .query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 40);
}

#[test]
fn lazy_pass_indexed_on_search() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    let log = failing_log(dir.path());
    let r = report(
        "r_00000001",
        vec![check("unit", CheckStatus::Passed, log, vec![])],
    );
    idx.ingest(&r, false).unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    let n: i64 = conn
        .query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0, "passing check must not be indexed at ingest");
    let hits = idx.search(&q("expired token")).unwrap();
    assert!(!hits.is_empty());
    assert!(hits[0].snippet.contains("expired token"));
    let n: i64 = conn
        .query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))
        .unwrap();
    assert!(n > 0);
}

#[test]
fn eager_indexes_passing_check() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    let log = failing_log(dir.path());
    let r = report(
        "r_00000001",
        vec![check("unit", CheckStatus::Passed, log, vec![])],
    );
    idx.ingest(&r, true).unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    let n: i64 = conn
        .query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))
        .unwrap();
    assert!(n > 0);
}

#[test]
fn failure_gets_its_own_chunk_and_filters_work() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    let log = failing_log(dir.path());
    let r = report(
        "r_00000001",
        vec![check(
            "unit",
            CheckStatus::Failed,
            log,
            vec![failure("unit", Some((58, 62)))],
        )],
    );
    idx.ingest(&r, false).unwrap();
    let hits = idx.search(&q("expired token")).unwrap();
    assert!(hits.iter().any(|h| h.from == 58 && h.to == 62));
    let none = idx
        .search(&SearchQuery {
            run: Some("r_other".into()),
            ..q("expired token")
        })
        .unwrap();
    assert!(none.is_empty());
    let none = idx
        .search(&SearchQuery {
            check: Some("lint".into()),
            ..q("expired token")
        })
        .unwrap();
    assert!(none.is_empty());
}

#[test]
fn report_round_trip_and_odd_query_chars() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    assert!(idx.latest().unwrap().is_none());
    let log = failing_log(dir.path());
    let r = report(
        "r_00000001",
        vec![check("unit", CheckStatus::Failed, log, vec![])],
    );
    idx.save_report(&r).unwrap();
    assert_eq!(idx.report("r_00000001").unwrap().unwrap(), r);
    assert_eq!(idx.latest().unwrap().unwrap(), r);
    // FTS5 syntax characters must not cause errors.
    for t in ["\"", "a AND", "foo*", "(", "NEAR(", "x:y", "-", ""] {
        idx.search(&q(t)).unwrap();
    }
}

fn count(db: &Path, sql: &str) -> i64 {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

#[test]
fn failure_chunk_does_not_drop_colliding_window() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("index.db");
    let idx = Index::open(&db).unwrap();
    let mut lines = filler(100);
    lines[39] = "needle_in_window_line_40".into();
    let log = write_log(dir.path(), "unit.log", &lines);
    let r = report(
        "r_00000001",
        vec![check(
            "unit",
            CheckStatus::Failed,
            log,
            vec![failure("unit", Some((33, 35)))],
        )],
    );
    idx.ingest(&r, false).unwrap();
    // Window 33-64 must still exist next to the 33-35 failure chunk.
    assert_eq!(
        count(&db, "SELECT count(*) FROM chunks WHERE from_line = 33"),
        2
    );
    let hits = idx.search(&q("needle_in_window_line_40")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!((hits[0].from, hits[0].to), (33, 64));
}

/// Writes a run whose log lives at `<root>/runs/<id>/unit.log`.
fn run_in_dir(root: &Path, id: &str, started: &str, lines: usize) -> RunReport {
    let d = root.join("runs").join(id);
    std::fs::create_dir_all(&d).unwrap();
    let log = write_log(&d, "unit.log", &filler(lines));
    let mut r = report(id, vec![check("unit", CheckStatus::Failed, log, vec![])]);
    r.started_at = started.into();
    r
}

#[test]
fn prune_byte_budget_drops_every_older_run_and_their_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    // Newest is big, the middle one overflows the budget, the oldest is tiny and would fit.
    let sizes = [
        ("r_00000001", "2026-01-01T00:00:00Z", 2),
        ("r_00000002", "2026-01-02T00:00:00Z", 2000),
        ("r_00000003", "2026-01-03T00:00:00Z", 100),
    ];
    for (id, t, n) in sizes {
        idx.ingest(&run_in_dir(dir.path(), id, t, n), false)
            .unwrap();
    }
    let newest_size = std::fs::metadata(dir.path().join("runs/r_00000003/unit.log"))
        .unwrap()
        .len();
    // Budget fits the newest run (plus its index data) but not the middle one.
    idx.prune(50, newest_size * 4 + 20_000).unwrap();
    assert!(idx.report("r_00000003").unwrap().is_some());
    assert!(idx.report("r_00000002").unwrap().is_none());
    assert!(
        idx.report("r_00000001").unwrap().is_none(),
        "an older run must not survive once a newer one was pruned"
    );
    assert!(dir.path().join("runs/r_00000003").exists());
    assert!(!dir.path().join("runs/r_00000002").exists());
    assert!(!dir.path().join("runs/r_00000001").exists());
}

#[test]
fn prune_by_count_removes_run_dirs_only_for_pruned_runs() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    for (i, id) in ["r_0000000a", "r_0000000b", "r_0000000c"]
        .iter()
        .enumerate()
    {
        idx.ingest(
            &run_in_dir(dir.path(), id, &format!("2026-01-0{}T00:00:00Z", i + 1), 40),
            false,
        )
        .unwrap();
    }
    idx.prune(2, u64::MAX).unwrap();
    assert!(!dir.path().join("runs/r_0000000a").exists());
    assert!(dir.path().join("runs/r_0000000b/unit.log").exists());
    assert!(dir.path().join("runs/r_0000000c/unit.log").exists());
}

#[test]
fn prune_never_deletes_dirs_that_are_not_run_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let idx = Index::open(&dir.path().join("index.db")).unwrap();
    // Log sits in a directory not named after the run, and one not under `runs`.
    let other = dir.path().join("runs").join("shared");
    std::fs::create_dir_all(&other).unwrap();
    let log = write_log(&other, "unit.log", &filler(10));
    let mut old = report(
        "r_00000001",
        vec![check("unit", CheckStatus::Failed, log, vec![])],
    );
    old.started_at = "2026-01-01T00:00:00Z".into();
    let elsewhere = dir.path().join("misc").join("r_00000002");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let log2 = write_log(&elsewhere, "unit.log", &filler(10));
    let mut old2 = report(
        "r_00000002",
        vec![check("unit", CheckStatus::Failed, log2, vec![])],
    );
    old2.started_at = "2026-01-02T00:00:00Z".into();
    idx.ingest(&old, false).unwrap();
    idx.ingest(&old2, false).unwrap();
    idx.ingest(
        &run_in_dir(dir.path(), "r_00000003", "2026-01-03T00:00:00Z", 10),
        false,
    )
    .unwrap();
    idx.prune(1, u64::MAX).unwrap();
    assert!(idx.report("r_00000001").unwrap().is_none());
    assert!(other.join("unit.log").exists());
    assert!(elsewhere.join("unit.log").exists());
}

#[test]
fn locked_database_error_says_what_to_do() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("index.db");
    let idx = Index::open(&db).unwrap();
    let blocker = rusqlite::Connection::open(&db).unwrap();
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let log = write_log(dir.path(), "unit.log", &filler(5));
    let r = report(
        "r_00000001",
        vec![check("unit", CheckStatus::Failed, log, vec![])],
    );
    let err = idx.ingest(&r, false).unwrap_err().to_string();
    assert!(err.contains("busy"), "{err}");
    assert!(err.contains("preci doctor"), "{err}");
}
