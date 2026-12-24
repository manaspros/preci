//! `preci run --fresh`: the checks run although they passed before with the files git knows.

use std::io::Write;
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fixture};
use serde_json::{Value, json};

/// `needs` passes when `ok.local` exists, which git ignores. `other` always passes.
const CONFIG: &str = "version: 1\nchecks:\n  needs:\n    run: [git, hash-object, ok.local]\n  other:\n    run: [git, --version]\n";

fn repo(config: &str) -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(".preci.yml", config);
    fx.write(".gitignore", "*.local\n");
    fx.write("ok.local", "x\n");
    for args in [vec!["add", "-A"], vec!["commit", "-q", "-m", "checks"]] {
        let out = preci_testkit::sandboxed("git")
            .current_dir(fx.dir.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(&args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
    }
    fx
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

/// The status of each check in the report `text`, by name.
fn statuses(text: &[u8]) -> Vec<(String, String)> {
    let report: Value = serde_json::from_slice(text)
        .unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(text)));
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let checks = report["checks"].as_array().unwrap();
    checks
        .iter()
        .map(|c| (text(&c["name"]), text(&c["status"])))
        .collect()
}

fn json_run(fx: &FixtureRepo, args: &[&str]) -> Vec<(String, String)> {
    statuses(&run(fx, &[args, &["--json"]].concat()).stdout)
}

fn both(status: &str) -> Vec<(String, String)> {
    ["needs", "other"]
        .map(|name| (name.to_string(), status.to_string()))
        .to_vec()
}

/// The report of the newest run.
fn newest(fx: &FixtureRepo) -> Vec<(String, String)> {
    let runs = fx.repo.common_dir.join("preci").join("runs");
    let newest = std::fs::read_dir(runs)
        .unwrap()
        .filter_map(|e| Some(e.ok()?.path().join("report.json")))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .max()
        .unwrap();
    statuses(&std::fs::read(newest.1).unwrap())
}

#[test]
fn it_takes_no_saved_pass_and_saves_the_new_ones() {
    let fx = repo(CONFIG);
    assert_eq!(json_run(&fx, &[]), both("passed"));
    assert_eq!(json_run(&fx, &[]), both("cached"), "control");
    assert_eq!(json_run(&fx, &["--fresh"]), both("passed"));
    assert_eq!(json_run(&fx, &[]), both("cached"));
    let one = json_run(&fx, &["--fresh", "--only", "needs"]);
    assert_eq!(one, both("passed")[..1]);
    assert_eq!(json_run(&fx, &[]), both("cached"));
}

/// The pass from before the change has the same key, so it has to go.
#[test]
fn after_a_red_one_a_plain_run_is_red_too() {
    let fx = repo(CONFIG);
    assert_eq!(json_run(&fx, &[]), both("passed"));
    std::fs::remove_file(fx.dir.path().join("ok.local")).unwrap();
    assert_eq!(json_run(&fx, &[]), both("cached"), "control: not noticed");
    for args in [vec!["--fresh"], vec![]] {
        let out = run(&fx, &args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
    }
}

/// Then a run that is stopped halfway leaves no old pass either.
#[test]
fn the_saved_pass_is_gone_before_the_check_starts() {
    let fx = repo(
        "version: 1\nchecks:\n  look:\n    shell: true\n    run: |\n      ls .git/preci/cache/pass > seen.local 2>&1 || true\n      echo looked\n",
    );
    let seen = || std::fs::read_to_string(fx.dir.path().join("seen.local")).unwrap();
    let saved = || {
        std::fs::read_dir(fx.dir.path().join(".git/preci/cache/pass"))
            .unwrap()
            .count()
    };
    assert!(run(&fx, &[]).status.success());
    assert_eq!(saved(), 1, "control");
    let out = run(&fx, &["--fresh"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(seen(), "", "nothing was saved while the check ran");
    assert_eq!(saved(), 1);
}

#[test]
fn it_also_holds_for_runs_in_the_background() {
    let fx = repo(CONFIG);
    assert_eq!(json_run(&fx, &[]), both("passed"));
    let out = run(&fx, &["--fresh", "--detach"]);
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let waited = preci(&fx, &["wait", &id, "--timeout", "2m"])
        .output()
        .unwrap();
    assert!(waited.status.success(), "{waited:?}");
    assert_eq!(newest(&fx), both("passed"));

    assert_eq!(json_run(&fx, &[]), both("cached"), "control");
    // An agent's run goes on in the background when it takes too long.
    let out = preci(&fx, &["run", "--fresh"])
        .env("CLAUDECODE", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(newest(&fx), both("passed"));
}

#[test]
fn an_agent_can_ask_for_it() {
    let fx = repo(CONFIG);
    assert_eq!(json_run(&fx, &[]), both("passed"));
    let rerun = |args: Value| -> Value {
        let mut child = preci(&fx, &["mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let ask = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "preci_rerun", "arguments": args}});
        writeln!(child.stdin.take().unwrap(), "{ask}").unwrap();
        serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap()
    };
    rerun(json!({}));
    assert_eq!(newest(&fx), both("cached"), "control");
    rerun(json!({"fresh": true}));
    assert_eq!(newest(&fx), both("passed"));
    let wrong = rerun(json!({"fresh": "yes"})).to_string();
    assert!(wrong.contains("`fresh` must be true or false"), "{wrong}");
}

#[test]
fn a_run_that_used_a_saved_pass_names_the_command() {
    let fx = repo(CONFIG);
    run(&fx, &[]);
    let out = preci(&fx, &["run"])
        .env("PRECI_HUMAN", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("preci run --fresh"), "{text}");
}
