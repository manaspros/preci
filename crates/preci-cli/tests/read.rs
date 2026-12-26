//! End-to-end tests for the read commands: digest, search, log, history, status, explain.

use std::path::{Path, PathBuf};

use assert_cmd::Command as Cmd;
use preci_agents::{Edit, EditKind, Manifest, ManifestEntry};
use preci_core::config::CheckKind;
use preci_core::paths::PreciPaths;
use preci_core::report::{
    CheckResult, CheckStatus, Compliance, Failure, Novelty, RunId, RunReport,
};
use preci_flaky::History;
use preci_index::Index;
use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::Value;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

fn git(dir: &Path, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn quoted(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap()
}

/// A 300-line log. `expired token` is on every 10th line from line 7.
fn log_text() -> String {
    (1..=300)
        .map(|i| {
            if i % 10 == 7 {
                format!("line {i}: AssertionError: expired token was accepted\n")
            } else {
                format!("line {i}: ok\n")
            }
        })
        .collect()
}

struct Env {
    fx: FixtureRepo,
    config: tempfile::TempDir,
    _logs: tempfile::TempDir,
}

/// A repo whose only check prints [`log_text`] and fails, so one failed run is on disk.
fn failed_run() -> Env {
    let logs = tempfile::tempdir().unwrap();
    let log = logs.path().join("out.log");
    std::fs::write(&log, log_text()).unwrap();
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nchecks:\n  unit:\n    run: [{}, \"--exit\", \"1\", \"--stdout-file\", {}]\n",
            quoted(&fake_tool_path()),
            quoted(&log)
        ),
    );
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    let env = Env {
        fx,
        config: tempfile::tempdir().unwrap(),
        _logs: logs,
    };
    preci(&env).arg("run").assert().code(1);
    env
}

fn preci(env: &Env) -> Cmd {
    preci_in(env.fx.dir.path(), env.config.path())
}

fn preci_in(dir: &Path, config: &Path) -> Cmd {
    let mut cmd = Cmd::from_std(preci_testkit::preci_command());
    cmd.current_dir(dir).env("PRECI_CONFIG_DIR", config);
    for v in AGENT_ENV {
        cmd.env_remove(v);
    }
    cmd
}

fn stdout(a: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&a.get_output().stdout).into_owned()
}

fn stderr(a: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&a.get_output().stderr).into_owned()
}

fn json_of(env: &Env, args: &[&str]) -> Value {
    let out = preci(env).args(args).assert().success();
    let text = stdout(&out);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{args:?} is not JSON ({e}): {text}"))
}

fn latest_run_id(env: &Env) -> String {
    let report = json_of(env, &["digest", "--json"]);
    report["id"].as_str().unwrap().to_string()
}

#[test]
fn search_after_failed_run() {
    let env = failed_run();
    let out = preci(&env)
        .args(["search", "expired token"])
        .assert()
        .success();
    let text = stdout(&out);
    let hits: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!hits.is_empty(), "no hits: {text:?}");
    assert!(hits.len() <= 5, "at most 5 hits by default: {text:?}");
    assert!(hits[0].contains("expired token"), "{text:?}");

    let json = json_of(&env, &["search", "expired token", "--json"]);
    let arr = json.as_array().expect("an array");
    assert!(!arr.is_empty() && arr.len() <= 5, "{json}");
    assert!(
        arr[0]["snippet"]
            .as_str()
            .unwrap()
            .contains("expired token")
    );
    assert_eq!(arr[0]["check"], "unit");
}

#[test]
fn search_filters_by_check_and_says_when_nothing_matches() {
    let env = failed_run();
    let out = preci(&env)
        .args(["search", "no such phrase anywhere"])
        .assert()
        .success();
    assert!(stdout(&out).contains("no matches"), "{}", stdout(&out));
    assert!(stdout(&out).contains("`preci"), "{}", stdout(&out));
    let json = json_of(
        &env,
        &["search", "expired token", "--check", "other", "--json"],
    );
    assert_eq!(json.as_array().unwrap().len(), 0, "{json}");
}

#[test]
fn log_lines_bounded() {
    let env = failed_run();
    let id = latest_run_id(&env);

    let out = preci(&env)
        .args(["log", &id, "unit", "--lines", "2-4"])
        .assert()
        .success();
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text:?}");
    assert!(lines[0].contains("line 2:"), "{text:?}");
    assert!(lines[2].contains("line 4:"), "{text:?}");

    // A huge range is cut to 200 lines.
    let out = preci(&env)
        .args(["log", &id, "unit", "--lines", "1-300"])
        .assert()
        .success();
    assert_eq!(stdout(&out).lines().count(), 200);

    let json = json_of(&env, &["log", &id, "unit", "--lines", "5-6", "--json"]);
    assert_eq!(json["from"], 5);
    assert_eq!(json["to"], 6);
    assert!(json["text"].as_str().unwrap().contains("line 5:"));
}

