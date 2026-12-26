//! `preci add` / `preci remove` for every part, and the toggles the pipeline reads, through the
//! real binary. Everything is pointed at a throwaway config dir with `PRECI_CONFIG_DIR`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::Value;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

struct Env {
    cfg: tempfile::TempDir,
    /// A throwaway home, so nothing here reads the real `~/.claude`.
    home: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        Env {
            cfg: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn settings(&self) -> PathBuf {
        self.cfg.path().join("preci").join("settings.toml")
    }

    fn manifest(&self) -> PathBuf {
        self.cfg.path().join("preci").join("installed.json")
    }

    fn preci(&self, dir: &Path, args: &[&str]) -> std::process::Output {
        self.cmd(dir, args).output().unwrap()
    }

    fn cmd(&self, dir: &Path, args: &[&str]) -> Command {
        let mut cmd = preci_testkit::preci_command();
        cmd.args(args)
            .current_dir(dir)
            .env("PRECI_CONFIG_DIR", self.cfg.path())
            .env("PRECI_HOME", self.home.path())
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            // Never this machine's own Copilot folder.
            .env("COPILOT_HOME", self.home.path().join(".copilot"))
            .env_remove("CLAUDE_CONFIG_DIR");
        for v in AGENT_ENV {
            cmd.env_remove(v);
        }
        cmd
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn git(dir: &Path, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
}

fn quoted(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy().replace('\\', "/")).unwrap()
}

fn check_yml(extra_arg: &str) -> String {
    format!(
        "version: 1\nchecks:\n  fake:\n    run: [{}, \"--exit\", \"0\"{extra_arg}]\n",
        quoted(&fake_tool_path())
    )
}

/// `.preci.yml` is committed and then edited, which trips the protected-file guard rule.
fn flagged_repo() -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(".preci.yml", &check_yml(""));
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    fx.write(".preci.yml", &check_yml(", \"--stdout-lines\", \"1\""));
    fx
}

#[test]
fn unknown_part_lists_the_valid_ones_and_ends_with_a_command() {
    let env = Env::new();
    for verb in ["add", "remove"] {
        let out = env.preci(Path::new("."), &[verb, "bogus"]);
        assert_eq!(out.status.code(), Some(1), "{verb}: {out:?}");
        let err = text(&out.stderr);
        assert!(err.contains("`bogus`"), "{err}");
        for name in [
            "claude", "codex", "git-hook", "mcp", "signoff", "guard", "flaky", "copilot", "cursor",
            "ci", "stats", "fix", "memory",
        ] {
            assert!(err.contains(name), "{verb}: {name} missing from {err}");
        }
        let last = err.trim_end().lines().last().unwrap();
        assert!(last.contains("`preci "), "ends with a command: {err}");
    }
}

#[test]
fn signoff_add_is_idempotent_dry_runnable_and_removable() {
    let env = Env::new();
    let here = Path::new(".");

    let dry = env.preci(here, &["add", "signoff", "--dry-run"]);
    assert!(dry.status.success(), "{dry:?}");
    let out = text(&dry.stdout);
    assert!(
        out.contains("commit status") && out.contains("preci hosted"),
        "what it does, and what to use for more: {out}"
    );
    assert!(out.contains("dry run"), "{out}");
    assert!(!env.settings().exists() && !env.manifest().exists());

    let add = env.preci(here, &["add", "signoff"]);
    assert!(add.status.success(), "{add:?}");
    let out = text(&add.stdout);
    assert!(
        out.contains("honor-system"),
        "the trust note is printed: {out}"
    );
    let settings = fs::read_to_string(env.settings()).unwrap();
    assert!(
        settings.contains("[signoff]") && settings.contains("enabled = true"),
        "{settings}"
    );

    assert!(env.preci(here, &["add", "signoff"]).status.success());
    assert_eq!(fs::read_to_string(env.settings()).unwrap(), settings);

    let rm = env.preci(here, &["remove", "signoff"]);
    assert!(rm.status.success(), "{rm:?}");
    assert!(!env.settings().exists(), "the file preci created is gone");
}

#[test]
fn guard_and_flaky_are_on_by_default_and_toggle_through_the_manifest() {
    for part in ["guard", "flaky"] {
        let env = Env::new();
        let here = Path::new(".");
        let seed = "# mine\n[other]\nx = 1\n";
        fs::create_dir_all(env.settings().parent().unwrap()).unwrap();
        fs::write(env.settings(), seed).unwrap();

        // Already on: nothing to do, and it says so.
        let on = env.preci(here, &["add", part]);
        assert!(on.status.success(), "{on:?}");
        assert!(text(&on.stdout).contains("already on"), "{on:?}");
        assert_eq!(fs::read_to_string(env.settings()).unwrap(), seed);

        let dry = env.preci(here, &["remove", part, "--dry-run"]);
        assert!(dry.status.success(), "{dry:?}");
        assert_eq!(fs::read_to_string(env.settings()).unwrap(), seed);

        let off = env.preci(here, &["remove", part]);
        assert!(off.status.success(), "{off:?}");
        let now = fs::read_to_string(env.settings()).unwrap();
        assert!(
            now.contains(&format!("[{part}]")) && now.contains("enabled = false"),
            "{now}"
        );
        assert!(
            text(&off.stdout).contains(&format!("preci add {part}")),
            "{off:?}"
        );
        // Idempotent.
        assert!(env.preci(here, &["remove", part]).status.success());
        assert_eq!(fs::read_to_string(env.settings()).unwrap(), now);

        let dry = env.preci(here, &["add", part, "--dry-run"]);
        assert!(dry.status.success(), "{dry:?}");
        assert_eq!(fs::read_to_string(env.settings()).unwrap(), now);

        let back = env.preci(here, &["add", part]);
        assert!(back.status.success(), "{back:?}");
        assert_eq!(fs::read_to_string(env.settings()).unwrap(), seed);
    }
}

/// The report has to say whether files were edited, for the day the guard is on again.
#[test]
fn guard_off_asks_git_once_about_edited_files() {
    let env = Env::new();
    let fx = flagged_repo();
    let dir = fx.dir.path();
    let asked = || {
        let trace = env.home.path().join("trace");
        let mut cmd = env.cmd(dir, &["run", "--json"]);
        let out = cmd.env("GIT_TRACE", &trace).output().unwrap();
        let report: Value = preci_testkit::json_of(&out);
        assert_eq!(report["open_changes"]["edited"], true, "{report}");
        let said = fs::read_to_string(&trace).unwrap();
        fs::remove_file(&trace).unwrap();
        let ask = |line: &&str| {
            line.contains("built-in: git hash-object") && line.contains("--no-filters")
        };
        said.lines().filter(ask).count()
    };
    assert_eq!(asked(), 1);
    assert!(env.preci(dir, &["remove", "guard"]).status.success());
    assert_eq!(asked(), 1);
}

#[test]
fn guard_off_stops_the_guard_in_the_pipeline() {
    let env = Env::new();
    let fx = flagged_repo();
    let dir = fx.dir.path();

    let run = env.preci(dir, &["run", "--json"]);
    assert_eq!(run.status.code(), Some(2), "{run:?}");

    assert!(env.preci(dir, &["remove", "guard"]).status.success());
    let run = env.preci(dir, &["run", "--json"]);
    assert_eq!(run.status.code(), Some(0), "{run:?} {}", text(&run.stderr));
    let report: Value = preci_testkit::json_of(&run);
    assert!(report["guard"].as_array().unwrap().is_empty(), "{report}");

    assert!(env.preci(dir, &["add", "guard"]).status.success());
    let run = env.preci(dir, &["run", "--json"]);
    assert_eq!(run.status.code(), Some(2), "{run:?}");
}

fn index_has_history_table(fx: &FixtureRepo) -> bool {
    let db = fx.repo.common_dir.join("preci").join("index.db");
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("the run made an index");
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'history'",
        [],
        |r| r.get::<_, i64>(0),
    )
    .unwrap()
        > 0
}

