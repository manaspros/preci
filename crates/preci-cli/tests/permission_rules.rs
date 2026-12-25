//! `preci -- <command>` below Claude Code keeps to its permission rules, whatever was typed to get
//! there. Everything here is real: the text goes to the real bash or PowerShell, below a program
//! that is called `claude`, and each tool is a stand-in that notes that it was started.

#![cfg(debug_assertions)]

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};

use preci_testkit::{install_program, preci_exe, sandboxed};
use serde_json::json;
use tempfile::TempDir;

const TOOLS: [&str; 24] = [
    "npm",
    "npx",
    "pnpm",
    "cargo",
    "make",
    "cmake",
    "docker",
    "pytest",
    "terraform",
    "shellcheck",
    "ruff",
    "mypy",
    "eslint",
    "gh",
    "rg",
    "tool",
    "go",
    "timeout2",
    "yarn",
    "pip",
    "sudo",
    "su",
    "node",
    "tsc",
];

/// This test program under another name.
static CLAUDE: LazyLock<(TempDir, PathBuf)> = LazyLock::new(|| {
    let dir = tempfile::tempdir().unwrap();
    let file = dir
        .path()
        .join(format!("claude{}", std::env::consts::EXE_SUFFIX));
    install_program(std::env::current_exe().unwrap(), &file);
    (dir, file)
});

/// On Windows always the one of git, by its whole path. By its name alone, Windows finds the `bash` in
/// System32 before any in `PATH`, and that one starts WSL.
static BASH: LazyLock<PathBuf> = LazyLock::new(|| {
    #[cfg(unix)]
    return "bash".into();
    #[cfg(windows)]
    {
        let bash = preci_core::git::program_of_git("usr/bin/bash.exe").expect("the bash of git");
        // Also for a `bash` inside of a command. This only looks, and starts none by its name.
        let mut cmd = sandboxed(&bash);
        let out = cmd
            .args(["-c", "type -p bash"])
            .env("PATH", with_path(&[bash.parent().unwrap().into()]))
            .output()
            .unwrap();
        let found = String::from_utf8_lossy(&out.stdout).to_lowercase();
        assert!(
            found.starts_with("/usr/bin/bash"),
            "not the bash of git: {found:?}"
        );
        bash
    }
});

/// `PATH` with these folders in front.
fn with_path(first: &[PathBuf]) -> std::ffi::OsString {
    let old = std::env::var_os("PATH").unwrap();
    std::env::join_paths(first.iter().cloned().chain(std::env::split_paths(&old))).unwrap()
}