#[test]
fn log_errors_say_what_to_do() {
    let env = failed_run();
    let id = latest_run_id(&env);
    let out = preci(&env).args(["log", &id, "nope"]).assert().failure();
    let err = stderr(&out);
    assert!(err.contains("unit"), "should list the checks: {err}");
    assert!(
        err.trim_end().ends_with('.') && err.contains("`preci digest"),
        "{err}"
    );
    let out = preci(&env)
        .args(["log", &id, "unit", "--lines", "9-2"])
        .assert()
        .failure();
    assert!(stderr(&out).contains("--lines"), "{}", stderr(&out));
}

#[test]
fn digest_prints_latest_and_named_runs() {
    let env = failed_run();
    let id = latest_run_id(&env);
    let out = preci(&env).args(["digest", "--agent"]).assert().success();
    let text = stdout(&out);
    assert!(text.starts_with("preci ✗"), "{text:?}");
    assert!(text.contains(&id), "{text:?}");
    let named = preci(&env)
        .args(["digest", &id, "--agent"])
        .assert()
        .success();
    assert_eq!(stdout(&named), text);
    // Piped output is the agent digest too.
    let piped = preci(&env).args(["digest"]).assert().success();
    assert_eq!(stdout(&piped), text);
}

#[test]
fn digest_errors_say_what_to_do() {
    let env = failed_run();
    let out = preci(&env)
        .args(["digest", "r_00000000"])
        .assert()
        .failure();
    let err = stderr(&out);
    assert!(err.contains("r_00000000"), "{err}");
    assert!(err.contains("`preci digest`"), "{err}");

    let fresh = fixture("empty");
    let cfg = tempfile::tempdir().unwrap();
    let out = preci_in(fresh.dir.path(), cfg.path())
        .arg("digest")
        .assert()
        .failure();
    assert!(stderr(&out).contains("`preci run`"), "{}", stderr(&out));

    let dir = tempfile::tempdir().unwrap();
    let out = preci_in(dir.path(), cfg.path())
        .arg("digest")
        .assert()
        .code(0);
    assert!(stdout(&out).contains("not a git repository"));
}

#[test]
fn explain_guard_rule() {
    let env = failed_run();
    let out = preci(&env)
        .args(["explain", "skip-marker-added"])
        .assert()
        .success();
    let text = stdout(&out);
    assert!(text.contains(".skip"), "{text}");
    ends_with_a_working_next_command(&env, &text);
    for rule in [
        "skip-marker-added",
        "test-count-drop",
        "test-file-deleted",
        "assertions-reduced",
        "protected-file-edited",
        "suppression-added",
    ] {
        let out = preci(&env).args(["explain", rule]).assert().success();
        // The run flagged nothing, and `preci approve` takes a run, never a bare rule.
        let text = stdout(&out);
        assert!(text.contains("nothing to approve"), "{rule}: {text}");
        ends_with_a_working_next_command(&env, &text);
    }
}

#[test]
fn explain_setup_says_why_it_runs_again() {
    let env = failed_run();
    let out = preci(&env).args(["explain", "setup"]).assert().success();
    let text = stdout(&out);
    assert!(text.contains("A signed run installs again"), "{text}");
}

/// A run without guard flags cannot be approved, so `explain` must not offer it; what it offers
/// instead comes last and works when it is typed as printed.
fn ends_with_a_working_next_command(env: &Env, text: &str) {
    assert!(!text.contains("preci approve"), "{text}");
    let (_, next) = text.trim_end().rsplit_once("Next: preci ").expect(text);
    assert!(!next.contains('\n'), "the command is not last: {text}");
    preci(env).args(next.split(' ')).assert().success();
}

#[test]
fn explain_offers_a_runnable_approve_command_for_a_run_with_guard_flags() {
    let env = failed_run();
    // Editing `.preci.yml` is a guard flag, and `mode: block` makes it block.
    let yml = env.fx.dir.path().join(".preci.yml");
    let edited = std::fs::read_to_string(&yml).unwrap() + "triggers: [push]\n";
    std::fs::write(&yml, edited).unwrap();
    preci(&env).arg("run").assert().code(2);
    let id = latest_run_id(&env);
    let one_rule = format!("{id}:protected-file-edited");
    for (what, spec) in [
        (id.as_str(), &id),
        ("unit", &id),
        ("protected-file-edited", &one_rule),
    ] {
        let text = stdout(&preci(&env).args(["explain", what]).assert().success());
        let (_, command) = text
            .trim_end()
            .rsplit_once("To override (humans only): preci ")
            .expect(&text);
        assert_eq!(command, format!("approve {spec}"), "{text}");
        // Without a terminal a valid run gets as far as asking for a human.
        let out = preci(&env).args(command.split(' ')).assert().failure();
        assert!(
            stderr(&out).contains("needs a person's yes"),
            "{}",
            stderr(&out)
        );
    }
}