#[test]
fn flaky_off_writes_no_history() {
    let env = Env::new();
    let fx = fixture("empty");
    fx.write(".preci.yml", &check_yml(""));
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    let dir = fx.dir.path();

    assert!(env.preci(dir, &["remove", "flaky"]).status.success());
    let run = env.preci(dir, &["run"]);
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert!(!index_has_history_table(&fx), "flaky off: no history table");

    assert!(env.preci(dir, &["add", "flaky"]).status.success());
    let run = env.preci(dir, &["run"]);
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert!(index_has_history_table(&fx), "flaky on: history is kept");

    let dry = env.preci(dir, &["remove", "flaky", "--dry-run"]);
    assert!(text(&dry.stdout).contains("history"), "{dry:?}");
    assert!(index_has_history_table(&fx), "a dry run deletes nothing");
    let off = env.preci(dir, &["remove", "flaky"]);
    assert!(text(&off.stdout).contains("history"), "{off:?}");
    assert!(!index_has_history_table(&fx), "removed with what it kept");
    let digest = env.preci(dir, &["digest"]);
    assert_eq!(digest.status.code(), Some(0), "the runs stay: {digest:?}");
}

fn stub_claude(dir: &Path) {
    #[cfg(windows)]
    fs::write(
        dir.join("claude.cmd"),
        "@echo off\r\necho %* >> \"%~dp0claude-calls.txt\"\r\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        let path = dir.join("claude");
        preci_testkit::write_program(
            &path,
            "#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/claude-calls.txt\"\n",
        );
    }
}

