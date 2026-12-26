//! A person lets agents approve check commands on this computer.
//!
//! `PRECI_TEST_APPROVE_CODE` stands in for the person. Only debug builds know it. Every test has
//! its own data folder.
#![cfg(debug_assertions)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use preci_testkit::{fake_tool_path, preci_command, sandboxed};
use serde_json::{Value, json};
use tempfile::TempDir;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];
const REASON: &str = "the task adds a check";

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// `  <name>: { run: [fake-tool, --exit, <code>]<more> }`
fn check(name: &str, exit: i32, more: &str) -> String {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    let tool = serde_json::to_string(&tool).unwrap();
    format!("  {name}: {{ run: [{tool}, \"--exit\", \"{exit}\"]{more} }}\n")
}

/// A second command of the same tool, so that two checks are two commands.
fn other(name: &str) -> String {
    check(name, 0, "").replace(
        "\"0\"",
        &format!("\"0\", \"--stdout-lines\", \"{}\"", name.len()),
    )
}

struct World {
    dir: TempDir,
    config: TempDir,
}

impl World {
    /// `lint` is what a run has already seen here, so its command counts as approved.
    fn new() -> World {
        let w = World::unseen(tempfile::tempdir().unwrap());
        let out = w.agent(&["run", "--agent"]);
        assert!(out.status.success(), "{}", text(&out));
        w
    }

    /// A repo that preci has not run in, with this data folder.
    fn unseen(config: TempDir) -> World {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
            config,
        };
        w.git(&["init", "-q", "-b", "main"]);
        w.git(&["config", "core.autocrlf", "false"]);
        w.git(&["remote", "add", "origin", "https://github.com/acme/app"]);
        w.merged(&check("lint", 0, ""));
        w
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn data(&self) -> PathBuf {
        self.config.path().join("preci")
    }

    fn git(&self, args: &[&str]) {
        let out = sandboxed("git")
            .arg("-C")
            .arg(self.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out));
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path().join(name), text).unwrap();
    }

    /// `.preci.yml` with these checks came to the default branch, and this branch started from it.
    fn merged(&self, checks: &str) {
        self.merged_file(&format!("version: 1\nchecks:\n{checks}"));
    }

    fn merged_file(&self, yml: &str) {
        self.git(&["checkout", "-q", "-B", "main"]);
        self.write(".preci.yml", yml);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", "checks"]);
        self.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        self.git(&["checkout", "-q", "-B", "work"]);
        self.write("work.txt", yml);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", "work"]);
    }

    fn preci(&self) -> Command {
        let mut cmd = preci_command();
        cmd.current_dir(self.path())
            .env("PRECI_CONFIG_DIR", self.config.path());
        for name in AGENT_ENV {
            cmd.env_remove(name);
        }
        cmd.env_remove("PRECI_TEST_APPROVE_CODE");
        cmd
    }

    /// An agent: no terminal, and nothing to type a code with.
    fn agent(&self, args: &[&str]) -> Output {
        let mut cmd = self.preci();
        cmd.args(args).env("CLAUDECODE", "1").stdin(Stdio::null());
        cmd.output().unwrap()
    }

    /// A person, who types the code.
    fn person(&self, args: &[&str]) -> Output {
        let mut cmd = self.preci();
        cmd.args(args).env("PRECI_TEST_APPROVE_CODE", "amber-fern");
        cmd.output().unwrap()
    }

    fn turn_on(&self) {
        let out = self.person(&["approve", "agents", "on"]);
        assert!(out.status.success(), "{}", text(&out));
    }

    fn is_on(&self) -> bool {
        let said = text(&self.agent(&["approve", "agents"]));
        assert!(said.starts_with("Agents "), "{said}");
        said.starts_with("Agents may approve")
    }

    /// The first call of an agent: what it shows, and the code in it.
    fn shown(&self) -> (String, String) {
        let out = self.agent(&["approve", "policy"]);
        let said = text(&out);
        assert!(out.status.success(), "{said}");
        let code = code_in(&said);
        (said, code)
    }

    fn approve_with(&self, code: &str) -> Output {
        self.agent(&["approve", "policy", "--code", code, "--reason", REASON])
    }

    /// Both calls, and the id of the approval.
    fn approved(&self) -> String {
        let (_, code) = self.shown();
        let out = self.approve_with(&code);
        let said = text(&out);
        assert!(out.status.success(), "{said}");
        id_in(&said)
    }

    /// After seven days of waiting the earlier checks stand in no more, and nothing runs.
    fn a_week_later(&self) {
        let path = self.data().join("trusted-commands.json");
        let mut file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let waiting = file["waiting_since"]
            .as_object_mut()
            .expect("something waits");
        waiting.values_mut().for_each(|since| *since = json!(1));
        std::fs::write(path, file.to_string()).unwrap();
    }

    fn waits(&self) -> bool {
        let out = self.agent(&["status", "--json"]);
        let status: Value = serde_json::from_slice(&out.stdout).unwrap();
        status["waiting_for_approval"].as_u64().unwrap() > 0
    }
}

