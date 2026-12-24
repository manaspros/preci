use std::fs;
use std::path::Path;
use std::process::Command;

use preci_agents::signoff::{
    self, StatusOutcome, WhyNot, default_push_remote, is_green, parse_github_remote, post_status,
    post_status_via, why_not,
};
use preci_core::config::{Config, parse_config};
use preci_core::git::Repo;
use preci_core::report::{
    CheckResult, CheckStatus, Compliance, GuardFlag, GuardRule, RunId, RunReport,
};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn repo_with_commit() -> (TempDir, Repo) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-b", "main"]);
    // Identity lives in the repo's own config so no test depends on a global one.
    git(dir, &["config", "user.name", "t"]);
    git(dir, &["config", "user.email", "t@example.com"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "first"]);
    let repo = Repo::discover(dir).unwrap().unwrap();
    (tmp, repo)
}

fn check(name: &str, status: CheckStatus) -> CheckResult {
    CheckResult {
        name: name.into(),
        status,
        duration_ms: 1,
        exit_code: Some(0),
        log_path: "log".into(),
        failures: vec![],
        tests_run: None,
        not_started: None,
        eval: None,
        quarantined: vec![],
        quarantine_ends: Default::default(),
        ran_on: None,
        fixable: false,
        resources: None,
    }
}

fn config() -> Config {
    parse_config("version: 1\nchecks: { lint: { run: [lint] }, test: { run: [test] } }").unwrap()
}

fn green_report(repo: &Repo, commit: &str) -> RunReport {
    RunReport {
        id: RunId("r_0123abcd".into()),
        commit: commit.into(),
        base: None,
        started_at: "2026-12-21T00:00:00Z".into(),
        duration_ms: 5,
        checks: vec![
            check("lint", CheckStatus::Passed),
            check("test", CheckStatus::Cached),
        ],
        guard: vec![],
        approved: vec![],
        changed_during_run: Default::default(),
        guard_mode: preci_core::config::GuardMode::Block,
        mode: None,
        compliance: Compliance::Compliant,
        config_hash: "h".into(),
        on_no_resources: Default::default(),
        off: vec![],
        shared_missing: None,
        checks_change: None,
        partial: false,
        checks_notes: Vec::new(),
        worktree: None,
        tree: repo.tree_of("HEAD").unwrap(),
        tree_after: None,
        base_pushed: true,
    }
}