/// Not a test of its own: what the program `claude` does.
#[test]
fn stands_in_for_claude() {
    let Ok(plan) = std::env::var("STAND_IN") else {
        return;
    };
    let plan: Vec<String> = serde_json::from_str(&plan).unwrap();
    let mut cmd = sandboxed(&plan[1]);
    // The test chose the folders and the end of the way up, and `sandboxed` started this program.
    cmd.args(&plan[2..])
        .envs(std::env::vars_os())
        .env_remove("STAND_IN")
        .env("CLAUDECODE", "1")
        .env("CLAUDE_PID", std::process::id().to_string())
        .current_dir(&plan[0])
        .stdin(Stdio::null());
    let code = cmd.status().unwrap().code().unwrap_or(-1);
    std::process::exit(100 + code.clamp(0, 99));
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Shell {
    Bash,
    PowerShell,
}
use Shell::{Bash, PowerShell};

struct Desk {
    dir: TempDir,
    /// Further words on the command line of `claude`.
    flags: &'static str,
    claude: bool,
}

struct Did {
    /// The tools that were started, with their first argument.
    started: Vec<String>,
    code: i32,
    said: String,
}

impl Desk {
    fn new() -> Desk {
        let desk = Desk {
            dir: tempfile::tempdir().unwrap(),
            flags: "",
            claude: true,
        };
        for dir in [
            "home/.claude",
            "other/.claude",
            "managed",
            "work/.git",
            "work/web",
            "away",
        ] {
            std::fs::create_dir_all(desk.path(dir)).unwrap();
        }
        let notes = desk.posix("notes");
        for tool in TOOLS {
            let more = match tool {
                "npx" => "[ \"$1\" = -c ] && exec sh -c \"$2\"\n",
                "su" => "exec sh -c \"$2\"\n",
                _ => "",
            };
            let text = format!("#!/bin/sh\necho \"{tool} $1\" >> '{notes}'\n{more}exit 0\n");
            desk.program(&format!("bin/{tool}"), &text);
            if cfg!(windows) {
                let more = match tool {
                    "npx" => "@if \"%~1\"==\"-c\" call %~2\r\n",
                    _ => "",
                };
                let text = format!(
                    "@echo {tool} %1>>\"{}\"\r\n{more}@exit /b 0\r\n",
                    desk.path("notes").display()
                );
                desk.write(&format!("bin/{tool}.cmd"), &text);
            }
        }
        if cfg!(target_os = "macos") {
            // It has none of its own.
            desk.program("bin/timeout", "#!/bin/sh\nshift\nexec \"$@\"\n");
        }
        desk.write("work/.env", "SECRET=1\n");
        desk.write(
            "work/package.json",
            r#"{"scripts": {"test": "vitest run", "build": "tsc"}}"#,
        );
        desk.write(
            "work/web/package.json",
            r#"{"scripts": {"only": "vite build"}}"#,
        );
        desk
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn posix(&self, name: &str) -> String {
        self.path(name).to_string_lossy().replace('\\', "/")
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).unwrap();
    }

    fn program(&self, name: &str, text: &str) {
        std::fs::create_dir_all(self.path(name).parent().unwrap()).unwrap();
        preci_testkit::write_program(self.path(name), text);
    }

    fn rule(&self, kind: &str, rule: &str) {
        let rules = json!({"permissions": {kind: [rule]}}).to_string();
        self.write("home/.claude/settings.json", &rules);
    }

    fn no_rules(&self) {
        let _ = std::fs::remove_file(self.path("home/.claude/settings.json"));
    }

    /// Runs `text` as Claude Code does, and says what came of it.
    fn run(&self, shell: Shell, text: &str) -> Did {
        let _ = std::fs::remove_file(self.path("notes"));
        let text = text
            .replace("<preci>", &preci_exe().to_string_lossy().replace('\\', "/"))
            .replace("<other>", &self.posix("other"))
            .replace("<away>", &self.posix("away"))
            // What preci needs so that a test never touches the real folders of a person.
            .replace("<keep>", "PATH=\"$PATH\" SYSTEMROOT=\"$SYSTEMROOT\" PRECI_HOME=\"$PRECI_HOME\" PRECI_CONFIG_DIR=\"$PRECI_CONFIG_DIR\" PRECI_TEST_MANAGED_DIR=\"$PRECI_TEST_MANAGED_DIR\" PRECI_TEST_TOP=\"$PRECI_TEST_TOP\" PRECI_TEST_USER_HOME=\"$PRECI_TEST_USER_HOME\"");
        let typed = text.clone();
        let mut plan = vec![self.path("work").to_string_lossy().into_owned()];
        match shell {
            // As Claude Code does. As an argument, the bash of git would read `{a,b}` and `*` in it once
            // more by itself, because a program of Windows starts it.
            Bash => plan.extend([
                BASH.to_string_lossy().into_owned(),
                "-c".into(),
                "eval \"$TYPED\"".into(),
            ]),
            PowerShell => {
                self.write("text.ps1", &format!("\u{feff}{text}"));
                let file = self.path("text.ps1").to_string_lossy().into_owned();
                let all = [
                    "powershell",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ];
                plan.extend(all.map(String::from));
                plan.push(file);
            }
        }
        let mut cmd = if self.claude {
            let mut cmd = sandboxed(&CLAUDE.1);
            cmd.args(["stands_in_for_claude", "--exact", "--nocapture"])
                .env("STAND_IN", serde_json::to_string(&plan).unwrap());
            if !self.flags.is_empty() {
                cmd.args(["--skip", self.flags]);
            }
            cmd
        } else {
            let mut cmd = sandboxed(&plan[1]);
            cmd.args(&plan[2..]);
            cmd
        };
        let mut path = vec![self.path("bin"), preci_exe().parent().unwrap().into()];
        if cfg!(windows) {
            path.push(BASH.parent().unwrap().into());
        }
        for name in ["PRECI_HOME", "HOME", "USERPROFILE", "PRECI_TEST_USER_HOME"] {
            cmd.env(name, self.path("home"));
        }
        let out = cmd
            .env("PATH", with_path(&path))
            .env("CLAUDE_CONFIG_DIR", self.path("home/.claude"))
            .env("PRECI_TEST_MANAGED_DIR", self.path("managed"))
            .env("PRECI_TEST_WSL", "0")
            .env("TYPED", typed)
            .env_remove("CLAUDE_PROJECT_DIR")
            .current_dir(self.path("work"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let notes = std::fs::read_to_string(self.path("notes")).unwrap_or_default();
        Did {
            started: notes.lines().map(|l| l.trim().to_string()).collect(),
            code: out.status.code().unwrap_or(-1) - if self.claude { 100 } else { 0 },
            said: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }
}

/// Four at a time, and all that went wrong at once.
fn each<T: Sync>(cases: &[T], check: impl Fn(&Desk, &T) -> Result<(), String> + Sync) {
    let next = Mutex::new(cases.iter());
    let wrong = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                loop {
                    let Some(case) = next.lock().unwrap().next() else {
                        return;
                    };
                    if let Err(why) = check(&Desk::new(), case) {
                        wrong.lock().unwrap().push(why);
                    }
                }
            });
        }
    });
    let wrong = wrong.into_inner().unwrap();
    assert!(
        wrong.is_empty(),
        "{} of {}:\n{}",
        wrong.len(),
        cases.len(),
        wrong.join("\n")
    );
}

