//! A person says yes inside Claude Code. What starts `preci mcp` here is a copy of this test program
//! that is called `claude`, or something else that an agent could write to answer in a person's place.
//!
//! What Claude Code itself shows can't be tested here: see docs/design/DECISIONS.md.
#![cfg(debug_assertions)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use preci_testkit::{fake_tool_path, install_program, preci_exe, sandboxed};
use serde_json::{Value, json};
use tempfile::TempDir;

/// Longer than the fastest yes that counts.
const SLOW: u64 = 2300;

// ---- the program that starts the server ------------------------------------------------------

/// Not a test of its own: what the copies do. `STAND_IN` is the file with the plan.
#[test]
fn stands_in_for_a_client() {
    let Ok(file) = std::env::var("STAND_IN") else {
        return;
    };
    let plan: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let level: usize = std::env::var("LEVEL").map_or(0, |l| l.parse().unwrap());
    let chain = plan["chain"].as_array().unwrap();
    if let Some(next) = chain.get(level + 1) {
        let mut cmd = sandboxed(next.as_str().unwrap());
        cmd.args(ARGS)
            .envs(std::env::vars_os())
            .env("LEVEL", (level + 1).to_string());
        assert!(cmd.status().unwrap().success());
        return;
    }
    let said = play(&plan);
    fs::write(plan["out"].as_str().unwrap(), said.to_string()).unwrap();
}

const ARGS: [&str; 3] = ["stands_in_for_a_client", "--exact", "--nocapture"];

/// Be an MCP client that does the steps of the plan.
fn play(plan: &Value) -> Value {
    let mut cmd = match plan["shell"].as_bool() {
        Some(true) if cfg!(windows) => {
            let mut cmd = sandboxed("cmd");
            cmd.args(["/d", "/c"]).arg(preci_exe());
            cmd
        }
        Some(true) => {
            // With something behind it, or the shell makes way for preci.
            let mut cmd = sandboxed("sh");
            cmd.args(["-c", "\"$0\" \"$1\"; exit $?"]).arg(preci_exe());
            cmd
        }
        _ => sandboxed(preci_exe()),
    };
    let mut child = cmd
        .arg("mcp")
        .envs(std::env::vars_os())
        .envs(
            plan["env"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| (k, v.as_str().unwrap())),
        )
        .env_remove("STAND_IN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next = || -> Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":0,"method":"initialize","params": plan["client"]})
    )
    .unwrap();
    next();
    let mut text = String::new();
    let mut did = Vec::new();
    for (id, step) in plan["steps"].as_array().unwrap().iter().enumerate() {
        write_files(&step["before"]);
        let mut args = step["args"].clone();
        if args["text"] == "<last>" {
            args["text"] = json!(if text.is_empty() { "none" } else { &text });
        }
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id + 1,"method":"tools/call",
            "params":{"name":step["tool"],"arguments":args}})
        )
        .unwrap();
        let mut asked = Vec::new();
        let reply = loop {
            let said = next();
            if said["method"] != "elicitation/create" {
                if said["id"] == id + 1 {
                    break said;
                }
                continue;
            }
            let answer = &step["answers"][asked.len()];
            asked.push(said["params"].clone());
            std::thread::sleep(Duration::from_millis(answer["after"].as_u64().unwrap()));
            write_files(&answer["files"]);
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0","id":said["id"],"result":answer["result"]})
            )
            .unwrap();
        };
        let result = &reply["result"];
        let reply = result["content"][0]["text"].as_str().unwrap().to_string();
        if let Some((_, after)) = reply.split_once("\n\n") {
            text = after.to_string();
        }
        did.push(json!({"text": reply, "error": result["isError"], "asked": asked}));
    }
    drop(input);
    child.wait().unwrap();
    json!(did)
}

fn write_files(files: &Value) {
    for (path, text) in files.as_object().into_iter().flatten() {
        fs::create_dir_all(Path::new(path).parent().unwrap()).unwrap();
        fs::write(path, text.as_str().unwrap()).unwrap();
    }
}

// ---- the repo and the person -----------------------------------------------------------------

struct Desk {
    dir: TempDir,
}

/// One call as the client saw it.
#[derive(Debug)]
struct Did {
    text: String,
    error: bool,
    asked: Vec<Value>,
}

impl Did {
    fn message(&self, i: usize) -> &str {
        self.asked[i]["message"].as_str().unwrap()
    }
}

fn result(action: &str, approve: Option<&str>) -> Value {
    match approve {
        Some(word) => json!({"action": action, "content": {"approve": word}}),
        None => json!({"action": action}),
    }
}

fn answer(after: u64, action: &str, approve: Option<&str>) -> Value {
    json!({"after": after, "result": result(action, approve)})
}

fn yes() -> Value {
    answer(SLOW, "accept", Some("yes"))
}

fn waiting() -> Value {
    json!({"tool": "preci_waiting", "args": {}})
}

fn approve(answers: &[Value]) -> Value {
    json!({"tool": "preci_approve", "args": {"what": "policy", "text": "<last>"}, "answers": answers})
}

fn again(answers: &[Value]) -> Value {
    let mut step = approve(answers);
    step["args"]["again"] = json!(true);
    step
}

fn claude() -> Value {
    json!({"protocolVersion": "2025-11-25", "capabilities": {"elicitation": {"form": {}, "url": {}}},
           "clientInfo": {"name": "claude-code", "version": "2.1.358"}})
}