#[test]
fn explain_run_and_check() {
    let env = failed_run();
    let id = latest_run_id(&env);
    let out = preci(&env).args(["explain", &id]).assert().success();
    let text = stdout(&out);
    assert!(text.contains(&id) && text.contains("unit"), "{text}");
    assert!(text.contains("Next: preci log"), "{text}");
    ends_with_a_working_next_command(&env, &text);

    let out = preci(&env).args(["explain", "unit"]).assert().success();
    let text = stdout(&out);
    assert!(text.contains("unit") && text.contains("failed"), "{text}");
    assert!(text.contains("Next: preci log"), "{text}");
    assert!(!text.contains("BaseFailing ("), "{text}");
    ends_with_a_working_next_command(&env, &text);

    let out = preci(&env)
        .args(["explain", "no-such-thing"])
        .assert()
        .failure();
    let err = stderr(&out);
    assert!(
        err.contains("no-such-thing") && err.contains("`preci"),
        "{err}"
    );
}

fn fake_manifest(config: &Path) {
    let manifest = Manifest {
        entries: vec![
            ManifestEntry {
                part: "claude-hooks".into(),
                edit: Edit {
                    file: PathBuf::from("settings.json"),
                    kind: EditKind::WriteFile {
                        contents: "{}".into(),
                    },
                    preci_id: "claude.pretooluse".into(),
                },
                before_sha256: None,
                original_bytes_path: None,
                after_sha256: None,
                made_folders: None,
            },
            ManifestEntry {
                part: "codex-mcp".into(),
                edit: Edit {
                    file: PathBuf::from("config.toml"),
                    kind: EditKind::WriteFile {
                        contents: String::new(),
                    },
                    preci_id: "codex.mcp".into(),
                },
                before_sha256: None,
                original_bytes_path: None,
                after_sha256: None,
                made_folders: None,
            },
        ],
    };
    manifest.save(config).unwrap();
}