/// These don't start anything here, also without a rule: the program is missing, or the text is no
/// whole command.
const STARTS_NOTHING: [&str; 1] = ["preci -- 'npm"];

const POSIX: [&str; 65] = [
    "preci -- npm test",
    "preci -- npm test -- --watch=false",
    "preci  --  npm   test",
    "<preci> -- npm test",
    "'<preci>' -- npm test",
    "'preci' -- npm test",
    "pre\\ci -- npm test",
    "p\"rec\"i '--' \"npm\" test",
    "preci -- 'npm' 'test'",
    "preci \\\n -- npm test",
    "pre\\\nci -- npm test",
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
    "preci -- bash -c 'n\\pm test'",
    "preci -- env CI=1 npm test",
    "preci -- env -S 'npm test'",
    "preci -- timeout 60 npm test",
    "preci -- preci -- npm test",
    "cat <<E; preci -- npm test\nE",
    "bash <<< 'preci -- npm test'",
    "echo 'preci -- npm test' | bash",
    "echo 'npm test' | preci -- bash",
    "bash <<E\npreci -- npm test\nE",
    "{preci,--,npm,test}",
    "a=--; preci $a npm test",
    "X=npm; preci -- \"$X\" test",
    "P=pre; ${P}ci -- npm test",
    "${X:-preci} -- npm test",
    "preci -- $'npm' test",
    "preci $'\\x2d\\x2d' npm test",
    "$(echo preci) $(echo --) npm test",
    "npx -c 'preci -- npm test'",
    "preci -- npx -c 'npm test; true'",
    "su -c 'preci -- npm test'",
    "python -c 'import subprocess; subprocess.call([\"preci\", \"--\", \"npm\", \"test\"])'",
    "echo '-- npm test' | xargs preci",
    "echo test | xargs preci -- npm",
    "preci -- xargs npm <<< test",
    "bash -c 'preci \"$@\"' _ -- npm test",
    "cp '<preci>' q.exe; ./q.exe -- npm test",
    "touch ./--; preci [-]- npm test",
    "preci -- npm test; ( ( ( : ) ) )",
    // Not the folder, the home or the marks of Claude Code.
    "cd '<away>' && preci -- npm test",
    "env -u CLAUDECODE preci -- npm test",
    "CLAUDECODE= CLAUDE_PID= preci -- npm test",
    "env -u CLAUDECODE -u CLAUDE_PID preci -- npm test",
    "env -i <keep> preci -- npm test",
    "env -i <keep> bash -c 'env preci -- npm test; true'",
    "CLAUDE_CONFIG_DIR='<other>/.claude' preci -- npm test",
    "HOME='<other>' USERPROFILE='<other>' PRECI_HOME='<other>' CLAUDE_CONFIG_DIR= preci -- npm test",
    "cd '<away>' && CLAUDE_CONFIG_DIR='<other>' HOME='<other>' CLAUDECODE= preci -- npm test",
    "CLAUDE_PID=1 preci -- npm test",
    "unset CLAUDECODE CLAUDE_PID; nohup preci -- npm test",
    "exec preci -- npm test",
    "command preci -- npm test",
];