fn path_with(dir: &Path) -> std::ffi::OsString {
    let mut paths = vec![dir.to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    std::env::join_paths(paths).unwrap()
}

#[test]
fn mcp_add_registers_only_the_server_and_remove_undoes_it() {
    let env = Env::new();
    let bin = tempfile::tempdir().unwrap();
    stub_claude(bin.path());
    let codex_home = tempfile::tempdir().unwrap();
    let config = codex_home.path().join("config.toml");
    let original = "model = \"gpt-5\"\n";
    fs::write(&config, original).unwrap();
    let here = Path::new(".");
    let go = |args: &[&str]| {
        let mut cmd = env.cmd(here, args);
        cmd.env("PATH", path_with(bin.path()))
            .env("CODEX_HOME", codex_home.path());
        cmd.output().unwrap()
    };

    let dry = go(&["add", "mcp", "--dry-run"]);
    assert!(dry.status.success(), "{dry:?}");
    assert!(text(&dry.stdout).contains("mcp_servers.preci"), "{dry:?}");
    assert!(!bin.path().join("claude-calls.txt").exists());
    assert_eq!(fs::read_to_string(&config).unwrap(), original);

    let add = go(&["add", "mcp"]);
    assert!(add.status.success(), "{add:?} {}", text(&add.stderr));
    let calls = fs::read_to_string(bin.path().join("claude-calls.txt")).unwrap();
    assert!(
        calls.contains("mcp add") && calls.contains("preci"),
        "{calls}"
    );
    let toml = fs::read_to_string(&config).unwrap();
    assert!(toml.contains("[mcp_servers.preci]"), "{toml}");
    assert!(
        !codex_home.path().join("hooks.json").exists(),
        "MCP only: no hooks"
    );

    let rm = go(&["remove", "mcp"]);
    assert!(rm.status.success(), "{rm:?}");
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    let calls = fs::read_to_string(bin.path().join("claude-calls.txt")).unwrap();
    assert!(calls.contains("mcp remove preci"), "{calls}");
}

#[test]
fn a_broken_settings_file_is_reported_not_silently_reset() {
    let env = Env::new();
    let fx = fixture("empty");
    fx.write(".preci.yml", &check_yml(""));
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    fs::create_dir_all(env.settings().parent().unwrap()).unwrap();
    fs::write(env.settings(), "guard = [broken").unwrap();

    let status = env.preci(fx.dir.path(), &["status"]);
    let out = text(&status.stdout);
    assert!(
        out.contains("settings:") && out.contains("settings.toml"),
        "{out}"
    );
    assert!(out.contains("preci doctor"), "{out}");
    let run = env.preci(fx.dir.path(), &["run"]);
    assert_eq!(run.status.code(), Some(0), "defaults apply: {run:?}");
    assert!(
        text(&run.stderr).contains("settings file"),
        "the run says so: {run:?}"
    );
}

// ---- Copilot CLI and Cursor hooks -------------------------------------------------------

/// A repo whose one check exits `code`, committed.
fn checked_repo(code: u8) -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nchecks:\n  fake:\n    run: [{}, \"--exit\", \"{code}\"]\n",
            quoted(&fake_tool_path())
        ),
    );
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    fx
}

