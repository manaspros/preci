//! `preci run --all`, and `--only` for a check whose `paths` didn't change.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use serde_json::{Value, json};
use tempfile::TempDir;

/// On the branch only `api/` changed. `ok.local` is ignored, and `web` needs it.
const CONFIG: &str = "version: 1\nchecks:\n  build:\n    run: [git, --version]\n    paths: [\"web/**\"]\n  web:\n    run: [git, hash-object, ok.local]\n    paths: [\"web/**\"]\n    depends_on: [build]\n  api:\n    run: [git, --version]\n    paths: [\"api/**\"]\n  hosted:\n    run: [git, --version]\n    where: remote\n";

fn git(dir: &Path, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// A branch off `main` with one commit, which writes `changed`.
fn repo_changing(config: &str, changed: &str) -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(".preci.yml", config);
    fx.write(".gitignore", "*.local\n");
    fx.write("ok.local", "x\n");
    fx.write("web/a.txt", "a\n");
    fx.write("api/b.txt", "b\n");
    let dir = fx.dir.path();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "checks"]);
    git(dir, &["branch", "-M", "main"]);
    git(dir, &["checkout", "-q", "-b", "feat"]);
    fx.write(changed, "changed\n");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "change"]);
    fx
}

fn repo() -> FixtureRepo {
    repo_changing(CONFIG, "api/b.txt")
}

fn preci(fx: &FixtureRepo, args: &[&str]) -> Command {
    let mut cmd = preci_testkit::preci_command();
    cmd.args(args).current_dir(fx.dir.path());
    for v in [
        "CLAUDECODE",
        "CODEX_SANDBOX",
        "CURSOR_AGENT",
        "COPILOT_AGENT",
        "PRECI_HUMAN",
    ] {
        cmd.env_remove(v);
    }
    cmd
}

fn run(fx: &FixtureRepo, args: &[&str]) -> Output {
    preci(fx, &[&["run"], args].concat()).output().unwrap()
}

fn report(fx: &FixtureRepo, args: &[&str]) -> Value {
    let out = run(fx, &[args, &["--json"]].concat());
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

/// The newest report on disk.
fn newest(fx: &FixtureRepo) -> Value {
    let runs = fx.repo.common_dir.join("preci").join("runs");
    let newest = std::fs::read_dir(runs)
        .unwrap()
        .filter_map(|e| Some(e.ok()?.path().join("report.json")))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .max()
        .unwrap();
    serde_json::from_slice(&std::fs::read(newest.1).unwrap()).unwrap()
}

/// `name=status` of each check, `name=reason` for a skipped one.
fn statuses(report: &Value) -> Vec<String> {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let status = c["status"]
                .as_str()
                .or_else(|| c["status"]["skipped"].as_str());
            format!("{}={}", c["name"].as_str().unwrap(), status.unwrap())
        })
        .collect()
}

const DUE: [&str; 4] = [
    "build=paths_unaffected",
    "web=paths_unaffected",
    "api=passed",
    "hosted=remote_only",
];
const ALL: [&str; 4] = [
    "build=passed",
    "web=passed",
    "api=passed",
    "hosted=remote_only",
];

#[test]
fn all_runs_the_checks_whose_paths_did_not_change_too() {
    let fx = repo();
    let plain = report(&fx, &[]);
    assert_eq!(statuses(&plain), DUE, "control");
    // The usual way is not written, so that an old report reads and writes back as it was.
    assert_eq!(plain["checks_chosen"], Value::Null);

    let all = report(&fx, &["--all"]);
    // `api` passed with these files just now, and a check for hosted CI never runs here.
    let want = [
        "build=passed",
        "web=passed",
        "api=cached",
        "hosted=remote_only",
    ];
    assert_eq!(statuses(&all), want);
    assert_eq!(all["checks_chosen"], "all");
    assert_eq!(all["partial"], Value::Null);
}

#[test]
fn all_with_fresh_takes_no_saved_pass() {
    let fx = repo();
    assert_eq!(statuses(&report(&fx, &["--all"])), ALL);
    std::fs::remove_file(fx.dir.path().join("ok.local")).unwrap();
    let saved = statuses(&report(&fx, &["--all"]));
    assert_eq!(saved[1], "web=cached", "control: not noticed");
    let fresh = run(&fx, &["--all", "--fresh", "--json"]);
    assert_eq!(fresh.status.code(), Some(1), "{fresh:?}");
}