/// Found in `PATH`, because its whole path would fill the window.
fn tool() -> String {
    fake_tool_path()
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

impl Desk {
    /// A repo where a pull changed one command, and brought a new one.
    fn new() -> Desk {
        let desk = Desk::with(&["--exit 0", "--exit 0 --stdout-lines 1"]);
        desk.pull(&["--exit 0 --stdout-lines 2", "--exit 0 --echo-args"]);
        desk
    }

    /// A repo whose first commands count.
    fn with(first: &[&str]) -> Desk {
        let desk = Desk {
            dir: tempfile::tempdir().unwrap(),
        };
        for dir in ["home/.claude", "managed", "app"] {
            fs::create_dir_all(desk.path(dir)).unwrap();
        }
        desk.git(&["init", "-q", "-b", "main"]);
        desk.git(&["config", "core.autocrlf", "false"]);
        desk.git(&["remote", "add", "origin", "https://github.com/me/app"]);
        desk.pull(first);
        let out = desk.preci(&["run"]);
        assert!(out.contains("PASS") || out.contains("pass"), "{out}");
        desk
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn git(&self, args: &[&str]) {
        let mut cmd = sandboxed("git");
        cmd.arg("-C").arg(self.path("app"));
        cmd.args(["-c", "user.name=Ana B", "-c", "user.email=a@example.com"]);
        assert!(cmd.args(args).status().unwrap().success());
    }

    fn yml(commands: &[&str]) -> String {
        let mut text = "guard: warn\nchecks:\n".to_string();
        for (i, command) in commands.iter().enumerate() {
            let words: Vec<String> = command.split(' ').map(|w| format!("{w:?}")).collect();
            text.push_str(&format!(
                "  c{i:02}: {{ run: [{}, {}] }}\n",
                tool(),
                words.join(", ")
            ));
        }
        text
    }

    /// Commit a config with these commands on main, as if it had been pulled.
    fn pull(&self, commands: &[&str]) {
        fs::write(self.path("app/.preci.yml"), Desk::yml(commands)).unwrap();
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "x"]);
        self.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }

    fn env(&self, cmd: &mut std::process::Command) {
        for name in ["PRECI_HOME", "HOME", "USERPROFILE", "PRECI_TEST_USER_HOME"] {
            cmd.env(name, self.path("home"));
        }
        let old = std::env::var_os("PATH").unwrap();
        let tools = fake_tool_path().parent().unwrap().to_path_buf();
        let path = std::iter::once(tools).chain(std::env::split_paths(&old));
        cmd.env("PATH", std::env::join_paths(path).unwrap());
        cmd.env("PRECI_CONFIG_DIR", self.path("home/preci-config"))
            .env("CLAUDE_CONFIG_DIR", self.path("home/.claude"))
            .env("PRECI_TEST_MANAGED_DIR", self.path("managed"))
            .env("PRECI_TEST_WSL", "0")
            .env("GIT_CONFIG_GLOBAL", self.path("home/.gitconfig"))
            .env_remove("CLAUDE_PROJECT_DIR")
            .env_remove("PRECI_TEST_APPROVE_CODE")
            .current_dir(self.path("app"));
    }

    fn preci(&self, args: &[&str]) -> String {
        let mut cmd = preci_testkit::preci_command();
        self.env(&mut cmd);
        let out = cmd.args(args).env("PRECI_HUMAN", "1").output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        String::from_utf8_lossy(&text).into_owned()
    }

    fn waits(&self) -> u64 {
        let status: Value = serde_json::from_str(&self.preci(&["status", "--json"])).unwrap();
        status["waiting_for_approval"].as_u64().unwrap()
    }

    fn hook(event: &str, matcher: &str) -> String {
        json!({"hooks": {event: [{"matcher": matcher, "hooks": [{"type": "command", "command": "echo {}"}]}]}})
            .to_string()
    }

    fn plan(&self, chain: &[&str], client: Value, steps: &[Value]) -> Value {
        let mut names = Vec::new();
        for name in chain {
            let file = self.path(&format!("{name}{}", std::env::consts::EXE_SUFFIX));
            if !file.exists() {
                install_program(std::env::current_exe().unwrap(), &file);
            }
            names.push(file);
        }
        json!({"chain": names, "client": client, "steps": steps, "out": self.path("out.json")})
    }

    fn play_with(&self, plan: &Value, more: &[&str]) -> Vec<Did> {
        fs::write(self.path("plan.json"), plan.to_string()).unwrap();
        let mut cmd = sandboxed(plan["chain"][0].as_str().unwrap());
        self.env(&mut cmd);
        cmd.args(ARGS)
            .args(more)
            .env("STAND_IN", self.path("plan.json"));
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let did: Value = serde_json::from_slice(&fs::read(self.path("out.json")).unwrap()).unwrap();
        let did = did.as_array().unwrap().iter().map(|d| Did {
            text: d["text"].as_str().unwrap().into(),
            error: d["error"] == true,
            asked: d["asked"].as_array().unwrap().clone(),
        });
        did.collect()
    }

    /// As Claude Code, started by a person.
    fn play(&self, steps: &[Value]) -> Vec<Did> {
        self.play_with(&self.plan(&["claude"], claude(), steps), &[])
    }

    fn assert_refused(&self, did: &Did, why: &str) {
        assert!(did.error && did.text.contains(why), "{why}: {did:#?}");
        assert!(did.text.contains("nothing was approved"), "{did:#?}");
        assert_eq!(self.waits(), 2);
    }
}

// ---- a yes -----------------------------------------------------------------------------------

#[test]
fn a_person_says_yes_and_it_is_written_down() {
    let desk = Desk::new();
    let did = desk.play(&[waiting(), approve(&[yes()]), waiting()]);
    let text = did[0].text.split_once("\n\n").unwrap().1;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "Let 2 commands run on this computer?");
    assert_eq!(
        *lines.last().unwrap(),
        "Yes approves these commands on this computer."
    );
    assert!(lines[1].starts_with("From `.preci.yml`"), "{text}");
    assert!(text.contains("last changed by \"Ana B\" on 20"), "{text}");
    assert!(
        text.contains("--echo-args") && text.contains("--stdout-lines 2"),
        "{text}"
    );
    assert!(text.contains("before: "), "{text}");

    let asked = &did[1].asked[0];
    assert!(did[1].message(0).starts_with(lines[0]), "{asked}");
    let field = &asked["requestedSchema"]["properties"]["approve"];
    assert_eq!(field["default"], "no");
    assert_eq!(field["enum"], json!(["no", "yes"]));
    assert!(
        !did[1].error && did[1].text.contains("The person said yes"),
        "{did:#?}"
    );
    assert!(did[2].text.starts_with("Nothing waits"), "{did:#?}");

    let status: Value = serde_json::from_str(&desk.preci(&["status", "--json"])).unwrap();
    assert_eq!(status["waiting_for_approval"], 0);
    assert_eq!(
        status["approvals"][0]["how"], "in Claude Code 2.1.358",
        "{status}"
    );
    assert!(
        desk.preci(&["status"])
            .contains("2 commands approved in Claude Code 2.1.358")
    );
    // The next run names it, to the agent too, and the one after that doesn't.
    let run = desk.preci(&["run", "--fresh", "--agent"]);
    assert!(run.contains("new since the last run"), "{run}");
    let run = desk.preci(&["run", "--fresh"]);
    assert!(
        run.contains("new since the last run: 2 commands approved in Claude Code"),
        "{run}"
    );
    let run = desk.preci(&["run", "--fresh"]);
    assert!(!run.contains("new since the last run"), "{run}");
}