#[test]
fn status_lists_parts() {
    let env = failed_run();
    fake_manifest(env.config.path());
    let out = preci(&env).arg("status").assert().success();
    let text = stdout(&out);
    assert!(text.contains("claude-hooks"), "{text}");
    assert!(text.contains("codex-mcp"), "{text}");
    assert!(text.contains("mode"), "{text}");
    assert!(text.contains("block"), "{text}");
    assert!(text.contains("mode: block"), "{text}");
    // That word is for people with an org.
    assert!(!text.contains("compliance"), "{text}");
    assert!(text.contains("failed"), "{text}");
    assert!(text.contains("next: run `preci digest`"), "{text}");

    let json = json_of(&env, &["status", "--json"]);
    let parts: Vec<&str> = json["parts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["part"].as_str().unwrap())
        .collect();
    assert_eq!(parts, ["claude-hooks", "codex-mcp"]);
    assert_eq!(json["last_run"]["compliance"], "compliant");
    assert_eq!(json["mode"], "block");
}

#[test]
fn status_with_nothing_installed_and_no_runs() {
    let fresh = fixture("empty");
    let cfg = tempfile::tempdir().unwrap();
    let out = preci_in(fresh.dir.path(), cfg.path())
        .arg("status")
        .assert()
        .success();
    let text = stdout(&out);
    assert!(text.contains("nothing installed"), "{text}");
    assert!(text.contains("`preci setup`"), "{text}");
    assert!(text.contains("no runs yet"), "{text}");
}

/// A report with one failing test, stored in the repo's index and history.
fn seed_history(env: &Env) -> String {
    let paths = PreciPaths::for_repo(&env.fx.repo);
    let index = Index::open(&paths.index_db).unwrap();
    let history = History::open(&paths.index_db).unwrap();
    let test_id = "auth › rejects an expired token";
    let fp = "fp-expired-token";
    for (n, passed) in [(1u8, false), (2, true), (3, false)] {
        history
            .record(fp, "input-a", &format!("c{n}"), passed)
            .unwrap();
    }
    let log = env.fx.dir.path().join("seed.log");
    std::fs::write(&log, "x\n").unwrap();
    for n in 1..=2u8 {
        let report = RunReport {
            id: RunId(format!("r_0000000{n}")),
            commit: format!("c{n}"),
            base: None,
            started_at: format!("2030-01-0{n}T00:00:00Z"),
            duration_ms: 10,
            checks: vec![CheckResult {
                name: "unit".into(),
                status: CheckStatus::Failed,
                duration_ms: 10,
                exit_code: Some(1),
                log_path: log.clone(),
                failures: vec![Failure {
                    check: "unit".into(),
                    kind: CheckKind::Test,
                    test_id: Some(test_id.into()),
                    file: None,
                    line: None,
                    message: "expired token accepted".into(),
                    detail: None,
                    log_lines: None,
                    novelty: Novelty::Flaky,
                    fingerprint: fp.into(),
                }],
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
            }],
            guard: vec![],
            compliance: Compliance::Compliant,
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
        };
        index.ingest(&report, false).unwrap();
    }
    test_id.to_string()
}

#[test]
fn history_of_a_test() {
    let env = failed_run();
    let test_id = seed_history(&env);
    let out = preci(&env).args(["history", &test_id]).assert().success();
    let text = stdout(&out);
    assert!(
        text.contains("r_00000001") && text.contains("r_00000002"),
        "{text}"
    );
    assert!(text.to_lowercase().contains("flaky"), "{text}");

    let json = json_of(&env, &["history", &test_id, "--json"]);
    assert_eq!(json["test_id"], test_id.as_str());
    assert_eq!(json["flaky"], true);
    assert_eq!(json["passes"], 1);
    assert_eq!(json["failures"], 2);
    assert_eq!(json["runs"].as_array().unwrap().len(), 2);

    let out = preci(&env)
        .args(["history", "no such test"])
        .assert()
        .failure();
    assert!(stderr(&out).contains("`preci search"), "{}", stderr(&out));
}

#[test]
fn json_outputs_parse() {
    let env = failed_run();
    fake_manifest(env.config.path());
    let id = latest_run_id(&env);
    let test_id = seed_history(&env);
    for args in [
        vec!["digest", "--json"],
        vec!["digest", id.as_str(), "--json"],
        vec!["search", "expired token", "--json"],
        vec!["search", "zzzz-not-there", "--json"],
        vec!["log", id.as_str(), "unit", "--lines", "1-3", "--json"],
        vec!["history", test_id.as_str(), "--json"],
        vec!["status", "--json"],
        vec!["explain", "skip-marker-added", "--json"],
        vec!["explain", id.as_str(), "--json"],
        vec!["explain", "unit", "--json"],
    ] {
        let v = json_of(&env, &args);
        assert!(v.is_object() || v.is_array(), "{args:?}");
    }
    let explain = json_of(&env, &["explain", "skip-marker-added", "--json"]);
    assert!(explain["override"].is_null(), "{explain}");
}

#[test]
fn json_outside_a_repo_is_an_error_object() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = tempfile::tempdir().unwrap();
    for args in [
        vec!["digest", "--json"],
        vec!["search", "x", "--json"],
        vec!["log", "r_00000000", "unit", "--json"],
        vec!["history", "t", "--json"],
        vec!["explain", "unit", "--json"],
    ] {
        let out = preci_in(dir.path(), cfg.path())
            .args(&args)
            .assert()
            .code(0);
        let v: Value = serde_json::from_str(&stdout(&out))
            .unwrap_or_else(|e| panic!("{args:?} not JSON ({e}): {}", stdout(&out)));
        assert_eq!(v["error"], "not_a_repo", "{args:?}");
        assert_eq!(v["next"], "preci init", "{args:?}");
    }
    // These two work outside a repo and still answer in JSON.
    for args in [
        vec!["status", "--json"],
        vec!["explain", "skip-marker-added", "--json"],
    ] {
        let out = preci_in(dir.path(), cfg.path())
            .args(&args)
            .assert()
            .code(0);
        let v: Value = serde_json::from_str(&stdout(&out)).unwrap();
        assert!(v.is_object(), "{args:?}");
    }
}

#[test]
fn status_reports_a_corrupt_index() {
    let env = failed_run();
    let paths = PreciPaths::for_repo(&env.fx.repo);
    std::fs::write(&paths.index_db, "this is not a database").unwrap();
    let out = preci(&env).arg("status").assert().success();
    let text = stdout(&out);
    assert!(!text.contains("no runs yet"), "{text}");
    assert!(text.contains("could not read the run index"), "{text}");
    assert!(text.contains("next: run `preci doctor`"), "{text}");
}

#[test]
fn status_shows_automatic_mode_without_a_yml() {
    let fresh = fixture("empty");
    let cfg = tempfile::tempdir().unwrap();
    let out = preci_in(fresh.dir.path(), cfg.path())
        .arg("status")
        .assert()
        .success();
    assert!(
        stdout(&out).contains("mode: block (checks detected automatically)\n  guard: warn"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn status_and_explain_use_the_singular_for_one_check() {
    let env = failed_run();
    let status = stdout(&preci(&env).arg("status").assert().success());
    assert!(
        status.contains("(1 of 1 check failed, 0 guard flags)"),
        "{status}"
    );
    let id = latest_run_id(&env);
    let explain = stdout(&preci(&env).args(["explain", &id]).assert().success());
    assert!(explain.contains("1 of 1 check failed: unit."), "{explain}");
}
