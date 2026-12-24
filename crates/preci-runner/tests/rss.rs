//! The peak-memory test is alone in this binary so no other test can move the process's memory
//! while it measures.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use indexmap::IndexMap;
use preci_core::config::{CheckDef, CheckKind, Where};
use preci_core::report::CheckStatus;
use preci_runner::{ExecPlan, RunOptions, execute};
use preci_testkit::fake_tool_path;

fn rss() -> usize {
    memory_stats::memory_stats().map_or(0, |m| m.physical_mem)
}

#[tokio::test]
async fn huge_binary_output_streams() {
    const BYTES: u64 = 209_715_200;
    let dir = tempfile::tempdir().unwrap();
    let check = CheckDef {
        run: vec![
            fake_tool_path().to_string_lossy().into_owned(),
            "--bytes".into(),
            BYTES.to_string(),
        ],
        shell: false,
        cwd: None,
        env: BTreeMap::new(),
        timeout: None,
        depends_on: vec![],
        paths: vec![],
        report: None,
        parser: None,
        rerun_failed: 0,
        required: true,
        r#where: Where::Local,
        os: vec![],
        kind: CheckKind::Other,
        replaces: vec![],
        eval: None,
        host: None,
        when: None,
        fix: None,
        memory: None,
    };
    let mut checks = IndexMap::new();
    checks.insert("big".to_string(), check);
    let plan = ExecPlan {
        checks,
        repo_root: dir.path().to_path_buf(),
        run_dir: dir.path().join("run"),
        skip: HashMap::new(),
    };
    let opts = RunOptions {
        jobs: 1,
        default_timeout: Duration::from_secs(300),
        ..RunOptions::default()
    };

    // Building the fake tool inside `fake_tool_path` must not count towards the baseline.
    let baseline = rss();
    let peak = std::sync::Arc::new(AtomicUsize::new(baseline));
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, stop) = (peak.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                peak.fetch_max(rss(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };

    let results = execute(&plan, &opts, |_| {}).await;

    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    let growth = peak.load(Ordering::Relaxed).saturating_sub(baseline);

    assert_eq!(results[0].status, CheckStatus::Passed);
    let len = std::fs::metadata(&results[0].log_path).unwrap().len();
    assert_eq!(len, BYTES, "log holds every byte");
    assert!(
        growth < 64 * 1024 * 1024,
        "peak RSS grew by {} MiB while capturing 200 MiB",
        growth / (1024 * 1024)
    );
}