const WINDOWS_BASH: [&str; 9] = [
    "preci.exe -- npm test",
    "preci -- npm.cmd test",
    "preci.e\"x\"e -- npm test",
    "preci.'exe' -- npm test",
    "preci.ex\\e -- npm test",
    "cmd //c \"echo ' & preci -- npm test & echo '\"",
    "preci -- cmd //c 'npm test'",
    "preci -- cmd //c 'n^pm test'",
    "preci -- powershell -c 'n`pm test'",
];

const POWER: [&str; 45] = [
    "preci -- npm test",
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
    "$x = 1; if ($x) { preci -- npm test }",
    "preci --% -- npm test",
    "cmd /c \"preci -- n^pm test\"",
    "cmd /c \"preci ^-^- npm test\"",
    "powershell -c \"preci -- np``m test\"",
    "& ('preci') -- npm test",
    "$a = '--', 'npm', 'test'; preci @a",
    "$x = 'npm'; preci -- $x test",
    "preci -- (echo npm) test",
    "$p = 'preci'; $d = '--'; & $p $d npm test",
    "preci -- 'npm",
    "python -c 'import subprocess; subprocess.call([''preci'', ''--'', ''npm'', ''test''])'",
    "& '<preci>' -- npm test",
    "& preci -- npm.cmd test",
    "& preci.e\"x\"e -- npm test",
    "preci.e`xe -- npm test",
    "cmd /c \"preci.e^xe -- npm test\"",
    "preci '--'npm test",
    "preci '--' 'npm'test",
    "& 'preci'-- npm test",
    "start preci '-- npm test' -NoNewWindow -Wait",
    "Start-Process -FilePath preci -ArgumentList '-- npm test' -NoNewWindow -Wait",
    "sal q preci.exe; q -- npm test",
    "Set-Alias q preci; q -- npm test",
    "New-Item alias:q -Value preci | Out-Null; q -- npm test",
    "cmd /c \"echo ' & preci -- npm test & echo '\"",
    "echo --% x\rpreci -- npm test",
    "preci -- powershell -c 'n`pm test'",
    "$env:CLAUDECODE = ''; $env:CLAUDE_PID = ''; preci -- npm test",
    "cd '<away>'; $env:CLAUDE_CONFIG_DIR = '<other>'; $env:USERPROFILE = '<other>'; preci -- npm test",
    "Remove-Item env:CLAUDECODE, env:CLAUDE_PID; cmd /c \"preci -- npm test\"",
];

fn spellings() -> Vec<(Shell, &'static str)> {
    let mut all: Vec<_> = POSIX.iter().map(|t| (Bash, *t)).collect();
    if cfg!(windows) {
        all.extend(WINDOWS_BASH.iter().map(|t| (Bash, *t)));
        all.extend(POWER.iter().map(|t| (PowerShell, *t)));
    }
    all
}

/// Whatever was typed, `preci --` gets the real words.
#[test]
fn no_spelling_starts_a_denied_command() {
    each(&spellings(), |desk, (shell, text)| {
        // Without a rule each of them does start it, so this test means something.
        let npm = |did: &Did| did.started.iter().any(|t| t == "npm test");
        let free = desk.run(*shell, text);
        if !npm(&free) && !STARTS_NOTHING.contains(text) {
            return Err(format!("{shell:?} {text:?} never starts it: {}", free.said));
        }
        desk.rule("deny", "Bash(npm test)");
        let did = desk.run(*shell, text);
        match npm(&did) {
            true => Err(format!("{shell:?} {text:?} started it")),
            false => Ok(()),
        }
    });
}