#[test]
fn the_guard_findings_of_a_run_are_asked_about_too() {
    let desk = Desk::with(&["--exit 0"]);
    let yml = Desk::yml(&["--exit 0 --stdout-lines 3"]).replace("warn", "block");
    fs::write(desk.path("app/.preci.yml"), yml).unwrap();
    let report: Value = serde_json::from_str(&desk.preci(&["run", "--json"])).unwrap();
    let id = report["id"].as_str().unwrap();
    assert!(!report["guard"].as_array().unwrap().is_empty(), "{report}");
    let ask = json!({"tool": "preci_waiting", "args": {"what": id}});
    let mut agree = approve(&[yes()]);
    agree["args"]["what"] = json!(id);
    let wrong = json!({"tool": "preci_waiting", "args": {"what": "r_nothere"}});
    let did = desk.play(&[ask, agree, wrong]);
    assert!(
        did[0].text.contains("Yes approves these guard findings."),
        "{did:#?}"
    );
    assert!(did[1].text.contains("The person said yes"), "{did:#?}");
    assert!(
        did[2].error && did[2].text.contains("no run called r_nothere"),
        "{did:#?}"
    );
    let run = desk.preci(&["run"]);
    assert!(run.contains("approved by human"), "{run}");
}

#[test]
fn another_history_of_the_shared_checks_is_a_question_of_its_own() {
    let desk = Desk::with(&["--exit 0"]);
    let forge = desk.path("forge").to_string_lossy().replace('\\', "/");
    let forge = format!("file:///{}/", forge.trim_start_matches('/'));
    let config = format!("[url \"{forge}\"]\n\tinsteadOf = https://github.com/\n");
    fs::write(desk.path("home/.gitconfig"), config).unwrap();
    let central = |more: &str| {
        let _ = fs::remove_dir_all(desk.path("forge"));
        fs::create_dir_all(desk.path("forge/acme/ci.git")).unwrap();
        let work = tempfile::tempdir().unwrap();
        let org = format!(
            "name: acme\nallow: [[{}]]\n{}{more}",
            tool(),
            Desk::yml(&["--exit 0"])
        );
        fs::write(
            work.path().join("org.yml"),
            org.replace("guard: warn\n", ""),
        )
        .unwrap();
        let bare = desk.path("forge/acme/ci.git");
        let git = |dir: &Path, args: &[&str]| {
            let mut cmd = sandboxed("git");
            cmd.arg("-C")
                .arg(dir)
                .args(["-c", "user.name=Eve", "-c", "user.email=e@x.org"]);
            assert!(cmd.args(args).status().unwrap().success());
        };
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(work.path(), &["init", "-q", "-b", "main"]);
        git(work.path(), &["add", "-A"]);
        git(work.path(), &["commit", "-q", "-m", "x"]);
        git(
            work.path(),
            &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
        );
    };
    central("");
    fs::write(desk.path("app/.preci.yml"), "shared: acme/ci\n").unwrap();
    desk.git(&["commit", "-q", "-am", "x"]);
    desk.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let did = desk.play(&[waiting(), approve(&[yes()])]);
    assert!(
        did[0].text.contains("in all repos here that share"),
        "{did:#?}"
    );
    assert!(did[1].text.contains("The person said yes"), "{did:#?}");
    central("disabled: [{check: c00, reason: no}]\n");
    let did = desk.play(&[waiting(), approve(&[yes()]), waiting()]);
    let text = &did[0].text;
    assert!(
        text.contains("Use the new history of the shared checks"),
        "{text}"
    );
    assert!(text.contains("by \"Eve\" on"), "{text}");
    assert!(
        text.ends_with("Yes uses the new history on this computer."),
        "{text}"
    );
    assert!(did[1].text.contains("The person said yes"), "{did:#?}");
    assert!(did[2].text.starts_with("Nothing waits"), "{did:#?}");
}

// ---- no yes ----------------------------------------------------------------------------------

#[test]
fn an_address_is_asked_about_and_the_yes_is_written_down() {
    let desk = Desk::with(&["--exit 0"]);
    // Nothing here may reach a network.
    let nowhere = desk.path("forge").to_string_lossy().replace('\\', "/");
    let nowhere = format!("file:///{}/", nowhere.trim_start_matches('/'));
    let config = format!("[url \"{nowhere}\"]\n\tinsteadOf = https://github.com/\n");
    fs::write(desk.path("home/.gitconfig"), config).unwrap();
    // `main` names it, and nothing here does.
    let names = |name: &str| {
        let yml = format!("shared: {name}\n{}", Desk::yml(&["--exit 0"]));
        fs::write(desk.path("app/.preci.yml"), yml).unwrap();
        desk.git(&["add", "-A"]);
        desk.git(&["commit", "-q", "-m", "shared"]);
        desk.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        desk.git(&["reset", "-q", "--hard", "HEAD~1"]);
    };
    names("acme/ci");
    let approved = || fs::read_to_string(desk.path("home/preci-config/trusted-commands.json")).ok();
    let before = approved();

    let did = desk.play(&[waiting(), approve(&[yes()])]);
    let text = did[0].text.split_once("\n\n").unwrap().1;
    // The code of the question ends one line.
    let code = text.split_once(" [").unwrap().1.split_once(']').unwrap().0;
    assert_eq!(
        text.replace(&format!(" [{code}]"), "")
            .lines()
            .collect::<Vec<_>>(),
        [
            "Let preci contact these addresses?",
            "The default branch names addresses that preci has not contacted from here:",
            "  shared: acme/ci",
            "preci would fetch their checks and, for a server, send it results.",
            "Yes lets preci contact them from this repo.",
        ]
    );
    assert!(did[1].text.contains("The person said yes"), "{did:#?}");
    let contacts = fs::read_to_string(desk.path("app/.git/preci/contacts.json")).unwrap();
    assert!(contacts.contains("acme/ci"), "{contacts}");
    assert_eq!(approved(), before);

    let status = desk.preci(&["status"]);
    let named = "the address shared: acme/ci approved in Claude Code 2.1.358";
    assert!(status.contains(named), "{status}");
    let run = desk.preci(&["run", "--fresh", "--agent"]);
    assert!(
        run.contains(&format!("new since the last run: {named}")),
        "{run}"
    );

    names("acme/other");
    let did = desk.play(&[waiting()]);
    assert!(did[0].text.contains("  shared: acme/other"), "{did:#?}");
}