/// Run `preci hook <args>` with `stdin`; returns the exit code and stdout.
fn hook(env: &Env, dir: &Path, args: &[&str], stdin: &str, panic: bool) -> (i32, String) {
    use std::io::Write;
    let mut cmd = env.cmd(dir, args);
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if panic {
        cmd.env("PRECI_FORCE_PANIC", "1");
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (out.status.code().unwrap_or(-1), text(&out.stdout))
}

const COPILOT_PRE: [&str; 3] = ["hook", "copilot", "pre-tool-use"];
const CURSOR_PRE: [&str; 3] = ["hook", "cursor", "before-shell-execution"];
const CLAUDE_PRE: [&str; 3] = ["hook", "claude", "pre-tool-use"];

fn claude_shaped(dir: &Path, command: &str) -> String {
    serde_json::json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": dir})
        .to_string()
}

fn cursor_shaped(dir: &Path, command: &str) -> String {
    serde_json::json!({"command": command, "cwd": "", "workspace_roots": [dir]}).to_string()
}

#[test]
fn copilot_hook_denies_a_failing_push_and_never_exits_non_zero() {
    let env = Env::new();
    let fx = checked_repo(1);
    let dir = fx.dir.path();
    let push = claude_shaped(dir, "git push");

    let (code, out) = hook(&env, dir, &COPILOT_PRE, &push, false);
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["permissionDecision"], "deny", "{out}");

    let quiet = hook(&env, dir, &COPILOT_PRE, &claude_shaped(dir, "ls"), false);
    assert_eq!(quiet, (0, String::new()));
    let crashed = hook(&env, dir, &COPILOT_PRE, &push, true);
    assert_eq!(crashed.0, 0);
    let v: Value = serde_json::from_str(&crashed.1).unwrap();
    assert_eq!(v["permissionDecision"], "deny", "{v}");

    fx.write("new.txt", "change\n");
    let (code, out) = hook(&env, dir, &["hook", "copilot", "stop"], &push, false);
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["decision"], "block", "{out}");
}

#[test]
fn cursor_hook_always_prints_a_permission() {
    let env = Env::new();
    let fx = checked_repo(1);
    let dir = fx.dir.path();
    let push = cursor_shaped(dir, "git push");
    for (stdin, panic, expected) in [
        (push.as_str(), false, "deny"),
        (&cursor_shaped(dir, "git status"), false, "allow"),
        ("not json", false, "allow"),
        (push.as_str(), true, "deny"),
    ] {
        let (code, out) = hook(&env, dir, &CURSOR_PRE, stdin, panic);
        assert_eq!(code, 0, "{stdin}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["permission"], expected, "{stdin}: {out}");
    }
}

#[test]
fn cursor_with_claude_hooks_runs_once() {
    let env = Env::new();
    let fx = checked_repo(0);
    let dir = fx.dir.path();

    // Cursor also loads Claude Code's hooks, so one push reaches preci twice.
    let claude = hook(
        &env,
        dir,
        &CLAUDE_PRE,
        &claude_shaped(dir, "git push"),
        false,
    );
    assert_eq!(claude.0, 0);
    let (code, out) = hook(
        &env,
        dir,
        &CURSOR_PRE,
        &cursor_shaped(dir, "git push"),
        false,
    );
    assert_eq!(code, 0);
    assert!(out.contains("allow"), "{out}");

    // The check ran once: the second run reused its pass.
    let statuses: Vec<String> = fs::read_dir(fx.repo.common_dir.join("preci").join("runs"))
        .unwrap()
        .map(|run| {
            let report = run.unwrap().path().join("report.json");
            let v: Value = serde_json::from_slice(&fs::read(report).unwrap()).unwrap();
            v["checks"][0]["status"].to_string()
        })
        .collect();
    assert_eq!(statuses.len(), 2, "{statuses:?}");
    assert_eq!(
        statuses.iter().filter(|s| s.contains("cached")).count(),
        1,
        "{statuses:?}"
    );
}