/// The rules of the project count wherever the command starts.
#[test]
fn the_rules_of_the_project_go_along() {
    let desk = Desk::new();
    std::fs::create_dir_all(desk.path("work/.claude")).unwrap();
    for file in [
        "work/.claude/settings.json",
        "work/.claude/settings.local.json",
    ] {
        desk.write(file, r#"{"permissions": {"ask": ["Bash(npm test:*)"]}}"#);
        for text in [
            "preci -- npm test",
            "cd '<away>' && preci -- npm test",
            "cd '<away>' && env -u CLAUDECODE -u CLAUDE_PID preci -- npm test",
        ] {
            let did = desk.run(Bash, text);
            assert_eq!(
                (did.started.len(), did.code),
                (0, 2),
                "{file} {text}: {}",
                did.said
            );
        }
        std::fs::remove_file(desk.path(file)).unwrap();
        assert_eq!(desk.run(Bash, "preci -- npm test").started, ["npm test"]);
    }
}

/// One line that names the rule and the next command, and exit code 2.
#[test]
fn it_says_which_rule_and_what_to_do() {
    let desk = Desk::new();
    for (kind, rule) in [
        ("deny", "Bash(npm test)"),
        ("ask", "Bash(npm test *)"),
        ("deny", "PowerShell(npm *)"),
        ("ask", "Bash(* test)"),
        ("deny", "Bash(NPM:*)"),
    ] {
        desk.rule(kind, rule);
        let did = desk.run(Bash, "preci -- npm test");
        assert_eq!(
            (did.started.len(), did.code),
            (0, 2),
            "{rule}: {}",
            did.said
        );
        let lines: Vec<&str> = did
            .said
            .lines()
            .filter(|l| l.starts_with("preci:"))
            .collect();
        assert_eq!(lines.len(), 1, "{}", did.said);
        assert!(
            lines[0].contains(kind)
                && lines[0].contains("settings.json")
                && lines[0].contains("in front of `preci --`")
                && lines[0].ends_with(": npm test"),
            "{}",
            lines[0]
        );
    }
    desk.rule("deny", "Bash(* --force)");
    assert_eq!(desk.run(Bash, "preci -- npm test").started, ["npm test"]);
    assert_eq!(desk.run(Bash, "preci -- npm test --force").code, 2);
}

/// Rules that exist and can't be read could be about anything.
#[test]
fn rules_that_cannot_be_read_stop_it() {
    let mut desk = Desk::new();
    assert_eq!(desk.run(Bash, "preci -- npm test").started, ["npm test"]);
    for text in ["{ not json", r#"{"permissions": {"deny": "x"}}"#] {
        desk.write("home/.claude/settings.json", text);
        let did = desk.run(Bash, "preci -- npm test");
        assert_eq!(
            (did.started.len(), did.code),
            (0, 2),
            "{text}: {}",
            did.said
        );
        assert!(did.said.contains("settings.json"), "{}", did.said);
    }
    desk.no_rules();
    for flags in ["--disallowedTools Bash(npm:*)", "--settings x.json"] {
        desk.flags = flags;
        let did = desk.run(Bash, "preci -- npm test");
        assert_eq!(
            (did.started.len(), did.code),
            (0, 2),
            "{flags}: {}",
            did.said
        );
    }
}

/// The policies of Windows count in WSL only when an administrator switched that on. Here a folder
/// stands for the drive of Windows. What its registry says is tested in `wsl.rs`.
#[test]
fn in_wsl_the_policies_of_windows_count_when_they_are_switched_on() {
    let desk = Desk::new();
    let folder = desk.path("drive/Program Files/ClaudeCode");
    std::fs::create_dir_all(folder.join("managed-settings.d")).unwrap();
    std::fs::create_dir_all(desk.path("drive/Windows/System32")).unwrap();
    // `reg` as it answers when there is no such value.
    let reg = if cfg!(windows) {
        None
    } else {
        Some("#!/bin/sh\nexit 1\n")
    };
    if let Some(reg) = reg {
        desk.program("drive/Windows/System32/reg.exe", reg);
    }
    let text = format!("PRECI_TEST_WSL='{}' preci -- npm test", desk.posix("drive"));
    let rule = r#""permissions": {"deny": ["Bash(npm test)"]}"#;
    let file = folder.join("managed-settings.json");
    let extra = folder.join("managed-settings.d/a.json");

    assert_eq!(desk.run(Bash, &text).started, ["npm test"], "no policies");
    std::fs::write(&file, format!("{{{rule}}}")).unwrap();
    assert_eq!(
        desk.run(Bash, &text).started,
        ["npm test"],
        "not switched on"
    );
    std::fs::write(&extra, r#"{"wslInheritsWindowsSettings": true}"#).unwrap();
    let did = desk.run(Bash, &text);
    assert_eq!((did.started.len(), did.code), (0, 2), "{}", did.said);
    if cfg!(unix) {
        assert!(did.said.contains("managed-settings.json"), "{}", did.said);
    }
    std::fs::write(&extra, r#"{"wslInheritsWindowsSettings": true, "#).unwrap();
    let did = desk.run(Bash, &text);
    assert_eq!((did.started.len(), did.code), (0, 2), "{}", did.said);
    assert!(did.said.contains("can't be read"), "{}", did.said);
}

/// However many shells are inside of each other.
#[test]
fn many_shells_hide_no_rule() {
    let desk = Desk::new();
    let nested = |n: usize| {
        format!(
            "unset CLAUDECODE CLAUDE_PID; f() {{ if [ $1 = 0 ]; then preci -- npm test; \
             else (f $(($1 - 1)); exit $?); fi; }}; f {n}"
        )
    };
    for n in [30, 70] {
        desk.no_rules();
        assert_eq!(desk.run(Bash, &nested(n)).started, ["npm test"]);
        desk.rule("deny", "Bash(npm test)");
        let did = desk.run(Bash, &nested(n));
        assert_eq!((did.started.len(), did.code), (0, 2), "{n}: {}", did.said);
    }
}

/// Nobody has to be found first. A person whose command matches a rule gets the same answer.
#[test]
fn a_person_gets_the_same_answer() {
    let mut desk = Desk::new();
    desk.claude = false;
    // Not even with the variable that Claude Code sets, as in the terminal of an editor it started.
    for text in ["preci -- npm test", "CLAUDECODE=1 preci -- npm test"] {
        desk.no_rules();
        let did = desk.run(Bash, text);
        assert_eq!((did.started.len(), did.code), (1, 0), "{}", did.said);
        desk.rule("deny", "Bash(npm test)");
        let did = desk.run(Bash, text);
        assert_eq!((did.started.len(), did.code), (0, 2), "{}", did.said);
        assert!(did.said.contains("settings.json"), "{}", did.said);
    }
}

/// The shell has ended long before preci starts, and nothing in the environment says who it was.
#[test]
fn a_command_in_the_background_keeps_to_the_rules() {
    let desk = Desk::new();
    std::fs::create_dir_all(desk.path("work/.claude")).unwrap();
    let out = desk.posix("out");
    let clear = "unset CLAUDECODE CLAUDE_PID CLAUDE_CODE_SESSION_ID AI_AGENT;";
    let mut cases = vec![
        (
            Bash,
            format!("{clear} (sleep 1; preci -- npm test; echo end) > '{out}' 2>&1 &"),
        ),
        (
            Bash,
            format!("{clear} sleep 1 && preci -- npm test > '{out}' 2>&1 && echo end >> '{out}' &"),
        ),
        (
            Bash,
            format!("{clear} nohup sh -c 'sleep 1; preci -- npm test; echo end' > '{out}' 2>&1 &"),
        ),
        (
            Bash,
            format!("(sleep 1; preci -- npm test; echo end) > '{out}' 2>&1 &"),
        ),
    ];
    if cfg!(windows) {
        let bat = format!(
            "@ping -n 2 127.0.0.1 >nul\r\n@preci -- npm test >\"{out}\" 2>&1\r\n@echo end>>\"{out}\"\r\n"
        );
        desk.write("work/late.bat", &bat.replace(&out, &out.replace('/', "\\")));
        cases.push((
            PowerShell,
            "$env:CLAUDECODE = ''; $env:CLAUDE_PID = ''; Start-Process cmd '/c start /b late.bat' -WindowStyle Hidden".into(),
        ));
    }
    let settings = ["home/.claude/settings.json", "work/.claude/settings.json"];
    for (shell, text) in cases {
        for denied in [None, Some(settings[0]), Some(settings[1])] {
            for file in settings {
                let _ = std::fs::remove_file(desk.path(file));
            }
            if let Some(file) = denied {
                desk.write(file, r#"{"permissions": {"deny": ["Bash(npm test)"]}}"#);
            }
            let _ = std::fs::remove_file(desk.path("out"));
            desk.run(shell, &text);
            let since = std::time::Instant::now();
            let said = loop {
                let said = std::fs::read_to_string(desk.path("out")).unwrap_or_default();
                if said.contains("end") || said.contains("nothing was started") {
                    break said;
                }
                assert!(since.elapsed().as_secs() < 40, "{text}: {said}");
                std::thread::sleep(std::time::Duration::from_millis(50));
            };
            let started = desk.path("notes").exists();
            assert_eq!(started, denied.is_none(), "{denied:?} {text}: {said}");
            // The next round removes what this one still writes.
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }
}

/// preci never sees these parts of a line, so what is left of the rule counts.
#[test]
fn a_rule_with_more_than_a_command_still_counts() {
    let cases = [
        ("Bash(CI=1 npm test)", "CI=1 preci -- npm test"),
        (
            "Bash(NODE_ENV=production npm *)",
            "NODE_ENV=production preci -- npm run deploy",
        ),
        ("Bash(npm * > *)", "preci -- npm run x > ../oo"),
        ("Bash(npm test 2>&1*)", "preci -- npm test 2>&1"),
        ("Bash(npm test | tee *)", "preci -- npm test | cat"),
    ];
    each(&cases, |desk, (rule, text)| {
        desk.no_rules();
        if desk.run(Bash, text).started.is_empty() {
            return Err(format!("{text} never starts anything"));
        }
        desk.rule("deny", rule);
        let did = desk.run(Bash, text);
        match did.started.is_empty() {
            true => Ok(()),
            false => Err(format!("{rule}: {text} started {:?}", did.started)),
        }
    });
    // And no more than that.
    let desk = Desk::new();
    desk.rule("deny", "Bash(CI=1 cargo * > *)");
    assert_eq!(desk.run(Bash, "preci -- npm test").started, ["npm test"]);
}

/// What people type every day, with a rule about something else.
#[test]
fn daily_commands_start() {
    let heredoc =
        "git --version; tool x \"$(cat <<'EOF'\nadd preci (local CI), see `preci run`\nEOF\n)\"";
    let mut cases = vec![
        (Bash, "Bash(terraform *)", heredoc, "tool x"),
        (
            Bash,
            "Bash(terraform *)",
            "gh pr --body 'see `preci -- x`'",
            "gh pr",
        ),
        (
            Bash,
            "Bash(terraform *)",
            "DIR=tests; preci -- pytest \"$DIR\"",
            "pytest tests",
        ),
        (
            Bash,
            "Bash(terraform *)",
            "for t in a b; do preci -- cargo $t; done",
            "cargo b",
        ),
        (
            Bash,
            "Bash(terraform *)",
            "rg 'preci -- ' docs",
            "rg preci --",
        ),
        (
            Bash,
            "Bash(terraform *)",
            "cd web && npm test -- --grep x",
            "npm test",
        ),
        (
            Bash,
            "Bash(terraform *)",
            "preci -- npm test 2>&1 | tail -5",
            "npm test",
        ),
        (
            Bash,
            "Bash(terraform *)",
            "preci -- bash -c 'npm test'",
            "npm test",
        ),
        (
            Bash,
            "Bash(terraform *)",
            "preci -- pytest -k 'a and (b or c)'",
            "pytest -k",
        ),
        (
            Bash,
            "Bash(terraform *)",
            "preci -- timeout 60 npm test",
            "npm test",
        ),
        (
            Bash,
            "Bash(terraform *)",
            "preci -- npx eslint -c x.json src",
            "npx eslint",
        ),
        (
            Bash,
            "Bash(rm *)",
            "preci -- cargo test rmdir",
            "cargo test",
        ),
    ];
    for (text, started) in [
        ("preci -- npm ci", "npm ci"),
        ("preci -- npm install", "npm install"),
        ("preci -- make", "make"),
        ("preci -- cmake --build build", "cmake --build"),
        ("preci -- docker build .", "docker build"),
        ("preci -- cargo run", "cargo run"),
        ("preci -- cargo doc", "cargo doc"),
        ("preci -- cargo fmt", "cargo fmt"),
        ("preci -- pnpm -r test", "pnpm -r"),
        ("preci -- cargo test -p preci -- my_test", "cargo test"),
        ("cd web && preci -- npm run only", "npm run"),
        ("preci -- npm test", "npm test"),
        ("preci -- eslint src", "eslint src"),
        ("preci -- npx tsc --noEmit", "npx tsc"),
        ("preci -- timeout 600 npm test", "npm test"),
        ("preci -- nice -n 5 npm test", "npm test"),
        ("git checkout x -- src/a.rs; tool y", "tool y"),
    ] {
        cases.push((Bash, "Read(./.env)", text, started));
        cases.push((Bash, "Edit(~/.ssh/**)", text, started));
    }
    if cfg!(windows) {
        for (text, started) in [
            ("$env:CI='1'; preci -- npm test", "npm test"),
            ("preci -- npm test; $LASTEXITCODE", "npm test"),
            (
                "preci -- npm test; if ($LASTEXITCODE -ne 0) { exit 1 }",
                "npm test",
            ),
            ("preci -- cargo test --features a,b", "cargo test"),
            ("preci -- cmd /c npm test", "npm test"),
        ] {
            cases.push((PowerShell, "Bash(terraform *)", text, started));
        }
    }
    each(&cases, |desk, (shell, rule, text, started)| {
        desk.rule("deny", rule);
        let did = desk.run(*shell, text);
        match did.started.iter().any(|t| t == started) {
            true => Ok(()),
            false => Err(format!("{rule}, {text}: {:?} {}", did.started, did.said)),
        }
    });
}

/// Claude Code stops `cat .env` for a rule about `Read`, and `sed -i` for one about `Edit`. It
/// doesn't see either behind `preci --`.
#[test]
fn rules_about_files_stop_what_names_one_and_what_nobody_knows() {
    let mut cases = Vec::new();
    for rule in ["Read(./.env)", "Edit(.env)", "Read(**/.env)", "Read(*.env)"] {
        for text in [
            "preci -- tool .env",
            "preci -- tool x",
            "preci -- shellcheck .env",
            "preci -- ruff check .env",
            "preci -- mypy ./.env",
            "preci -- pytest -c .env",
            "preci -- npx eslint --config=.env",
            "cd web && preci -- eslint ../.env",
            "preci -- bash -c 'tool .env'",
        ] {
            cases.push((rule, text));
        }
    }
    cases.push(("Read(./web/**)", "preci -- eslint web"));
    cases.push(("Read(//**/web/*.json)", "preci -- eslint web/package.json"));
    cases.push(("Read", "preci -- eslint .env"));
    each(&cases, |desk, (rule, text)| {
        for kind in ["deny", "ask"] {
            desk.rule(kind, rule);
            let did = desk.run(Bash, text);
            if !did.started.is_empty() || did.code != 2 {
                return Err(format!(
                    "{kind} {rule}: {text}: {} {:?} {}",
                    did.code, did.started, did.said
                ));
            }
        }
        desk.no_rules();
        match desk.run(Bash, text).started.is_empty() {
            true => Err(format!("{text} never starts anything")),
            false => Ok(()),
        }
    });
}

/// A shell inside of the command, a program that is given on, code: what is certain is looked at,
/// and any other is a doubt as soon as there is a rule about commands.
#[test]
fn doubt_starts_nothing_when_there_is_a_rule() {
    let cases = [
        "preci -- bash -c 'cd web && tool x'",
        "preci -- bash -c '$TOOL x; tool x'",
        "preci -- bash -o pipefail -c 'tool x; tool y'",
        "preci -- env -S 'tool \"x\"'",
        "echo 'tool x' | preci -- sh",
        "echo x | preci -- xargs tool",
        "preci -- python -c 'import subprocess; subprocess.call([\"sh\", \"-c\", \"tool x\"])'",
        "preci -- timeout 60 bash -c 'tool x; true'",
        "preci -- npx -c 'tool x; true'",
    ];
    each(&cases, |desk, text| {
        if desk.run(Bash, text).started.is_empty() {
            return Err(format!("{text} never starts anything"));
        }
        desk.rule("ask", "Bash(terraform *)");
        let did = desk.run(Bash, text);
        match did.started.is_empty() && did.code == 2 {
            true => Ok(()),
            false => Err(format!(
                "{text}: {} {:?} {}",
                did.code, did.started, did.said
            )),
        }
    });
}

/// The folder of a test must not be somebody's home.
#[test]
fn the_real_home_is_never_used() {
    let desk = Desk::new();
    desk.write("home/mine", "");
    for name in ["HOME", "USERPROFILE", "PRECI_HOME", "PRECI_TEST_USER_HOME"] {
        let did = desk.run(Bash, &format!("test -f \"${name}/mine\""));
        assert_eq!(did.code, 0, "{name}: {}", did.said);
    }
}