/// A stub `gh` that records its argv to `args.txt` next to itself. Returns the stub's path.
fn stub_gh(dir: &Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let path = dir.join("gh.cmd");
        fs::write(&path, "@echo off\r\necho %* > \"%~dp0args.txt\"\r\n").unwrap();
        path
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("gh");
        fs::write(
            &path,
            "#!/bin/sh\necho \"$@\" > \"$(dirname \"$0\")/args.txt\"\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

#[test]
fn status_call_shape() {
    let (tmp, repo) = repo_with_commit();
    git(
        &repo.root,
        &["remote", "add", "origin", "git@github.com:acme/widgets.git"],
    );
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let gh = stub_gh(&bin);
    let head = repo.head().unwrap();
    let outcome = post_status_via(
        &repo,
        "origin",
        &head,
        &green_report(&repo, &head),
        &config(),
        gh.to_str().unwrap(),
    )
    .unwrap();
    assert!(matches!(outcome, StatusOutcome::Posted), "{outcome:?}");
    let args = fs::read_to_string(bin.join("args.txt")).unwrap();
    assert!(
        args.contains(&format!("repos/acme/widgets/statuses/{head}")),
        "{args}"
    );
    assert!(args.contains("state=success"), "{args}");
    assert!(args.contains("context=preci"), "{args}");
    assert!(args.contains("2 checks passed locally"), "{args}");
}

#[test]
fn status_skipped_for_non_github_remote() {
    let (tmp, repo) = repo_with_commit();
    git(
        &repo.root,
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab.com/acme/widgets.git",
        ],
    );
    let head = repo.head().unwrap();
    let missing = tmp.path().join("no-such-gh");
    let outcome = post_status_via(
        &repo,
        "origin",
        &head,
        &green_report(&repo, &head),
        &config(),
        missing.to_str().unwrap(),
    )
    .unwrap();
    assert!(
        matches!(outcome, StatusOutcome::SkippedNotGithub),
        "{outcome:?}"
    );
}

#[test]
fn github_remote_urls_parse() {
    let want = Some(("acme".to_string(), "widgets".to_string()));
    for url in [
        "https://github.com/acme/widgets.git",
        "https://github.com/acme/widgets",
        "https://user:tok@github.com/acme/widgets.git",
        "git@github.com:acme/widgets.git",
        "ssh://git@github.com/acme/widgets.git",
        "ssh://git@github.com:22/acme/widgets",
    ] {
        assert_eq!(parse_github_remote(url), want, "{url}");
    }
    assert_eq!(parse_github_remote("https://gitlab.com/acme/widgets"), None);
    assert_eq!(parse_github_remote("https://github.com/acme"), None);
    assert_eq!(parse_github_remote("/some/local/path"), None);
}

#[test]
fn run_with_no_passed_checks_is_not_green() {
    let (_tmp, repo) = repo_with_commit();
    let head = repo.head().unwrap();
    let mut empty = green_report(&repo, &head);
    empty.checks.clear();
    assert!(!is_green(&empty));
    assert_eq!(
        why_not(&repo, &empty, &config(), &head).unwrap(),
        Some(WhyNot::NotGreen)
    );
    let mut skipped = green_report(&repo, &head);
    skipped.checks = vec![check(
        "x",
        CheckStatus::Skipped(preci_core::report::SkipReason::PathsUnaffected),
    )];
    assert!(!is_green(&skipped));
    let mut outdated = green_report(&repo, &head);
    outdated.changed_during_run.untracked = vec!["coverage.xml".into()];
    assert!(is_green(&outdated));
    outdated.changed_during_run.tracked = vec!["a.txt".into()];
    assert!(!is_green(&outdated));
    assert_eq!(repo.head().unwrap(), head);
}

/// A `gh` that exits non-zero with a 422 on stderr.
fn failing_gh(dir: &Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let path = dir.join("gh.cmd");
        fs::write(
            &path,
            "@echo off\r\necho HTTP 422: No commit found for SHA 1>&2\r\nexit /b 1\r\n",
        )
        .unwrap();
        path
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("gh");
        fs::write(
            &path,
            "#!/bin/sh\necho 'HTTP 422: No commit found for SHA' >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

#[test]
fn gh_failure_says_what_why_and_next() {
    let (tmp, repo) = repo_with_commit();
    git(
        &repo.root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ],
    );
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let gh = failing_gh(&bin);
    let head = repo.head().unwrap();
    let err = post_status_via(
        &repo,
        "origin",
        &head,
        &green_report(&repo, &head),
        &config(),
        gh.to_str().unwrap(),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("422"), "{err}");
    assert!(err.contains("git push"), "{err}");
    assert!(err.contains("preci signoff --post"), "{err}");
}

#[test]
fn status_goes_to_the_named_remote() {
    let (tmp, repo) = repo_with_commit();
    git(
        &repo.root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/upstream.git",
        ],
    );
    git(
        &repo.root,
        &["remote", "add", "fork", "git@github.com:me/widgets.git"],
    );
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let gh = stub_gh(&bin);
    let head = repo.head().unwrap();
    post_status_via(
        &repo,
        "fork",
        &head,
        &green_report(&repo, &head),
        &config(),
        gh.to_str().unwrap(),
    )
    .unwrap();
    let args = fs::read_to_string(bin.join("args.txt")).unwrap();
    assert!(args.contains("repos/me/widgets/statuses/"), "{args}");
}

#[test]
fn default_remote_follows_push_config() {
    let (tmp, repo) = repo_with_commit();
    // No upstream and no remotes: falls back to origin.
    assert_eq!(default_push_remote(&repo), "origin");
    let remote = tmp.path().join("fork.git");
    git(
        tmp.path(),
        &["init", "--bare", remote.to_str().unwrap(), "-b", "main"],
    );
    git(
        &repo.root,
        &["remote", "add", "fork", remote.to_str().unwrap()],
    );
    git(&repo.root, &["push", "-u", "fork", "main"]);
    assert_eq!(default_push_remote(&repo), "fork");
}

const CHILD_REPO: &str = "PRECI_SIGNOFF_CHILD_REPO";

/// Runs only as the child of `status_resolves_gh_from_path`: calls the real `post_status`
/// (which looks `gh` up on PATH) and writes the outcome next to the stub.
#[test]
fn path_resolution_child() {
    let Ok(root) = std::env::var(CHILD_REPO) else {
        return;
    };
    let repo = Repo::discover(Path::new(&root)).unwrap().unwrap();
    let head = repo.head().unwrap();
    let outcome = post_status(
        &repo,
        "origin",
        &head,
        &green_report(&repo, &head),
        &config(),
    )
    .unwrap();
    assert!(matches!(outcome, StatusOutcome::Posted), "{outcome:?}");
}

#[test]
fn status_resolves_gh_from_path() {
    let (tmp, repo) = repo_with_commit();
    git(
        &repo.root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ],
    );
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    stub_gh(&bin);
    // The workspace forbids unsafe code, so PATH is set on a child copy of this test binary
    // instead of on this process.
    let mut paths = vec![bin.clone()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "path_resolution_child", "--nocapture"])
        .env(CHILD_REPO, &repo.root)
        .env("PATH", std::env::join_paths(paths).unwrap())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let args = fs::read_to_string(bin.join("args.txt")).unwrap();
    assert!(args.contains("state=success"), "{args}");
}

