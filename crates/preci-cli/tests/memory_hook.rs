//! The part `memory`: which commands of Claude the hook changes, and that no permission rule of the
//! person is ever weakened by it. See `preci_agents::claude` for what Claude Code does with rules
//! and changed commands; those facts were tried with the real program.

#![cfg(debug_assertions)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use preci_testkit::{preci_command, preci_exe};
use serde_json::{Value, json};
use tempfile::TempDir;

const PROGRAMS: [&str; 18] = [
    "npm",
    "npx",
    "pnpm",
    "yarn",
    "cargo",
    "go",
    "pytest",
    "python",
    "make",
    "mvn",
    "dotnet",
    "git",
    "tsc",
    "eslint",
    "docker",
    "node",
    "terraform",
    "vite",
];

struct Desk {
    dir: TempDir,
}

#[derive(Debug, PartialEq)]
enum Did {
    Nothing,
    Changed(String),
    Told(String),
    Denied(String),
    Asked(String),
}

impl Desk {
    fn new() -> Desk {
        let desk = Desk {
            dir: tempfile::tempdir().unwrap(),
        };
        for dir in ["bin", "home/.claude", "managed", "work/.git", "work/web"] {
            std::fs::create_dir_all(desk.path(dir)).unwrap();
        }
        for name in PROGRAMS {
            let end = if cfg!(windows) { ".cmd" } else { "" };
            desk.write(&format!("bin/{name}{end}"), "");
        }
        desk.write("work/gradlew", "#!/bin/sh\n");
        let scripts = json!({"scripts": {
            "test": "vitest run", "build": "tsc && vite build", "lint": "eslint .", "dev": "vite",
            "start": "node server.js", "test:watch": "vitest --watch", "typecheck": "tsc --noEmit",
            "release": "npm publish", "test:push": "vitest run && git push",
        }});
        desk.write("work/package.json", &scripts.to_string());
        desk
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let file = self.path(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn command(&self) -> Command {
        let mut cmd = preci_command();
        let bin = [self.path("bin"), preci_exe().parent().unwrap().into()];
        for name in ["PRECI_HOME", "HOME", "USERPROFILE"] {
            cmd.env(name, self.path("home"));
        }
        cmd.env("CLAUDE_CONFIG_DIR", self.path("home/.claude"))
            .env("PRECI_TEST_MANAGED_DIR", self.path("managed"))
            .env("PATH", std::env::join_paths(bin).unwrap())
            .env("PRECI_TEST_WSL", "0")
            .env_remove("CLAUDE_PROJECT_DIR")
            .current_dir(self.path("work"));
        cmd
    }

    fn payload(&self, command: &str, mode: &str) -> Value {
        json!({
            "hook_event_name": "PreToolUse", "tool_name": "Bash", "permission_mode": mode,
            "cwd": self.path("work"), "something_new": 1,
            "tool_input": {"command": command, "description": "d", "timeout": 7, "run_in_background": true},
        })
    }

    fn send(&self, mut cmd: Command, payload: &str) -> Output {
        if cmd.get_args().next().is_none() {
            cmd.args(["hook", "claude", "memory"]);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(payload.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn did(&self, payload: &Value) -> Did {
        read(&self.send(self.command(), &payload.to_string()), payload)
    }

    fn ask(&self, command: &str, mode: &str) -> Did {
        self.did(&self.payload(command, mode))
    }
}

/// What the hook answered. Whatever it is, it is never a permission.
fn read(out: &Output, payload: &Value) -> Did {
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!((out.status.code(), err.as_str()), (Some(0), ""), "{text}");
    if text.is_empty() {
        return Did::Nothing;
    }
    let answer: Value = serde_json::from_str(&text).unwrap();
    let answer = &answer["hookSpecificOutput"];
    assert_eq!(answer["hookEventName"], "PreToolUse");
    if let Some(decision) = answer["permissionDecision"].as_str() {
        let why = answer["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(answer.get("updatedInput").is_none(), "{text}");
        assert_eq!(why.lines().count(), 1, "{why}");
        return match decision {
            "deny" => Did::Denied(why),
            "ask" => Did::Asked(why),
            other => panic!("the hook must never say {other}"),
        };
    }
    if let Some(told) = answer["additionalContext"].as_str() {
        assert!(answer.get("updatedInput").is_none(), "{text}");
        return Did::Told(told.to_string());
    }
    let command = answer["updatedInput"]["command"].as_str().unwrap();
    let mut whole = payload["tool_input"].clone();
    whole["command"] = json!(command);
    assert_eq!(answer["updatedInput"], whole, "the other fields stay");
    Did::Changed(command.to_string())
}

fn safe(command: &str) -> Did {
    Did::Changed(format!("preci -- {command}"))
}

/// Cursor, Grok Build and Devin load the hooks of Claude Code, too. Their own rules for commands
/// can't be read here, so nothing may be changed there.
#[test]
fn another_agent_that_loads_this_hook_keeps_its_commands() {
    let desk = Desk::new();
    let claude = desk.payload("npm test", "default");
    assert_eq!(desk.did(&claude), safe("npm test"));

    let mut cursor = claude.clone();
    cursor["cursor_version"] = json!("2.1");
    let mut grok = claude.clone();
    grok["hookEventName"] = json!("PreToolUse");
    let mut devin = claude;
    devin["prompt_id"] = json!("p1");
    devin.as_object_mut().unwrap().remove("cwd");
    for guest in [cursor, grok, devin] {
        assert_eq!(desk.did(&guest), Did::Nothing, "{guest}");
    }
}

#[test]
fn only_certain_commands_are_changed_and_exactly_so() {
    let desk = Desk::new();
    let changed = [
        "npm test",
        "npm run build",
        "npm run lint",
        "npm run typecheck",
        "npm test -- --reporter=dot",
        "pnpm test",
        "yarn build",
        "npx vitest run",
        "npx tsc --noEmit",
        "tsc --noEmit",
        "eslint src --max-warnings 0",
        "cargo test",
        "cargo build --release",
        "cargo test --workspace -- --nocapture",
        "cargo clippy --all-targets -- -D warnings",
        "cargo check",
        "go test ./...",
        "go build ./...",
        "go vet ./...",
        "pytest -q tests",
        "pytest -k 'a and not b'",
        "pytest -k \"a or b\"",
        "python -m pytest",
        "make test",
        "mvn verify",
        "dotnet build",
        "./gradlew test",
    ];
    let untouched = [
        // More than one command, or something the shell does.
        "npm test | tail -5",
        "npm test && npm run build",
        "npm test; echo done",
        "npm test > out.txt",
        "npm test 2>&1",
        "npm test < in.txt",
        "npm test &",
        "cd web && npm test",
        "CI=1 npm test",
        "npm test $ARGS",
        "npm test \"$ARGS\"",
        "npm test $(cat list)",
        "npm test `cat list`",
        "eslint src/*.js",
        "eslint ~/src",
        "eslint src/{a,b}.js",
        "npm test # why",
        "npm test \\\n  --silent",
        "(npm test)",
        "! npm test",
        "time npm test",
        "timeout 60 npm test",
        "nohup npm test",
        "env npm test",
        "bash -c 'npm test'",
        // They go on until somebody stops them.
        "npm run dev",
        "npm start",
        "npm run test:watch",
        "npx vitest --watch",
        "tsc -w",
        "vite",
        "cargo watch -x test",
        // They change or send something, or only look.
        "npm run release",
        "npm run test:push",
        "npm ci",
        "npm install",
        "npm run missing",
        "npm test -w web",
        "git push",
        "git status",
        "cargo run",
        "cargo publish",
        "terraform apply",
        "docker build .",
        "make deploy",
        "ls tests",
        "cat build",
        "cargo test --help",
        // Not found here: it can be an alias.
        "jest",
        "./missing test",
        // Already safe.
        "preci -- npm test",
        "preci run -- npm test",
        "preci run",
        "",
    ];
    assert!(changed.len() + untouched.len() >= 40);
    for command in changed {
        assert_eq!(desk.ask(command, "default"), safe(command), "{command}");
    }
    for command in untouched {
        assert_eq!(desk.ask(command, "default"), Did::Nothing, "{command}");
    }
    let mut other = desk.payload("npm test", "default");
    other["tool_name"] = json!("PowerShell");
    assert_eq!(desk.did(&other), safe("npm test"));
    other["tool_name"] = json!("Read");
    assert_eq!(desk.did(&other), Did::Nothing);
}

#[test]
fn a_preci_that_is_not_on_the_path_is_called_by_its_own() {
    let desk = Desk::new();
    let mut payload = desk.payload("npm test", "default");
    let preci = preci_exe().to_string_lossy().into_owned();
    let posix = preci.replace('\\', "/");
    for (tool, start) in [
        ("Bash", format!("'{posix}'")),
        ("PowerShell", format!("& '{preci}'")),
    ] {
        payload["tool_name"] = json!(tool);
        let mut cmd = desk.command();
        cmd.env("PATH", desk.path("bin"));
        let out = desk.send(cmd, &payload.to_string());
        let expected = Did::Changed(format!("{start} -- npm test"));
        assert_eq!(read(&out, &payload), expected);
    }
}

fn rules(kind: &str, rule: &str) -> String {
    json!({"permissions": {kind: [rule]}}).to_string()
}

const USER: &str = "home/.claude/settings.json";

/// Claude Code checks its rules for the changed command only. So `deny` and `ask` keep working only
/// if the command isn't changed.
#[test]
fn deny_and_ask_rules_keep_working() {
    let desk = Desk::new();
    let everywhere = [
        USER,
        "home/.claude/remote-settings.json",
        "work/.claude/settings.json",
        "work/.claude/settings.local.json",
        ".claude/settings.json",
        "managed/managed-settings.json",
        "managed/managed-settings.d/10-x.json",
    ];
    let mut cases: Vec<(&str, &str)> = everywhere.iter().map(|f| (*f, "Bash(npm test)")).collect();
    for rule in [
        "Bash(npm test:*)",
        "Bash(npm test *)",
        "Bash(npm *)",
        "Bash(* test)",
        "Bash(*test*)",
        "Bash(NPM test)",
        "PowerShell(npm *)",
        "Bash(preci *)",
        "Bash(npm \\test)",
        "Bash(preci -- npm test)",
    ] {
        cases.push((USER, rule));
    }
    for (file, rule) in cases {
        for kind in ["deny", "ask"] {
            desk.write(file, &rules(kind, rule));
            for mode in ["default", "acceptEdits", "auto", "bypassPermissions"] {
                let did = desk.ask("npm test", mode);
                assert_eq!(did, Did::Nothing, "{kind} {rule} in {file}, {mode}");
            }
        }
        std::fs::remove_file(desk.path(file)).unwrap();
    }
    // Rules about something else, and those that treat both commands alike, are no reason.
    for rule in [
        "Bash(git push *)",
        "Bash(preci run *)",
        "Bash",
        "Bash(*)",
        "Read(./.env)",
        "WebFetch",
    ] {
        desk.write(USER, &rules("deny", rule));
        assert_eq!(desk.ask("npm test", "default"), safe("npm test"), "{rule}");
    }
}

/// A person who allowed `npm test` must not be asked about `preci -- npm test`, and one who
/// allowed that must still be asked about anything they didn't allow.
#[test]
fn allow_rules_lead_to_a_hint_and_never_to_other_questions() {
    let desk = Desk::new();
    let told = |did: Did, rule: &str| match did {
        Did::Told(text) => {
            assert!(text.contains("`preci -- npm test`"), "{text}");
            assert_eq!(text.lines().count(), 1, "{text}");
        }
        other => panic!("{rule}: {other:?}"),
    };
    for rule in [
        "Bash(npm test)",
        "Bash(npm *)",
        "Bash(preci -- *)",
        "Bash(npm t*)",
    ] {
        desk.write(USER, &rules("allow", rule));
        told(desk.ask("npm test", "default"), rule);
        told(desk.ask("npm test", "acceptEdits"), rule);
        assert_eq!(desk.ask("npm test", "bypassPermissions"), safe("npm test"));
    }
    for rule in ["Bash", "Bash(git *)", "Bash(preci run *)"] {
        desk.write(USER, &rules("allow", rule));
        assert_eq!(desk.ask("npm test", "default"), safe("npm test"), "{rule}");
    }
    let same = json!({"permissions": {"allow": ["Bash(preci -- npm test)"]}});
    desk.write(USER, &same.to_string());
    assert_eq!(desk.ask("npm test", "default"), safe("npm test"));
    std::fs::remove_file(desk.path(USER)).unwrap();
    told(desk.ask("npm test", "auto"), "auto mode");
    for mode in ["plan", "dontAsk", "", "newMode"] {
        assert_eq!(desk.ask("npm test", mode), Did::Nothing, "{mode}");
    }
}

#[test]
fn what_cannot_be_read_leaves_the_command_alone() {
    let desk = Desk::new();
    for text in [
        "{ not json",
        "[]",
        r#"{"permissions": []}"#,
        r#"{"permissions": {"deny": "Bash(x)"}}"#,
        r#"{"permissions": {"ask": [1]}}"#,
        r#"{"sandbox": {"enabled": true}}"#,
        r#"{"sandbox": {"excludedCommands": ["npm"]}}"#,
        r#"{"policyHelper": {"path": "x"}}"#,
    ] {
        desk.write(USER, text);
        assert_eq!(desk.ask("npm test", "default"), Did::Nothing, "{text}");
    }
    std::fs::remove_file(desk.path(USER)).unwrap();
    assert_eq!(desk.ask("npm test", "default"), safe("npm test"));
    for payload in ["", "{", "[]", "{}", r#"{"tool_name":"Bash"}"#] {
        let out = desk.send(desk.command(), payload);
        assert_eq!(read(&out, &json!({})), Did::Nothing, "{payload}");
    }
    let mut broken = desk.command();
    broken.env("PRECI_FORCE_PANIC", "1");
    let payload = desk.payload("npm test", "default");
    let out = desk.send(broken, &payload.to_string());
    assert_eq!(read(&out, &payload), Did::Nothing);
}

/// Claude Code doesn't see `npm test` in `preci -- npm test`, so the hooks look for it.
#[test]
fn preci_is_no_way_around_a_rule() {
    let desk = Desk::new();
    let hooks = ["memory", "pre-tool-use"];
    let ask = |hook: &str, tool: &str, command: &str, mode: &str| {
        let mut payload = desk.payload(command, mode);
        payload["tool_name"] = json!(tool);
        let mut cmd = desk.command();
        cmd.args(["hook", "claude", hook]);
        read(&desk.send(cmd, &payload.to_string()), &payload)
    };
    let hidden = [
        "preci -- npm test",
        "preci -- npm test -- --watch=false",
        "preci  --  npm   test",
        "preci.exe -- npm test",
        "/usr/local/bin/preci -- npm test",
        "'C:/Program Files/preci/preci.exe' -- npm test",
        "\"C:\\Program Files\\preci\\preci.exe\" -- npm test",
        "'preci' -- npm test",
        "pre\\ci -- npm test",
        "p\"rec\"i '--' \"npm\" test",
        "preci -- 'npm' 'test'",
        "preci \\\n -- npm test",
        "cd web && preci -- npm test",
        "preci -- npm test | tail -5",
        "x=$(preci -- npm test)",
        "(preci -- npm test)",
        "CI=1 preci -- npm test",
        "p=preci; $p -- npm test",
        "$(which preci) -- npm test",
        "timeout 60 preci -- npm test",
        "bash -c 'preci -- npm test'",
        "eval \"preci -- npm test\"",
        "preci -- bash -c 'npm test'",
        "preci -- bash -c 'cd web; npm test'",
        "preci -- env CI=1 npm test",
        "preci -- timeout 60 npm test",
        "preci -- preci -- npm test",
        "preci -- npm.cmd test",
        "preci -- /usr/bin/npm test",
        "cat <<E; preci -- npm test\nE",
        "echo \"open; preci -- npm test",
    ];
    for (kind, rule) in [("deny", "Bash(npm test)"), ("ask", "Bash(npm test *)")] {
        desk.write(USER, &rules(kind, rule));
        for hook in hooks {
            for command in hidden {
                let did = ask(hook, "Bash", command, "bypassPermissions");
                let ok = match kind {
                    "deny" => matches!(did, Did::Denied(_)),
                    _ => matches!(did, Did::Asked(_)),
                };
                assert!(ok, "{hook}, {kind}: {command:?}: {did:?}");
            }
            for command in [
                "preci -- cargo test",
                "preci run --agent",
                "preci -- npm run lint",
                "git commit -m 'use preci -- npm test'",
                "echo done",
            ] {
                let did = ask(hook, "Bash", command, "default");
                assert_eq!(did, Did::Nothing, "{hook}, {kind}: {command}");
            }
            for command in [
                "preci -- npm test",
                "& 'C:\\x y\\preci.exe' -- npm test",
                "& preci -- npm.cmd test",
            ] {
                let did = ask(hook, "PowerShell", command, "default");
                assert!(
                    matches!(did, Did::Denied(_) | Did::Asked(_)),
                    "{hook}: {command}: {did:?}"
                );
            }
        }
    }
    let Did::Asked(why) = ask("memory", "Bash", "preci -- npm test", "default") else {
        panic!("no question");
    };
    assert!(why.ends_with(": npm test"), "{why}");
    // A rule that is about something else in the middle.
    desk.write(USER, &rules("deny", "Bash(* --force)"));
    assert_eq!(
        ask("memory", "Bash", "preci -- npm test", "default"),
        Did::Nothing
    );
    let did = ask("memory", "Bash", "preci -- npm test --force", "default");
    assert!(matches!(did, Did::Denied(_)), "{did:?}");
    // deny counts more than ask.
    let both = json!({"permissions": {"ask": ["Bash(npm *)"], "deny": ["Bash(npm test)"]}});
    desk.write(USER, &both.to_string());
    let did = ask("memory", "Bash", "preci -- npm test", "default");
    assert!(matches!(did, Did::Denied(_)), "{did:?}");
    // Rules that can't be read may be about it.
    desk.write(USER, "{ not json");
    let did = ask("pre-tool-use", "Bash", "preci -- npm test", "default");
    assert!(matches!(did, Did::Asked(_)), "{did:?}");
    std::fs::remove_file(desk.path(USER)).unwrap();
    for hook in hooks {
        assert_eq!(
            ask(hook, "Bash", "preci -- npm test", "default"),
            Did::Nothing
        );
    }
}

/// What a hook answers to `command`, typed into `tool`.
fn answer(desk: &Desk, tool: &str, command: &str) -> Did {
    let mut payload = desk.payload(command, "bypassPermissions");
    payload["tool_name"] = json!(tool);
    desk.did(&payload)
}

/// Each of these starts `npm test` in the real PowerShell or the real bash.
#[test]
fn no_spelling_hides_a_command_from_a_rule() {
    let desk = Desk::new();
    desk.write(USER, &rules("deny", "Bash(npm test)"));
    let power = [
        "preci -- `\nnpm test",
        "preci -- `\r\nnpm test",
        "preci `\n-- npm test",
        "preci -- npm `\n test",
        "preci -- np`m te`st",
        "pre`ci -- npm test",
        "preci -- \u{2018}npm\u{2019} test",
        "& \u{201c}preci\u{201d} -- npm test",
        "preci\u{a0}--\u{a0}npm\u{a0}test",
        "preci > out.txt -- npm test",
        "preci 2>&1 -- npm test",
        "preci <# x #> -- npm test",
        "$out = preci -- npm test",
        "if ($x) { preci -- npm test }",
        "preci --% -- npm test",
        "cmd /c \"preci -- n^pm test\"",
        "cmd /c \"preci ^-^- npm test\"",
        "powershell -c \"preci -- np``m test\"",
    ];
    for command in power {
        let did = answer(&desk, "PowerShell", command);
        assert!(matches!(did, Did::Denied(_)), "{command:?}: {did:?}");
    }
    let doubt = [
        ("PowerShell", "& ('preci') -- npm test"),
        ("PowerShell", "$a = '--', 'npm', 'test'; preci @a"),
        ("PowerShell", "preci -- $x test"),
        ("PowerShell", "preci -- (echo npm) test"),
        ("PowerShell", "$p = 'preci'; & $p $d npm test"),
        ("PowerShell", "preci -- 'npm"),
        ("PowerShell", "python -c 'run(\"preci -- npm test\")'"),
        ("Bash", "bash <<< 'preci -- npm test'"),
        ("Bash", "echo 'preci -- npm test' | bash"),
        ("Bash", "bash <<E\npreci -- npm test\nE"),
        ("Bash", "{preci,--,npm,test}"),
        ("Bash", "a=--; preci $a npm test"),
        ("Bash", "preci -- $'npm' test"),
        ("Bash", "preci $'\\x2d\\x2d' npm test"),
        ("Bash", "$(echo preci) $(echo --) npm test"),
        ("Bash", "npx -c 'preci -- npm test'"),
        ("Bash", "su -c 'preci -- npm test'"),
        ("Bash", "python -c 'run(\"preci -- npm test\")'"),
        ("Bash", "echo '-- npm test' | xargs preci"),
        ("Bash", "bash -c 'preci \"$@\"' _ -- npm test"),
        ("Bash", "pre\\\nci -- npm test"),
        ("Bash", "preci -- \"$X\" test"),
    ];
    for (tool, command) in doubt {
        let did = answer(&desk, tool, command);
        assert!(
            matches!(did, Did::Denied(_) | Did::Asked(_)),
            "{tool}: {command:?}: {did:?}"
        );
    }
    // The doubt is about every rule, also one that names something else.
    desk.write(USER, &rules("ask", "Bash(terraform *)"));
    for (tool, command) in doubt.into_iter().filter(|(_, c)| !c.contains("\\\n")) {
        let did = answer(&desk, tool, command);
        assert!(matches!(did, Did::Asked(_)), "{tool}: {command:?}: {did:?}");
    }
    // Without a rule there is nothing to ask about.
    std::fs::remove_file(desk.path(USER)).unwrap();
    for (tool, command) in doubt {
        assert_eq!(answer(&desk, tool, command), Did::Nothing, "{command:?}");
    }
}

/// A rule somewhere is no reason to ask about commands that are clear.
#[test]
fn clear_commands_are_no_question() {
    let desk = Desk::new();
    desk.write(USER, &rules("deny", "Bash(terraform *)"));
    for tool in ["Bash", "PowerShell"] {
        for command in [
            "preci -- npm test",
            "preci run --agent",
            "cd web; preci -- npm test 2>&1 | tail -5",
            "git commit -m 'use preci -- npm test'",
            "git log -- preci",
            "git diff preci -- src/a.rs",
            "cargo run -p preci-cli -- --nocapture",
            "cargo run -p preci -- --nocapture",
            "git add .preci.yml; git status -- crates/preci",
            "echo $x -- y",
        ] {
            let did = answer(&desk, tool, command);
            assert_eq!(did, Did::Nothing, "{tool}: {command}");
        }
    }
    let command = "cd \"$DIR\" && preci run --agent && git commit -m \"fix \\`preci -- x\\`\"";
    assert_eq!(answer(&desk, "Bash", command), Did::Nothing);
    let command = "git commit -m @'\nuse preci -- npm test\n'@";
    assert_eq!(answer(&desk, "PowerShell", command), Did::Nothing);
}

/// Claude Code stops `cat .env` for a rule about `Read`, and `sed -i` for one about `Edit`. It
/// doesn't see either behind `preci --`.
#[test]
fn rules_about_files_ask_for_what_is_no_known_check() {
    let desk = Desk::new();
    for (kind, rule) in [
        ("deny", "Read(./.env)"),
        ("ask", "Read(./.env)"),
        ("deny", "Edit(./.env)"),
        ("deny", "Read"),
    ] {
        desk.write(USER, &rules(kind, rule));
        for command in ["preci -- cat .env", "preci -- bash -c 'cat .env'"] {
            let did = answer(&desk, "Bash", command);
            assert!(matches!(did, Did::Asked(_)), "{rule}: {command}: {did:?}");
        }
        for command in [
            "preci -- npm test",
            "preci -- cargo build",
            "preci run",
            "git checkout \"$B\" -- src/a.rs",
        ] {
            assert_eq!(answer(&desk, "Bash", command), Did::Nothing, "{command}");
        }
    }
    desk.write(USER, &rules("deny", "WebFetch(domain:x.y)"));
    assert_eq!(answer(&desk, "Bash", "preci -- cat .env"), Did::Nothing);
}

/// `npm` in PowerShell is a script, and PowerShell keeps the first `--` for itself then. Behind
/// `preci --` it would arrive.
#[test]
fn in_powershell_two_dashes_leave_the_command_alone() {
    let desk = Desk::new();
    let mut payload = desk.payload("npm test -- --reporter=dot", "default");
    assert_eq!(desk.did(&payload), safe("npm test -- --reporter=dot"));
    payload["tool_name"] = json!("PowerShell");
    assert_eq!(desk.did(&payload), Did::Nothing);
}

/// In WSL an organization's rules can be in the registry of Windows, where preci can't look. The
/// rules that it can read still count.
#[test]
fn in_wsl_the_command_stays_as_it_is() {
    let desk = Desk::new();
    let did = |command: &str, wsl: &str| {
        let payload = desk.payload(command, "default");
        let mut cmd = desk.command();
        cmd.env("PRECI_TEST_WSL", wsl);
        read(&desk.send(cmd, &payload.to_string()), &payload)
    };
    assert_eq!(did("npm test", "0"), safe("npm test"));
    assert_eq!(did("npm test", "1"), Did::Nothing);
    desk.write(
        "home/.claude/settings.json",
        &rules("deny", "Bash(npm test)"),
    );
    let behind = did("preci -- npm test", "1");
    assert!(matches!(behind, Did::Denied(..)), "{behind:?}");
    let behind = did("preci -- cargo test", "1");
    assert!(matches!(behind, Did::Asked(..)), "{behind:?}");
}

/// The local settings of a worktree are those of the main checkout.
#[test]
fn a_worktree_has_the_rules_of_the_main_checkout() {
    let desk = Desk::new();
    let admin = desk.path("main/.git/worktrees/x");
    std::fs::create_dir_all(&admin).unwrap();
    std::fs::write(admin.join("commondir"), "../..\n").unwrap();
    std::fs::remove_dir(desk.path("work/.git")).unwrap();
    desk.write("work/.git", &format!("gitdir: {}\n", admin.display()));
    assert_eq!(desk.ask("npm test", "default"), safe("npm test"));
    desk.write(
        "main/.claude/settings.local.json",
        &rules("deny", "Bash(npm test)"),
    );
    assert_eq!(desk.ask("npm test", "default"), Did::Nothing);
}

/// Rules can also be on the command line of Claude Code, which here is `preci`, with a shell in
/// between as in real life.
#[test]
fn rules_on_the_command_line_leave_the_command_alone() {
    let desk = Desk::new();
    let payload = desk.payload("npm test", "bypassPermissions");
    let preci = preci_exe().to_string_lossy().replace('\\', "/");
    let path = std::env::var_os("PATH").unwrap();
    let all = [desk.path("bin"), preci_exe().parent().unwrap().into()].into_iter();
    let path = std::env::join_paths(all.chain(std::env::split_paths(&path))).unwrap();
    for (note, expected) in [
        ("nothing special", safe("npm test")),
        ("--disallowedTools Bash(npm:*)", Did::Nothing),
        ("--allowed-tools x", Did::Nothing),
        ("--settings x.json", Did::Nothing),
    ] {
        let mut cmd = desk.command();
        cmd.env("PATH", &path);
        let script = format!(": {note:?}; '{preci}' hook claude memory; exit $?");
        cmd.args(["--", "bash", "-c", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(payload.to_string().as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        let did = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(out.status.code(), Some(0), "{note}");
        assert_eq!(did.is_empty(), expected == Did::Nothing, "{note}: {did}");
    }
}

/// The time of the hook beyond that of a bare start, as in `fast_path_under_20ms`.
#[test]
fn commands_that_stay_as_they_are_cost_less_than_20_ms() {
    let desk = Desk::new();
    let payload = desk.payload("git status", "default").to_string();
    let mut least = Duration::MAX;
    for _round in 0..3 {
        let (mut hooked, mut bare) = (Duration::MAX, Duration::MAX);
        for _ in 0..25 {
            let started = Instant::now();
            assert!(desk.send(desk.command(), &payload).stdout.is_empty());
            hooked = hooked.min(started.elapsed());
            let started = Instant::now();
            let mut cmd = desk.command();
            assert!(cmd.arg("--version").output().unwrap().status.success());
            bare = bare.min(started.elapsed());
        }
        least = least.min(hooked.saturating_sub(bare));
        if least < Duration::from_millis(20) {
            return;
        }
    }
    panic!("{least:?}");
}

/// The real one, without the folders of a real `claude`, which would be asked to register things.
fn path_without_claude() -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap();
    let has = |dir: &Path| {
        ["claude", "claude.exe", "claude.cmd"]
            .iter()
            .any(|name| dir.join(name).exists())
    };
    std::env::join_paths(std::env::split_paths(&path).filter(|dir| !has(dir))).unwrap()
}

#[test]
fn the_part_goes_in_and_out_and_status_and_doctor_know_it() {
    let desk = Desk::new();
    let run = |args: &[&str]| {
        let mut cmd = desk.command();
        cmd.env("PATH", path_without_claude());
        let out = cmd
            .args(args)
            .current_dir(desk.path("home"))
            .output()
            .unwrap();
        let all = [out.stdout, out.stderr].concat();
        (out.status.code(), String::from_utf8(all).unwrap())
    };
    let settings = desk.path(USER);
    let mine = json!({"model": "x", "hooks": {"PreToolUse": [
        {"matcher": "Bash", "hooks": [{"type": "command", "command": "mine"}]}
    ]}});
    let before = serde_json::to_string_pretty(&mine).unwrap();
    std::fs::write(&settings, &before).unwrap();
    let now =
        || -> Value { serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap() };

    let (code, text) = run(&["add", "memory"]);
    assert_eq!(code, Some(0), "{text}");
    let group = &now()["hooks"]["PreToolUse"][1];
    assert_eq!(group["matcher"], "Bash|PowerShell");
    assert_eq!(
        group["hooks"][0]["args"],
        json!(["hook", "claude", "memory"])
    );
    assert!(now()["hooks"].get("Stop").is_none(), "only its own hook");
    run(&["add", "memory"]);
    assert_eq!(now()["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
    let on = |text: &str| {
        let line = text.lines().find(|l| l.contains(" memory "));
        line.unwrap_or_else(|| panic!("{text}"))
            .trim()
            .starts_with("on ")
    };
    assert!(on(&run(&["add"]).1));
    let status = run(&["status"]).1;
    assert!(status.contains("memory"), "{status}");

    // With the checks in the same file, each part takes out only its own.
    let (code, text) = run(&["add", "claude"]);
    assert_eq!(code, Some(0), "{text}");
    let (code, text) = run(&["remove", "claude"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(on(&run(&["add"]).1), "{}", now());

    std::fs::write(&settings, &before).unwrap();
    let doctor = run(&["doctor"]).1;
    assert!(doctor.contains("preci add memory"), "{doctor}");
    let (code, text) = run(&["add", "memory"]);
    assert_eq!(code, Some(0), "{text}");
    let (code, text) = run(&["remove", "memory"]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(now(), mine);
    assert!(!on(&run(&["add"]).1));
}

#[test]
fn without_claude_code_the_part_says_what_to_do() {
    let desk = Desk::new();
    let mut cmd = desk.command();
    std::fs::remove_dir(desk.path("home/.claude")).unwrap();
    cmd.env_remove("CLAUDE_CONFIG_DIR");
    let out = cmd.args(["add", "memory"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("Claude Code was not found"), "{text}");
    assert!(text.contains("`preci -- <command>`"), "{text}");
    assert!(!Path::new(&desk.path("home/.claude")).exists());
}