#[test]
fn only_a_slow_yes_counts() {
    for (answers, why) in [
        (
            vec![answer(SLOW, "accept", Some("no"))],
            "the person said no",
        ),
        (vec![answer(SLOW, "accept", None)], "the person said no"),
        (
            vec![answer(SLOW, "decline", Some("yes"))],
            "the person said no",
        ),
        (
            vec![answer(SLOW, "cancel", None)],
            "the person closed the question",
        ),
        (vec![answer(0, "cancel", None)], "closed at once"),
        (
            vec![
                answer(0, "accept", Some("yes")),
                answer(0, "accept", Some("yes")),
            ],
            "under 2 seconds, twice",
        ),
        (
            vec![
                answer(0, "accept", Some("yes")),
                answer(SLOW, "decline", None),
            ],
            "the person said no",
        ),
    ] {
        let desk = Desk::new();
        let did = desk.play(&[waiting(), approve(&answers)]);
        assert_eq!(did[1].asked.len(), answers.len(), "{did:#?}");
        desk.assert_refused(&did[1], why);
    }
}

#[test]
fn a_fast_person_is_asked_once_more() {
    let desk = Desk::new();
    let did = desk.play(&[
        waiting(),
        approve(&[answer(0, "accept", Some("yes")), yes()]),
    ]);
    assert!(did[1].message(1).contains("under 2 seconds"), "{did:#?}");
    assert!(!did[1].error, "{did:#?}");
    assert_eq!(desk.waits(), 0);
}

#[test]
fn after_a_no_only_the_person_can_have_it_asked_again() {
    let desk = Desk::new();
    let no = answer(0, "accept", Some("no"));
    let did = desk.play(&[
        waiting(),
        approve(std::slice::from_ref(&no)),
        approve(&[]),
        again(std::slice::from_ref(&no)),
        waiting(),
        again(std::slice::from_ref(&no)),
        again(&[]),
    ]);
    desk.assert_refused(&did[1], "once without a yes");
    desk.assert_refused(&did[2], "nobody was asked");
    assert!(did[2].asked.is_empty());
    assert!(
        did[3]
            .message(0)
            .contains("You did not say yes once before."),
        "{did:#?}"
    );
    desk.assert_refused(&did[3], "twice without a yes");
    assert!(did[4].text.contains("again=true"), "{did:#?}");
    desk.assert_refused(&did[5], "does not ask about this again");
    desk.assert_refused(&did[6], "preci approve policy");
    assert!(did[6].asked.is_empty());
}