#[test]
fn a_required_check_that_did_not_run_here_stops_the_mark() {
    use preci_core::report::{OffCheck, SkipReason};
    let (_tmp, repo) = repo_with_commit();
    let head = repo.head().unwrap();
    let config = |docs: &str| {
        parse_config(&format!(
            "version: 1\nchecks: {{ lint: {{ run: [lint] }}, test: {{ run: [test] }}, docs: {{ run: [docs]{docs} }} }}"
        ))
        .unwrap()
    };
    let ask = |run: &RunReport, docs: &str| why_not(&repo, run, &config(docs), &head).unwrap();
    for (reason, stops) in [
        (SkipReason::PathsUnaffected, false),
        (SkipReason::Condition, false),
        (SkipReason::RemoteOnly, true),
        (SkipReason::OsMismatch, true),
        (SkipReason::DependencyFailed, true),
    ] {
        let mut run = green_report(&repo, &head);
        run.checks.push(check("docs", CheckStatus::Skipped(reason)));
        assert_eq!(ask(&run, "").is_some(), stops, "{reason:?}");
        assert_eq!(ask(&run, ", required: false"), None, "{reason:?}");
    }
    let mut run = green_report(&repo, &head);
    assert_eq!(ask(&run, ""), Some(WhyNot::LeftOut(vec!["docs".into()])));
    assert_eq!(ask(&run, ", required: false"), None);
    run.off.push(OffCheck {
        name: "docs".into(),
        by: ".preci.yml".into(),
        reason: "r".into(),
        again: vec![],
    });
    let note = ask(&run, "").unwrap().note().unwrap();
    assert!(note.contains("docs is turned off"), "{note}");
}

#[test]
fn the_note_names_three_checks_and_says_what_to_do() {
    let not_run = |names: &[&str]| {
        let checks = names.iter().map(|n| format!("{n} only runs in hosted CI"));
        WhyNot::NotRun(checks.collect()).note().unwrap()
    };
    let one = not_run(&["docs"]);
    assert!(
        one.contains("not marked: docs only runs in hosted CI, so hosted CI is still needed for it. Give its job no skip and set `required: false` for it, or let it run here."),
        "{one}"
    );
    let many = not_run(&["a", "b", "c", "d"]);
    assert!(
        many.contains("c only runs in hosted CI and 1 more"),
        "{many}"
    );
}

#[test]
fn a_run_that_is_red_flagged_or_about_other_files_marks_nothing() {
    let (_tmp, repo) = repo_with_commit();
    let head = repo.head().unwrap();
    let ask = |run: &RunReport| why_not(&repo, run, &config(), &head).unwrap();
    assert_eq!(ask(&green_report(&repo, &head)), None, "control");

    let mut red = green_report(&repo, &head);
    red.checks.push(check("slow", CheckStatus::Failed));
    assert_eq!(ask(&red), Some(WhyNot::NotGreen));
    let mut flagged = green_report(&repo, &head);
    flagged.guard.push(GuardFlag {
        rule: GuardRule::SkipMarkerAdded,
        file: None,
        line: None,
        message: "m".into(),
    });
    assert_eq!(ask(&flagged), Some(WhyNot::NotGreen));

    for tree in [None, Some("0".repeat(40))] {
        let mut run = green_report(&repo, &head);
        run.tree = tree;
        assert_eq!(ask(&run), Some(WhyNot::OtherFiles));
        let other = signoff::other_files(&repo, &run, &head).unwrap();
        assert_eq!(other, Some(WhyNot::OtherFiles));
    }
}