#[test]
fn a_check_named_with_only_runs_when_its_paths_did_not_change() {
    let fx = repo();
    let one = report(&fx, &["--only", "web"]);
    // What it depends on is not added: that is as it was.
    assert_eq!(statuses(&one), ["web=passed"]);
    assert_eq!(one["checks_chosen"], "named");
    let two = report(&fx, &["--only", "web,build"]);
    assert_eq!(statuses(&two), ["build=passed", "web=cached"]);
}

#[test]
fn all_and_only_together_are_an_error_that_says_which_to_use() {
    let fx = repo();
    for args in [
        &["--all", "--only", "web"][..],
        &["--all", "--only", "web", "--detach"][..],
    ] {
        let out = run(&fx, args);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            text.trim_end(),
            "preci: `--all` runs every check and `--only` runs just the ones you name, so use one of the two. For every check, run `preci run --all`.",
        );
        assert!(out.stdout.is_empty(), "{out:?}");
    }
}

#[test]
fn a_person_is_told_how_many_were_left_out_and_how_to_run_them() {
    let fx = repo();
    let out = preci(&fx, &["run"])
        .env("PRECI_HUMAN", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    // The output of a test is no terminal, so this is what `PRECI_HUMAN` shows.
    let text = String::from_utf8_lossy(&out.stdout);
    let line =
        "- 2 checks left out, none of their `paths` changed. `preci run --all` runs every check.";
    assert!(text.lines().any(|l| l == line), "{text}");
    assert_eq!(text.matches("preci run --all").count(), 1, "{text}");
}

#[test]
fn when_nothing_at_all_was_due_it_says_that() {
    let local = CONFIG.split("  hosted:").next().unwrap();
    let fx = repo_changing(local, "docs.txt");
    let out = preci(&fx, &["run"])
        .env("PRECI_HUMAN", "1")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let due = "nothing needed to run, no changed file matches the `paths` of 3 checks";
    assert!(text.contains(due), "{text}");
    assert!(
        text.contains("3 checks left out, none of their `paths` changed."),
        "{text}"
    );
}

#[test]
fn an_agent_hears_it_too_and_that_the_change_does_not_need_them() {
    let fx = repo();
    let out = run(&fx, &["--agent"]);
    let text = String::from_utf8_lossy(&out.stdout);
    let line = "2 checks left out: their `paths` didn't change, so this change doesn't need them (`preci run --all` runs every check).";
    assert!(text.lines().any(|l| l == line), "{text}");
    let all = run(&fx, &["--all", "--agent"]);
    let text = String::from_utf8_lossy(&all.stdout);
    assert!(!text.contains("left out"), "{text}");
}

#[test]
fn the_push_check_still_runs_only_what_the_change_needs() {
    let fx = repo();
    assert_eq!(statuses(&report(&fx, &["--for-push"])), DUE);
}

#[test]
fn all_holds_for_runs_in_the_background() {
    let fx = repo();
    let out = run(&fx, &["--all", "--detach"]);
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let waited = preci(&fx, &["wait", &id, "--timeout", "2m"])
        .output()
        .unwrap();
    assert!(waited.status.success(), "{waited:?}");
    assert_eq!(statuses(&newest(&fx)), ALL);

    // An agent's run goes on in the background when it takes too long.
    let out = preci(&fx, &["run", "--all", "--fresh"])
        .env("CLAUDECODE", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(statuses(&newest(&fx)), ALL);
}

/// A run of everything must not take the result of a run of what is due.
#[test]
fn all_does_not_take_the_result_of_a_plain_run_that_is_going_on() {
    let dir = TempDir::new().unwrap();
    let slash = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let (starts, go) = (dir.path().join("starts"), dir.path().join("go"));
    let config = format!(
        "version: 1\nchecks:\n  slow:\n    run: [{}, --append-to, {}, --wait-for-file, {}]\n    paths: [\"api/**\"]\n  web:\n    run: [git, --version]\n    paths: [\"web/**\"]\n",
        json!(slash(&fake_tool_path())),
        json!(slash(&starts)),
        json!(slash(&go)),
    );
    let fx = repo_changing(&config, "api/b.txt");
    let start = |args: &[&str]| {
        preci(&fx, args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let lines = || std::fs::read_to_string(&starts).map_or(0, |t| t.lines().count());
    let until = |count: usize, limit: u64| {
        let end = Instant::now() + Duration::from_secs(limit);
        while lines() < count && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let plain = start(&["run", "--json"]);
    until(1, 60);
    let all = start(&["run", "--all", "--json"]);
    // It starts the check itself. If it takes the other result, it never does.
    until(2, 20);
    std::fs::File::create(&go).unwrap().flush().unwrap();
    let report = |child: std::process::Child| -> Value {
        let out = child.wait_with_output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
    };
    assert_eq!(
        statuses(&report(plain)),
        ["slow=passed", "web=paths_unaffected"]
    );
    let all = statuses(&report(all));
    assert_eq!(all[1], "web=passed", "{all:?}");
}

/// The MCP tool has `check` as its `--only`, and `all` as its `--all`.
#[test]
fn the_mcp_tool_has_the_same_choice() {
    let fx = repo();
    let call = |id: u64, args: Value| {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
               "params":{"name":"preci_rerun","arguments":args}})
    };
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"test","version":"0"}}}),
        call(2, json!({"check": "build"})),
        call(3, json!({"all": true})),
        call(4, json!({"all": true, "check": "web"})),
    ];
    let mut child = preci(&fx, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for request in &requests {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let answers: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let text = |id: u64| {
        let answer = answers.iter().find(|a| a["id"] == id).unwrap();
        answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(text(2).starts_with("preci ✓ 1 check passed"), "{}", text(2));
    assert!(
        text(3).starts_with("preci ✓ 3 checks passed"),
        "{}",
        text(3)
    );
    assert!(!text(3).contains("left out"), "{}", text(3));
    assert_eq!(
        text(4),
        "preci: `all` runs every check and `check` runs just one, so pass one of the two. For every check, call preci_rerun with all=true."
    );
    assert_eq!(answers[3]["result"]["isError"], true);
}

#[test]
fn after_all_or_only_an_agent_hears_what_was_skipped_and_why() {
    let other = if cfg!(windows) { "linux" } else { "windows" };
    let config = format!(
        "{CONFIG}  win:\n    run: [git, --version]\n    os: [{other}]\n  never:\n    run: [git, --version]\n    when: \"files.exists(f, f.startsWith('nowhere/'))\"\n",
    );
    let fx = repo_changing(&config, "api/b.txt");
    let out = run(&fx, &["--all", "--agent"]);
    let text = String::from_utf8_lossy(&out.stdout);
    let line = "skipped: hosted (only in hosted CI); win (for another operating system); never (its `when` is false)";
    assert!(text.lines().any(|l| l == line), "{text}");
    let out = run(&fx, &["--only", "hosted", "--agent"]);
    let text = String::from_utf8_lossy(&out.stdout);
    let line = "skipped: hosted (only in hosted CI)";
    assert!(text.lines().any(|l| l == line), "{text}");
}

#[test]
fn one_check_left_out_is_one() {
    let fx = repo_changing(CONFIG, "web/a.txt");
    let out = preci(&fx, &["run"])
        .env("PRECI_HUMAN", "1")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let line =
        "- 1 check left out, none of its `paths` changed. `preci run --all` runs every check.";
    assert!(text.lines().any(|l| l == line), "{text}");
}

/// Such a run has no checks of its own to count, and no file yet that says when it started.
#[test]
fn a_run_that_waits_for_another_one_says_so() {
    let dir = TempDir::new().unwrap();
    let (up, go) = (dir.path().join("up"), dir.path().join("go"));
    let slash = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let config = format!(
        "version: 1\nchecks:\n  slow:\n    run: [{}, --touch-file, {}, --wait-for-file, {}]\n",
        json!(slash(&fake_tool_path())),
        json!(slash(&up)),
        json!(slash(&go)),
    );
    let fx = repo_changing(&config, "api/b.txt");
    let start = || {
        preci(&fx, &["run", "--json"])
            .env("PRECI_TEST_QUIET_MS", "1100")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let first = start();
    let end = Instant::now() + Duration::from_secs(60);
    while !up.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let second = start();
    std::thread::sleep(Duration::from_secs(8));
    std::fs::File::create(&go).unwrap();
    first.wait_with_output().unwrap();
    let said = second.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&said.stderr);
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("still going")).collect();
    assert!(
        lines.iter().any(|l| l.contains(": waits for run r_")),
        "{text}"
    );
    assert!(!lines.iter().any(|l| l.contains("after 0s")), "{text}");
}