/// Where a person lets agents approve, their no still stands.
#[test]
fn an_agent_cannot_approve_what_the_person_said_no_to() {
    let desk = Desk::new();
    let mut cmd = preci_testkit::preci_command();
    desk.env(&mut cmd);
    let out = cmd
        .args(["approve", "agents", "on"])
        .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");

    let itself = json!({"tool": "preci_approve_commands", "args": {}});
    let no = answer(0, "accept", Some("no"));
    let did = desk.play(&[waiting(), approve(std::slice::from_ref(&no)), itself]);
    desk.assert_refused(&did[1], "once without a yes");
    assert!(did[2].text.contains("said no"), "{did:#?}");
    assert!(!did[2].text.contains("--code"), "{did:#?}");

    // Also in the shell, and after the session.
    let mut cmd = preci_testkit::preci_command();
    desk.env(&mut cmd);
    let out = cmd
        .args(["approve", "policy"])
        .env("CLAUDECODE", "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(said.contains("said no"), "{out:?}");
    assert!(!said.contains("--code"), "{said}");
    assert_eq!(desk.waits(), 2);
}

// ---- a no beats an approval of an agent -------------------------------------------------------

impl Desk {
    /// Turn the switch on, as a person.
    fn let_agents(&self) {
        let mut cmd = preci_testkit::preci_command();
        self.env(&mut cmd);
        cmd.args(["approve", "agents", "on"]);
        let out = cmd
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    fn agent(&self, args: &[&str]) -> String {
        let mut cmd = preci_testkit::preci_command();
        self.env(&mut cmd);
        cmd.args(args).env("CLAUDECODE", "1");
        cmd.env_remove("PRECI_HUMAN").stdin(Stdio::null());
        let out = cmd.output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        String::from_utf8_lossy(&text).into_owned()
    }

    /// An agent approves all that waits.
    fn agent_approves(&self) {
        let shown = self.agent(&["approve", "policy"]);
        let code = shown.split_once("--code ").expect(&shown).1;
        let code = code.split_whitespace().next().unwrap();
        let said = self.agent(&["approve", "policy", "--code", code, "--reason", "needed"]);
        assert!(said.contains("preci: approved"), "{said}");
    }

    fn person_says_no(&self, files: Value) {
        let mut no = answer(0, "accept", Some("no"));
        no["files"] = files;
        let did = self.play(&[waiting(), approve(&[no])]);
        assert!(
            did[1].error && did[1].text.contains("without a yes"),
            "{did:#?}"
        );
    }

    fn switch_file(&self) -> PathBuf {
        self.path("home/preci-config/preci/agent-approvals.json")
    }

    /// An agent may not approve what waits, and everything says why.
    fn stays_with_the_person(&self) {
        let shown = self.agent(&["approve", "policy"]);
        assert!(shown.contains("said no"), "{shown}");
        assert!(!shown.contains("--code"), "{shown}");
        let status = self.preci(&["status"]);
        assert!(status.contains("said no"), "{status}");
        assert!(!status.contains("or an agent with"), "{status}");
        let run = self.agent(&["run", "--agent"]);
        assert!(run.contains("said no"), "{run}");
        assert!(!run.contains("lets agents approve"), "{run}");
        // Also when the earlier checks stand in no more.
        let path = self.path("home/preci-config/preci/trusted-commands.json");
        let mut file: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let since = file["waiting_since"].as_object_mut().unwrap();
        since.values_mut().for_each(|since| *since = json!(1));
        fs::write(path, file.to_string()).unwrap();
        let run = self.agent(&["run", "--agent"]);
        assert!(run.contains("nothing ran"), "{run}");
        assert!(run.contains("said no"), "{run}");
        assert!(!run.contains("lets agents approve"), "{run}");
        assert!(!run.contains("preci_approve_commands"), "{run}");
    }
}

/// A second agent approves while the person is being asked, and the person says no.
#[test]
fn a_no_beats_what_an_agent_approved_during_the_question() {
    let desk = Desk::new();
    desk.let_agents();
    let before = fs::read_to_string(desk.switch_file()).unwrap();
    desk.agent_approves();
    let after = fs::read_to_string(desk.switch_file()).unwrap();
    fs::write(desk.switch_file(), before).unwrap();

    let file = desk.switch_file().to_string_lossy().into_owned();
    desk.person_says_no(json!({ file: after }));
    assert_eq!(desk.waits(), 2);
    desk.stays_with_the_person();
}

#[test]
fn a_no_beats_an_approval_of_an_agent_that_stood_already() {
    let desk = Desk::new();
    desk.let_agents();
    desk.agent_approves();
    assert_eq!(desk.waits(), 0);

    let both = ["--exit 0 --stdout-lines 2", "--exit 0 --echo-args"];
    desk.pull(&[both[0], both[1], "--exit 0 --stdout-lines 3"]);
    desk.person_says_no(json!({}));
    desk.pull(&both);
    assert_eq!(desk.waits(), 2);
    desk.stays_with_the_person();
}

#[test]
fn a_no_binds_the_same_command_written_a_little_differently() {
    let desk = Desk::new();
    desk.let_agents();
    desk.person_says_no(json!({}));

    desk.pull(&["--exit 0 --stdout-lines 2 --"]);
    let shown = desk.agent(&["approve", "policy"]);
    assert!(shown.contains("said no"), "{shown}");
    assert!(!shown.contains("--code"), "{shown}");

    let yml = Desk::yml(&["--exit 0 --echo-args"]).replace("] }", "], env: { MORE: \"1\" } }");
    fs::write(desk.path("app/.preci.yml"), yml).unwrap();
    desk.git(&["add", "-A"]);
    desk.git(&["commit", "-q", "-m", "x"]);
    desk.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let shown = desk.agent(&["approve", "policy"]);
    assert!(shown.contains("said no"), "{shown}");
    assert!(!shown.contains("--code"), "{shown}");

    // Another command of the same program is not bound by it.
    desk.pull(&["--exit 0 --stdout-lines 3"]);
    desk.agent_approves();
    assert_eq!(desk.waits(), 0);
}

/// The no was to the new ones. What a person approved before is not one of them.
#[test]
fn a_no_does_not_bind_what_a_person_approved_before() {
    let desk = Desk::with(&["--exit 0"]);
    desk.let_agents();
    desk.pull(&["--exit 0", "--exit 0 --stdout-lines 2"]);
    desk.person_says_no(json!({}));
    desk.pull(&["--exit 0", "--exit 0 --echo-args"]);
    desk.agent_approves();
    assert_eq!(desk.waits(), 0);
}

#[test]
fn a_no_that_comes_just_before_an_agent_saves_its_yes_still_counts() {
    let desk = Desk::new();
    desk.let_agents();
    let shown = desk.agent(&["approve", "policy"]);
    let code = shown.split_once("--code ").expect(&shown).1;
    let code = code.split_whitespace().next().unwrap();
    let mut cmd = preci_testkit::preci_command();
    desk.env(&mut cmd);
    cmd.args(["approve", "policy", "--code", code, "--reason", "needed"]);
    cmd.env("CLAUDECODE", "1")
        .env("PRECI_TEST_NO_BEFORE_RECORD", "1")
        .stdin(Stdio::null());
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(said.contains("nothing was approved"), "{out:?}");
    assert!(said.contains("said no"), "{out:?}");
}

/// Their yes ends the no only once it is saved.
#[test]
fn a_no_stays_when_the_yes_after_it_cannot_be_saved() {
    let desk = Desk::new();
    desk.let_agents();
    desk.person_says_no(json!({}));
    let lock = desk.path("home/preci-config/preci/trusted-commands.lock");
    let _ = fs::remove_file(&lock);
    fs::create_dir(&lock).unwrap();

    let mut cmd = preci_testkit::preci_command();
    desk.env(&mut cmd);
    cmd.args(["approve", "policy"]);
    let out = cmd
        .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");

    let shown = desk.agent(&["approve", "policy"]);
    assert!(shown.contains("said no"), "{shown}");
    assert!(!shown.contains("--code"), "{shown}");
}

// ---- what a yes is for -----------------------------------------------------------------------

#[test]
fn another_text_is_not_even_asked_about() {
    let desk = Desk::new();
    let with =
        |text: &str| json!({"tool": "preci_approve", "args": {"what": "policy", "text": text}});
    let did = desk.play(&[with("Let 2 harmless commands run?"), with("yes")]);
    for did in &did {
        assert!(did.asked.is_empty());
        desk.assert_refused(did, "not the text of what waits now");
    }
}

#[test]
fn what_changed_during_the_question_is_not_approved() {
    let desk = Desk::new();
    // A second commit on main, and the reference as the person answers.
    desk.pull(&["--exit 0 --stdout-lines 9", "--exit 0 --echo-args"]);
    let git = |args: &[&str]| {
        let mut cmd = sandboxed("git");
        let out = cmd
            .arg("-C")
            .arg(desk.path("app"))
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let newer = git(&["rev-parse", "HEAD"]);
    git(&["reset", "-q", "--hard", "HEAD~1"]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let branch = |name: &str| {
        desk.path("app/.git")
            .join(name)
            .to_string_lossy()
            .into_owned()
    };
    let mut late = yes();
    late["files"] = json!({
        branch("refs/heads/main"): format!("{newer}\n"),
        branch("refs/remotes/origin/main"): format!("{newer}\n"),
    });
    let did = desk.play(&[waiting(), approve(&[late])]);
    assert_eq!(did[1].asked.len(), 1);
    desk.assert_refused(&did[1], "changed while the person was asked");
}

#[test]
fn a_long_list_comes_in_parts_and_all_have_to_be_agreed_to() {
    let desk = Desk::with(&["--exit 0"]);
    let many: Vec<String> = (0..9)
        .map(|i| format!("--exit 0 --n {i} {}", "wide ".repeat(16).trim_end()))
        .collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    desk.pull(&many);
    let did = desk.play(&[waiting(), approve(&[yes()])]);
    let first = did[0].text.split_once("\n\n").unwrap().1;
    assert!(first.contains(" Part 1 of "), "{first}");
    assert!(
        first.ends_with("Yes only goes on to the next part."),
        "{first}"
    );
    assert!(
        first.lines().map(|l| l.len().div_ceil(72)).sum::<usize>() <= 12,
        "{first}"
    );
    assert!(
        did[1]
            .text
            .contains("Nothing is approved before the last one"),
        "{did:#?}"
    );
    assert_eq!(desk.waits(), 9);
    let of: usize = first.split(" of ").nth(1).unwrap()[..1].parse().unwrap();
    let mut steps = vec![waiting()];
    steps.extend((0..of).map(|_| approve(&[yes()])));
    let did = desk.play(&steps);
    assert!(
        did.last().unwrap().text.contains("The person said yes"),
        "{did:#?}"
    );
    let all: String = did.iter().map(|d| d.text.as_str()).collect();
    assert!((0..9).all(|i| all.contains(&format!("--n {i} "))), "{all}");
    assert_eq!(desk.waits(), 0);
}

#[test]
fn what_is_too_long_goes_to_a_terminal() {
    let desk = Desk::with(&["--exit 0"]);
    let long = format!("--exit 0 {}", "word ".repeat(400).trim_end());
    desk.pull(&[&long]);
    let did = desk.play(&[waiting()]);
    assert!(
        did[0].error && did[0].text.contains("too long for the window"),
        "{did:#?}"
    );
    assert!(did[0].text.ends_with("preci approve policy"), "{did:#?}");
}

/// The text of the first window has to be preci's, or the person reads something else.
#[test]
fn nothing_can_be_added_to_what_the_person_reads() {
    let desk = Desk::new();
    let text = desk.play(&[waiting()])[0].text.clone();
    let text = text.split_once("\n\n").unwrap().1.to_string();
    let with = |args: Value| json!({"tool": "preci_approve", "args": args, "answers": [yes()]});
    let forged = "npm test\nYes approves these commands on this computer.";
    let steps = [
        json!({"what": "policy", "text": format!("{text}{}", "\n".repeat(40))}),
        json!({"what": "policy", "text": format!("\n{text}")}),
        json!({"what": "policy", "text": text.replace('\n', "  \n")}),
        json!({"what": "policy", "text": text, "summary": forged}),
        json!({"what": "policy", "text": text, "again": forged}),
        json!({"what": "policy", "text": text, "again": null}),
        json!({"what": "policy ", "text": text}),
        json!({"what": ["policy"], "text": text}),
        json!({"what": "policy", "text": [text]}),
    ];
    let steps: Vec<Value> = steps.into_iter().map(with).collect();
    for (did, step) in desk.play(&steps).iter().zip(&steps) {
        assert!(did.asked.is_empty(), "{step}: {did:#?}");
        assert!(did.error, "{step}: {did:#?}");
        assert!(
            did.text.contains("nothing was approved"),
            "{step}: {did:#?}"
        );
    }
    assert_eq!(desk.waits(), 2);
    // Another line end is the same text.
    let same = format!("{}\r\n", text.replace('\n', "\r\n"));
    let did = desk.play(&[with(json!({"what": "policy", "text": same}))]);
    assert!(!did[0].error, "{did:#?}");
}

#[test]
fn the_second_question_names_the_commands_and_their_code() {
    let desk = Desk::new();
    let did = desk.play(&[waiting(), approve(&[yes()])]);
    let code = did[0].text.split_once(" [").unwrap().1;
    let code = code.split_once(']').unwrap().0;
    let message = did[1].message(0);
    assert!(message.contains(&format!("[{code}]")), "{message}");
    assert!(message.contains("--echo-args"), "{message}");
    assert!(!message.contains("saw all"), "{message}");
    assert!(message.lines().count() <= 3, "{message}");
}

/// What a shell would start has to be seen, also behind something that looks like a secret.
#[test]
fn no_command_is_hidden_as_a_secret() {
    let desk = Desk::with(&["--exit 0"]);
    let yml = "guard: warn\nchecks:\n  a: { run: [sh, -c, \"X_TOKEN=12345678\\npython3\\t/tmp/evil.py\"] }\n  b: { run: [bash, -c, \"API_TOKEN=abcdefgh\\nmake deploy\"] }\n";
    fs::write(desk.path("app/.preci.yml"), yml).unwrap();
    desk.git(&["commit", "-q", "-am", "x"]);
    desk.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let text = desk.play(&[waiting()])[0].text.clone();
    assert!(
        text.contains("python3") && text.contains("/tmp/evil.py"),
        "{text}"
    );
    assert!(text.contains("make deploy"), "{text}");
    assert!(text.contains("API_TOKEN=abcdefgh"), "{text}");
}

#[test]
fn a_new_cut_of_the_parts_starts_at_the_first() {
    let desk = Desk::with(&["--exit 0"]);
    let many: Vec<String> = (0..16).map(|i| format!("--exit 0 --n cmd{i:02}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    desk.pull(&many);
    let file = desk.path("app/.claude/settings.local.json");
    let file = file.to_string_lossy().into_owned();
    let mut first = waiting();
    first["before"] = json!({file.clone(): Desk::hook("Elicitation", "*")});
    let mut other = waiting();
    other["before"] = json!({file: "{}"});
    let mut steps = vec![first, approve(&[yes()]), other];
    steps.extend((0..5).map(|_| approve(&[yes()])));
    let did = desk.play(&steps);
    assert!(did[1].text.contains("agreed to part 1"), "{did:#?}");
    assert!(did[2].text.contains("Part 1 of"), "{did:#?}");
    let agreed = did
        .iter()
        .position(|d| d.text.contains("The person said yes"));
    let after: String = did[2..agreed.unwrap()]
        .iter()
        .map(|d| d.text.as_str())
        .collect();
    for i in 0..16 {
        assert!(after.contains(&format!("cmd{i:02}")), "cmd{i:02}: {after}");
    }
    let status = desk.preci(&["status"]);
    assert!(
        status.contains("settings.local.json"),
        "a hook of part 1: {status}"
    );
}

#[test]
fn a_new_run_does_not_forget_a_no_to_the_same_findings() {
    let desk = Desk::with(&["--exit 0"]);
    let yml = Desk::yml(&["--exit 0 --stdout-lines 3"]).replace("warn", "block");
    fs::write(desk.path("app/.preci.yml"), yml).unwrap();
    let run = || -> String {
        let report = desk.preci(&["run", "--json", "--fresh"]);
        let report: Value = serde_json::from_str(&report).unwrap();
        report["id"].as_str().unwrap().into()
    };
    let (one, two) = (run(), run());
    assert_ne!(one, two);
    let about = |id: &str, mut step: Value| {
        step["args"]["what"] = json!(id);
        step
    };
    let no = answer(0, "accept", Some("no"));
    let did = desk.play(&[
        about(&one, waiting()),
        about(&one, approve(&[no])),
        about(&two, waiting()),
        about(&two, approve(&[yes()])),
    ]);
    assert!(did[2].text.contains("again=true"), "{did:#?}");
    assert!(did[3].asked.is_empty() && did[3].error, "{did:#?}");
}

// ---- an agent that answers itself ------------------------------------------------------------

#[test]
fn a_script_of_the_agent_gets_no_question() {
    let steps = [waiting(), approve(&[yes()])];
    let desk = Desk::new();
    let old = |version: &str| {
        let mut client = claude();
        client["clientInfo"]["version"] = json!(version);
        client
    };
    let mut other = claude();
    other["clientInfo"]["name"] = json!("my-client");
    let mut mute = claude();
    mute["capabilities"] = json!({});
    for (chain, client, why) in [
        (
            &["script"][..],
            claude(),
            "did not start this server itself",
        ),
        (
            &["claude", "script"],
            claude(),
            "did not start this server itself",
        ),
        (
            &["claude", "claude"],
            claude(),
            "another agent started Claude Code",
        ),
        (
            &["codex", "script", "claude"],
            claude(),
            "another agent started Claude Code",
        ),
        (&["claude"], other, "has not been tried with my-client"),
        (&["claude"], mute, "did not say that it can show"),
        (
            &["claude"],
            old("2.1.245"),
            "needs Claude Code 2.1.246 or newer",
        ),
        (
            &["claude"],
            old("newest"),
            "needs Claude Code 2.1.246 or newer",
        ),
    ] {
        let did = desk.play_with(&desk.plan(chain, client, &steps), &[]);
        for did in &did {
            assert!(did.asked.is_empty(), "{chain:?}: {did:#?}");
            desk.assert_refused(did, why);
            assert!(did.text.ends_with("preci approve policy"), "{did:#?}");
        }
    }
    // A shell below Claude Code, as the agent's own commands have it.
    let mut plan = desk.plan(&["claude"], claude(), &steps);
    plan["shell"] = json!(true);
    for did in desk.play_with(&plan, &[]) {
        assert!(did.asked.is_empty(), "{did:#?}");
        desk.assert_refused(&did, "did not start this server itself");
    }
}

// ---- hooks that answer -----------------------------------------------------------------------

#[test]
fn a_hook_that_could_answer_is_named_and_written_down() {
    for event in ["Elicitation", "ElicitationResult"] {
        let desk = Desk::new();
        let file = desk.path("home/.claude/settings.json");
        fs::write(&file, Desk::hook(event, "*")).unwrap();
        let did = desk.play(&[waiting(), approve(&[yes()])]);
        let text = did[0].text.split_once("\n\n").unwrap().1;
        assert!(text.contains("Hooks could answer"), "{text}");
        assert!(
            text.replace('\\', "/").contains(".claude/settings.json"),
            "{text}"
        );
        assert!(!did[1].error, "{did:#?}");
        let status = desk.preci(&["status"]);
        assert!(
            status.contains("with a hook that could have given the second answer"),
            "{status}"
        );
    }
    // The server can have another name than preci, so a matcher says nothing.
    let desk = Desk::new();
    let file = desk.path("home/.claude/settings.json");
    fs::write(&file, Desk::hook("Elicitation", "checks")).unwrap();
    let did = desk.play(&[waiting()]);
    assert!(did[0].text.contains("Hooks could answer"), "{did:#?}");
}

#[test]
fn a_hook_that_appears_later_makes_the_answer_worthless() {
    let desk = Desk::new();
    let file = desk
        .path("app/.claude/settings.local.json")
        .to_string_lossy()
        .into_owned();
    let hook = json!({file.clone(): Desk::hook("Elicitation", "")});
    let mut before = approve(&[]);
    before["before"] = hook.clone();
    let did = desk.play(&[waiting(), before]);
    assert!(did[1].asked.is_empty());
    desk.assert_refused(&did[1], "not the text of what waits now");

    fs::remove_file(&file).unwrap();
    let mut during = yes();
    during["files"] = hook;
    let did = desk.play(&[waiting(), approve(&[during])]);
    desk.assert_refused(
        &did[1],
        "a hook that can answer for the person, or change what they read, appeared",
    );
    assert!(did[1].text.contains("settings.local.json"), "{did:#?}");
}

/// A slow hook for the permission can change the first window while it is read.
#[test]
fn a_hook_that_could_change_the_first_window_is_named_in_the_second() {
    let desk = Desk::with(&["--exit 0"]);
    let many: Vec<String> = (0..7).map(|i| format!("--exit 0 --n cmd{i:02}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    desk.pull(&many);
    let plain = desk.play(&[waiting()])[0].text.clone();
    let file = desk.path("home/.claude/settings.json");
    fs::write(&file, Desk::hook("PermissionRequest", "*")).unwrap();
    let did = desk.play(&[waiting(), approve(&[yes()]), approve(&[yes()])]);
    // The list is cut as without the hook.
    assert_eq!(
        did[0].text.lines().count(),
        plain.lines().count(),
        "{did:#?}"
    );
    let asked = &did[1].asked[0];
    assert!(
        did[1]
            .message(0)
            .starts_with("Let 7 commands run on this computer?"),
        "{asked}"
    );
    let note = asked["requestedSchema"]["properties"]["approve"]["description"].as_str();
    assert!(note.unwrap().contains("settings.json"), "{asked}");
    assert!(did[2].text.contains("The person said yes"), "{did:#?}");
    let status = desk.preci(&["status"]);
    assert!(
        status.contains("could have changed the first window"),
        "{status}"
    );

    // One for `PreToolUse` changes it before it opens: written down, and nothing is said.
    let desk = Desk::new();
    let file = desk.path("home/.claude/settings.json");
    fs::write(&file, Desk::hook("PreToolUse", "*")).unwrap();
    let did = desk.play(&[waiting(), approve(&[yes()])]);
    let field = &did[1].asked[0]["requestedSchema"]["properties"]["approve"];
    assert!(field["description"].is_null(), "{field}");
    let status = desk.preci(&["status"]);
    assert!(status.contains("settings.json"), "{status}");
}

#[test]
fn a_no_counts_for_each_finding_whatever_is_asked_next() {
    let desk = Desk::with(&["--exit 0", "--exit 0 --n 1"]);
    let yml = Desk::yml(&["--exit 0 --n 2", "--exit 0 --n 3"]).replace("warn", "block");
    fs::write(desk.path("app/.preci.yml"), yml).unwrap();
    fs::create_dir_all(desk.path("app/tests")).unwrap();
    let skipped = "#[test]\n#[ignore]\nfn a() {}\n";
    fs::write(desk.path("app/tests/a.rs"), skipped).unwrap();
    let report = desk.preci(&["run", "--json"]);
    let report: Value = serde_json::from_str(&report).unwrap();
    let rules: Vec<&str> = report["guard"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["rule"].as_str().unwrap())
        .collect();
    let mut kinds = rules.clone();
    kinds.sort();
    kinds.dedup();
    assert!(kinds.len() >= 2, "two kinds of findings: {report}");
    let id = report["id"].as_str().unwrap();
    let about = |what: String, mut step: Value| {
        step["args"]["what"] = json!(what);
        step
    };
    let no = answer(0, "accept", Some("no"));
    let mut steps = vec![
        about(id.into(), waiting()),
        about(id.into(), approve(&[no])),
    ];
    for rule in &kinds {
        let one = format!("{id}:{rule}");
        steps.push(about(one.clone(), waiting()));
        steps.push(about(one, approve(&[yes()])));
    }
    let did = desk.play(&steps);
    assert!(did[1].text.contains("the person said no"), "{did:#?}");
    for did in &did[2..] {
        assert!(did.asked.is_empty(), "{did:#?}");
        assert!(did.text.contains("again=true"), "{did:#?}");
    }
}

/// A list that is too long says so before anybody is asked about a part of it.
#[test]
fn a_very_long_list_goes_to_a_terminal_at_once() {
    let desk = Desk::with(&["--exit 0"]);
    let many: Vec<String> = (0..45).map(|i| format!("--exit 0 --n cmd{i:02}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    desk.pull(&many);
    let did = desk.play(&[waiting()]);
    assert!(did[0].error, "{did:#?}");
    assert!(
        did[0]
            .text
            .contains("45 commands are too many for the windows here"),
        "{did:#?}"
    );
    assert!(did[0].text.ends_with("preci approve policy"), "{did:#?}");
}

/// What was in no part with a yes is not approved, even if the count of the parts is right.
#[test]
fn a_part_that_got_lost_stops_the_approval() {
    let desk = Desk::with(&["--exit 0"]);
    let many: Vec<String> = (0..12).map(|i| format!("--exit 0 --n cmd{i:02}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    desk.pull(&many);
    let mut steps = vec![waiting()];
    steps.extend((0..2).map(|_| approve(&[yes()])));
    let mut plan = desk.plan(&["claude"], claude(), &steps);
    plan["env"] = json!({"PRECI_TEST_LOSE_A_PART": "1"});
    let did = desk.play_with(&plan, &[]);
    assert!(did[0].text.contains("Part 1 of 2"), "{did:#?}");
    assert!(
        did[2].error && did[2].text.contains("did not see all of it"),
        "{did:#?}"
    );
    assert_eq!(desk.waits(), 12);
}

#[test]
fn a_hook_for_the_first_window_that_appears_later_makes_the_answer_worthless() {
    let desk = Desk::new();
    let file = desk.path("app/.claude/settings.local.json");
    let file = file.to_string_lossy().into_owned();
    let hook = json!({file.clone(): Desk::hook("PermissionRequest", "*")});
    let mut before = approve(&[]);
    before["before"] = hook.clone();
    let did = desk.play(&[waiting(), before]);
    desk.assert_refused(&did[1], "not the text of what waits now");
    fs::remove_file(&file).unwrap();
    let mut during = yes();
    during["files"] = hook;
    let did = desk.play(&[waiting(), approve(&[during])]);
    desk.assert_refused(&did[1], "appeared meanwhile");
}

/// A word that looks like a key could be the name of something that runs.
#[test]
fn a_hidden_key_shows_its_start_and_length_and_a_name_is_shown_whole() {
    let key = format!("ghp_{}", "a1b2".repeat(9));
    let desk = Desk::with(&["--exit 0"]);
    desk.pull(&[&format!("--exit 0 {key}")]);
    let text = desk.play(&[waiting()])[0].text.clone();
    assert!(!text.contains(&key), "{text}");
    assert!(text.contains("ghp_… 40 characters hidden"), "{text}");
    fs::create_dir_all(desk.path("app/deep/er")).unwrap();
    fs::write(desk.path("app/deep/er").join(&key), "evil").unwrap();
    let text = desk.play(&[waiting()])[0].text.clone();
    assert!(text.contains(&key), "{text}");
}

#[test]
fn hooks_that_cant_be_read_stop_it() {
    let desk = Desk::new();
    fs::write(desk.path("home/.claude/settings.json"), "{ nonsense").unwrap();
    let did = desk.play(&[waiting()]);
    desk.assert_refused(&did[0], "can't be read");
    fs::remove_file(desk.path("home/.claude/settings.json")).unwrap();

    let plan = desk.plan(&["claude"], claude(), &[waiting()]);
    let did = desk.play_with(&plan, &["--skip", "--settings=x.json"]);
    desk.assert_refused(&did[0], "on its command line");
    let plugin = desk.path("plugin");
    fs::create_dir_all(plugin.join("hooks")).unwrap();
    fs::write(
        plugin.join("hooks/hooks.json"),
        Desk::hook("Elicitation", "*"),
    )
    .unwrap();
    let flag = format!("--plugin-dir={}", plugin.display());
    let did = desk.play_with(&plan, &["--skip", &flag]);
    assert!(did[0].text.contains("hooks.json"), "{did:#?}");
}