fn code_in(said: &str) -> String {
    let (_, after) = said
        .split_once("--code ")
        .unwrap_or_else(|| panic!("{said}"));
    after.split_whitespace().next().unwrap().to_string()
}

fn id_in(said: &str) -> String {
    let (_, after) = said
        .split_once("preci approve undo ")
        .unwrap_or_else(|| panic!("{said}"));
    after.split_whitespace().next().unwrap().to_string()
}

/// The checks of `lint`, changed, and a new one.
fn changed() -> String {
    format!("{}{}", check("lint", 0, ", cwd: ."), other("types"))
}

// ---- off --------------------------------------------------------------------------------------

#[test]
fn it_is_off_until_a_person_turns_it_on() {
    let w = World::new();
    assert!(!w.is_on());
    w.merged(&changed());

    let out = w.agent(&["approve", "policy"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("needs a person's yes"),
        "{}",
        text(&out)
    );
    for args in [
        &["approve", "policy", "--reason", REASON][..],
        &["approve", "policy", "--code", "0000", "--reason", REASON],
    ] {
        let out = w.agent(args);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(
            text(&out).contains("agents may not approve here"),
            "{}",
            text(&out)
        );
    }
    // While the earlier checks stand in, it says what it said before.
    let said = text(&w.agent(&["run", "--agent"]));
    assert!(
        said.contains("Ask the user to run in a terminal: preci approve policy"),
        "{said}"
    );
    w.a_week_later();
    let run = w.agent(&["run", "--agent"]);
    let said = text(&run);
    assert!(!run.status.success(), "{said}");
    assert!(
        said.contains("A person can change that with `preci approve agents on`."),
        "{said}"
    );
    assert!(w.waits());
}

#[test]
fn an_agent_cannot_turn_it_on() {
    let w = World::new();
    // With a variable of a coding agent, also one that knows the code.
    for name in preci_core::agent::variables() {
        let out = w
            .preci()
            .args(["approve", "agents", "on"])
            .env(name, "1")
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{name}: {}", text(&out));
    }
    // Without a terminal.
    for args in [
        &["approve", "agents", "on"][..],
        &["approve", "agents", "on", "--all-repos"],
    ] {
        let out = w.preci().args(args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(
            text(&out).contains("needs a person's yes"),
            "{}",
            text(&out)
        );
    }
    // Not through the approval that it may ask for.
    let out = w.agent(&["approve", "agents", "on", "--reason", REASON]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!w.is_on());
}

/// The switch is a file in preci's own folder. One that the repository brings counts for nothing.
#[test]
fn a_file_in_the_repository_cannot_turn_it_on() {
    let w = World::new();
    let on = r#"{"all":true}"#;
    let there = w.path().join("data/preci");
    std::fs::create_dir_all(&there).unwrap();
    std::fs::write(there.join("agent-approvals.json"), on).unwrap();
    w.write("agent-approvals.json", on);
    assert!(!w.is_on());
    for dir in [w.path().join("data"), PathBuf::from("data")] {
        let out = w
            .preci()
            .args(["approve", "agents"])
            .env("PRECI_CONFIG_DIR", dir)
            .output()
            .unwrap();
        assert!(text(&out).contains("may not approve"), "{}", text(&out));
    }
    // Nor can a key of `.preci.yml`.
    w.merged_file(&format!(
        "version: 1\nagents_may_approve: true\nchecks:\n{}",
        check("lint", 0, "")
    ));
    assert!(!w.is_on());
}

#[test]
fn a_person_turns_it_on_with_a_code_and_off_without_one() {
    let w = World::new();
    let out = w.person(&["approve", "agents", "on"]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("type this code: amber-fern"), "{said}");
    assert!(said.contains("approve what it wrote itself"), "{said}");
    assert!(w.is_on());

    let status = text(&w.agent(&["status"]));
    assert!(
        status.contains("agents may approve check commands: on for this repo"),
        "{status}"
    );

    // Off asks nothing, and an agent may do it: it only takes away.
    let out = w.agent(&["approve", "agents", "off"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!w.is_on());
}

#[test]
fn the_switch_is_for_one_repo_or_for_all() {
    let one = World::new();
    let config = tempfile::tempdir().unwrap();
    let two = World::unseen(config);
    let on_two = |args: &[&str]| {
        let mut cmd = two.preci();
        cmd.args(args)
            .env("PRECI_CONFIG_DIR", one.config.path())
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern");
        text(&cmd.output().unwrap())
    };
    let two_may = || on_two(&["approve", "agents"]).starts_with("Agents may approve");

    one.turn_on();
    assert!(one.is_on());
    assert!(!two_may());

    one.person(&["approve", "agents", "on", "--all-repos"]);
    assert!(one.is_on() && two_may());

    // Off for this repo although it is on for all.
    one.agent(&["approve", "agents", "off"]);
    assert!(!one.is_on());
    assert!(two_may());

    one.agent(&["approve", "agents", "off", "--all-repos"]);
    assert!(!one.is_on() && !two_may());
}

// ---- an agent approves ------------------------------------------------------------------------

#[test]
fn an_agent_approves_and_the_person_is_told() {
    let w = World::new();
    w.turn_on();
    w.merged(&changed());
    let earlier = text(&w.agent(&["run", "--agent"]));
    assert!(
        earlier.contains("A person lets agents approve them"),
        "{earlier}"
    );
    w.a_week_later();
    let refused = text(&w.agent(&["run", "--agent"]));
    assert!(refused.contains("preci_approve_commands"), "{refused}");

    let (shown, code) = w.shown();
    assert!(shown.contains("(new) "), "{shown}");
    assert!(shown.contains("(changed) "), "{shown}");
    assert!(shown.contains("before: "), "{shown}");
    assert!(w.waits(), "showing approves nothing");

    let said = text(&w.approve_with(&code));
    for part in [
        "approved 2 commands",
        "Tell the user this",
        "`.preci.yml` on the default branch",
        "(changed) ",
        "before: ",
        REASON,
        "preci approve undo a_",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(!w.waits());

    let status = text(&w.agent(&["status"]));
    assert!(status.contains("by an agent, not by a person"), "{status}");
    assert!(status.contains(REASON), "{status}");
    let out = w.agent(&["status", "--json"]);
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    let approval = &status["approvals"][0];
    assert_eq!(approval["agent"]["reason"], REASON, "{status}");
    assert_eq!(approval["agent"]["by"], "CLAUDECODE", "{status}");
    assert_eq!(
        approval["agent"]["commands"].as_array().unwrap().len(),
        2,
        "{status}"
    );
    assert!(approval["agent"]["commit"].is_string(), "{status}");

    // The next run says it, to the agent and to a person.
    let run = w.agent(&["run", "--agent"]);
    let said = text(&run);
    assert!(run.status.success(), "{said}");
    assert!(
        said.contains("an agent, not a person, approved 2 commands"),
        "{said}"
    );
    assert!(said.contains("Tell the user"), "{said}");
    let run = w
        .preci()
        .args(["run"])
        .env("PRECI_HUMAN", "1")
        .output()
        .unwrap();
    assert!(
        text(&run).contains("an agent, not a person"),
        "{}",
        text(&run)
    );

    // None of it is a person's yes.
    let file = std::fs::read_to_string(w.data().join("trusted-commands.json")).unwrap();
    assert!(!file.contains("\"person\""), "{file}");
    assert!(!file.contains("--stdout-lines"), "{file}");
}

#[test]
fn nothing_is_approved_when_it_changed_in_between() {
    let w = World::new();
    w.turn_on();
    w.merged(&changed());
    let (_, code) = w.shown();
    w.merged(&format!("{}{}", changed(), other("more_checks")));

    let out = w.approve_with(&code);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("nothing was approved"), "{said}");
    // It shows what waits now, with its code.
    assert_ne!(code_in(&said), code, "{said}");
    assert!(w.waits());
    assert!(
        !w.data().join("agent-approvals.json").is_file() || {
            let file = std::fs::read_to_string(w.data().join("agent-approvals.json")).unwrap();
            !file.contains("\"reason\"")
        }
    );
}

#[test]
fn an_agent_has_to_give_a_reason_in_one_line() {
    let w = World::new();
    w.turn_on();
    w.merged(&changed());
    let (_, code) = w.shown();
    let long = "x".repeat(300);
    for reason in [None, Some("  "), Some("one\ntwo"), Some(long.as_str())] {
        let mut args = vec!["approve", "policy", "--code", &code];
        args.extend(reason.map(|r| ["--reason", r]).into_iter().flatten());
        let out = w.agent(&args);
        assert_eq!(out.status.code(), Some(1), "{reason:?}: {}", text(&out));
        assert!(w.waits(), "{reason:?}");
    }
}

#[test]
fn an_approval_is_taken_back_with_one_command() {
    let w = World::new();
    w.turn_on();
    w.merged(&changed());
    let id = w.approved();
    assert!(!w.waits());

    let out = w.agent(&["approve", "undo", "a_nothing"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let out = w.agent(&["approve", "undo", &id]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(w.waits());
    let status = text(&w.agent(&["status"]));
    assert!(!status.contains("by an agent, not"), "{status}");
    // The record stays.
    let file = std::fs::read_to_string(w.data().join("agent-approvals.json")).unwrap();
    assert!(
        file.contains(REASON) && file.contains("taken_back"),
        "{file}"
    );

    // Without an id it takes back all.
    w.approved();
    let out = w.agent(&["approve", "undo"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(w.waits());
}

/// A run notes the set of the newest commit when nothing waits. What only an agent approved must not
/// get into that file, or taking it back would take nothing back.
#[test]
fn a_later_run_does_not_make_an_agents_yes_into_another_one() {
    let w = World::new();
    w.turn_on();
    w.merged(&changed());
    let id = w.approved();
    w.agent(&["run", "--agent"]);
    // One command is gone, so what is left needs no new yes.
    w.merged(&other("types"));
    let out = w.agent(&["run", "--agent"]);
    assert!(out.status.success(), "{}", text(&out));

    w.agent(&["approve", "undo", &id]);
    assert!(w.waits());
}

#[test]
fn a_person_still_gets_the_code_where_agents_may_approve() {
    let w = World::new();
    w.turn_on();
    w.merged(&changed());
    let out = w.person(&["approve", "policy"]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("type this code: amber-fern"), "{said}");
    assert!(!w.waits());
}

// ---- what stays with a person -----------------------------------------------------------------

#[test]
fn guard_findings_stay_with_a_person() {
    let w = World::new();
    w.turn_on();
    w.write(".preci.yml", &format!("version: 1\nchecks:\n{}", changed()));
    let out = w
        .preci()
        .args(["run", "--json"])
        .env("PRECI_HUMAN", "1")
        .output()
        .unwrap();
    let report: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", text(&out)));
    assert!(!report["guard"].as_array().unwrap().is_empty(), "{report}");
    let id = report["id"].as_str().unwrap();

    for args in [
        &["approve", id][..],
        &["approve", id, "--reason", REASON],
        &["approve", id, "--code", "0000", "--reason", REASON],
    ] {
        let out = w.agent(args);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    }
    let approvals = w.path().join(".git/preci/approvals");
    assert!(!approvals.exists(), "{approvals:?}");
}

#[test]
fn an_eval_or_a_build_host_stays_with_a_person() {
    let w = World::new();
    w.turn_on();
    let eval = check(
        "score",
        0,
        ", kind: eval, eval: { tool: cases, budget: { tokens: 1000 } }",
    )
    .replace("\"0\"", "\"0\", \"--stdout-lines\", \"3\"");
    w.merged(&format!("{}{eval}", check("lint", 0, "")));
    let out = w.agent(&["approve", "policy"]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(
        said.contains("nothing waits here that an agent may approve"),
        "{said}"
    );
    assert!(said.contains("an eval, which spends money"), "{said}");
    assert!(!said.contains("--code"), "{said}");
    assert!(w.waits());

    // Once a person saw it, an agent approves what comes beside it.
    assert!(w.person(&["approve", "policy"]).status.success());
    w.merged(&format!("{}{eval}{}", check("lint", 0, ""), other("types")));
    w.approved();
    assert!(!w.waits());

    // More money asks a person again.
    let more = eval.replace("1000", "2000");
    w.merged(&format!("{}{more}{}", check("lint", 0, ""), other("types")));
    let said = text(&w.agent(&["approve", "policy"]));
    assert!(said.contains("an eval, which spends money"), "{said}");
    assert!(w.waits());
}

#[test]
fn a_new_address_stays_with_a_person_and_the_commands_do_not() {
    let w = World::new();
    w.turn_on();
    // The default branch names it, and the checkout does not.
    w.git(&["checkout", "-q", "-B", "main", "origin/main"]);
    w.write(
        ".preci.yml",
        &format!("version: 1\nshared: acme/checks\nchecks:\n{}", changed()),
    );
    w.git(&["add", "-A"]);
    w.git(&["commit", "-q", "-m", "shared"]);
    w.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    w.git(&["checkout", "-q", "work"]);

    let (shown, code) = w.shown();
    assert!(
        shown.contains("an address that preci has not contacted"),
        "{shown}"
    );
    assert!(shown.contains("acme/checks"), "{shown}");
    let out = w.approve_with(&code);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("Left to a person"), "{}", text(&out));
    // The address is still held.
    let run = text(&w.agent(&["run", "--agent"]));
    assert!(run.contains("so preci has not contacted it"), "{run}");
}

// ---- files --------------------------------------------------------------------------------------

#[test]
fn an_old_data_folder_still_works_and_a_damaged_file_turns_it_off() {
    let w = World::new();
    w.merged(&changed());
    // What a preci from before this one wrote: a person's yes, and no file for agents.
    assert!(w.person(&["approve", "policy"]).status.success());
    assert!(!w.data().join("agent-approvals.json").exists());
    assert!(!w.waits());
    assert!(!w.is_on());

    w.turn_on();
    std::fs::write(w.data().join("agent-approvals.json"), "{ not json").unwrap();
    assert!(!w.is_on());
    assert!(!w.waits(), "the person's yes stays");
}

// ---- over MCP -------------------------------------------------------------------------------------

/// The answers of `preci mcp` to these requests, one call after the other.
fn mcp(w: &World, requests: &[Value]) -> Vec<Value> {
    let mut child = w
        .preci()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    for (id, request) in requests.iter().enumerate() {
        let mut request = request.clone();
        request["jsonrpc"] = json!("2.0");
        request["id"] = json!(id);
        writeln!(pipe, "{request}").unwrap();
    }
    drop(pipe);
    let out = child.wait_with_output().unwrap();
    let lines = String::from_utf8(out.stdout).unwrap();
    lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn call(name: &str, args: Value) -> Value {
    json!({"method": "tools/call", "params": {"name": name, "arguments": args}})
}

fn tools(w: &World) -> Vec<String> {
    let said = mcp(w, &[json!({"method": "tools/list"})]);
    let tools = said[0]["result"]["tools"].as_array().unwrap();
    tools
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn over_mcp_the_tool_is_there_only_where_it_is_on() {
    let w = World::new();
    w.merged(&changed());
    let tool = "preci_approve_commands".to_string();
    assert!(!tools(&w).contains(&tool));
    let said = mcp(&w, &[call("preci_approve_commands", json!({}))]);
    assert!(said[0]["error"].is_object(), "{said:?}");
    // And the tool that asks a person takes no `agents`.
    let said = mcp(&w, &[call("preci_waiting", json!({"what": "agents"}))]);
    assert_eq!(said[0]["result"]["isError"], true, "{said:?}");
    assert!(!w.is_on());
}

#[test]
fn over_mcp_an_agent_approves_without_a_question() {
    let w = World::new();
    w.turn_on();
    w.merged(&changed());
    assert!(tools(&w).contains(&"preci_approve_commands".to_string()));

    let said = mcp(&w, &[call("preci_approve_commands", json!({}))]);
    let shown = said[0]["result"]["content"][0]["text"].as_str().unwrap();
    let code = code_in(shown);
    let args = json!({"code": code, "reason": REASON});
    let said = mcp(&w, &[call("preci_approve_commands", args)]);
    // One reply, so nobody was asked anything.
    assert_eq!(said.len(), 1, "{said:?}");
    let result = &said[0]["result"];
    assert_eq!(result["isError"], false, "{said:?}");
    let shown = result["content"][0]["text"].as_str().unwrap();
    assert!(shown.contains("Tell the user this"), "{shown}");
    assert!(!w.waits());
}
