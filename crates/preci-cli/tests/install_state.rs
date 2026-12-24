//! What setup, add, remove, doctor and status say must match what is really installed, not what
//! the install record remembers. Everything runs through the real binary in throwaway folders,
//! with a stub `claude` that keeps one MCP registration the way the real command does.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use preci_testkit::{FixtureRepo, fixture};
use serde_json::Value;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

/// Keeps `mcpServers.preci` in `.claude.json` (or `.mcp.json`), refuses a second `mcp add` and a
/// `mcp remove` of something that is not there, and logs its calls.
#[cfg(windows)]
const STUB: &str = r#"@echo off
setlocal
echo %*>> "%~dp0claude-calls.txt"
set "F=%USERPROFILE%\.claude.json"
if not "%CLAUDE_CONFIG_DIR%"=="" set "F=%CLAUDE_CONFIG_DIR%\.claude.json"
if not "%CLAUDE_CONFIG_DIR%"=="" if not exist "%CLAUDE_CONFIG_DIR%" mkdir "%CLAUDE_CONFIG_DIR%"
if "%2"=="add" goto add
if "%5"=="project" set "F=.mcp.json"
findstr /c:"command" "%F%" >nul 2>nul
if errorlevel 1 goto gone
>"%F%" echo {"mcpServers":{}}
exit /b 0
:gone
echo No MCP server named "preci" in %5 scope>&2
exit /b 1
:add
if "%6"=="project" set "F=.mcp.json"
findstr /c:"command" "%F%" >nul 2>nul
if not errorlevel 1 goto there
set "P=%~9"
set "P=%P:\=/%"
>"%F%" echo {"mcpServers":{"preci":{"type":"stdio","command":"%P%","args":["mcp"],"env":{}}}}
exit /b 0
:there
echo MCP server preci already exists in %6 config>&2
exit /b 1
"#;

#[cfg(unix)]
const STUB: &str = r#"#!/bin/sh
echo "$@" >> "$(dirname "$0")/claude-calls.txt"
F="${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json"
[ -n "$CLAUDE_CONFIG_DIR" ] && mkdir -p "$CLAUDE_CONFIG_DIR"
if [ "$2" = add ]; then
  [ "$6" = project ] && F=.mcp.json
  if grep -q command "$F" 2>/dev/null; then
    echo "MCP server preci already exists in $6 config" >&2
    exit 1
  fi
  printf '{"mcpServers":{"preci":{"type":"stdio","command":"%s","args":["mcp"],"env":{}}}}\n' "$9" > "$F"
else
  [ "$5" = project ] && F=.mcp.json
  if ! grep -q command "$F" 2>/dev/null; then
    echo "No MCP server named \"preci\" in $5 scope" >&2
    exit 1
  fi
  echo '{"mcpServers":{}}' > "$F"
fi
"#;

struct Env {
    tmp: tempfile::TempDir,
    exe: PathBuf,
    claude: bool,
    vars: Vec<(&'static str, PathBuf)>,
}

struct Out {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Out {
    fn all(&self) -> String {
        format!("exit {:?}\n{}\n{}", self.code, self.stdout, self.stderr)
    }
    #[track_caller]
    fn has(&self, needle: &str) -> &Out {
        assert!(
            self.stdout.contains(needle) || self.stderr.contains(needle),
            "expected `{needle}` in:\n{}",
            self.all()
        );
        self
    }
    #[track_caller]
    fn lacks(&self, needle: &str) -> &Out {
        assert!(
            !self.stdout.contains(needle) && !self.stderr.contains(needle),
            "did not expect `{needle}` in:\n{}",
            self.all()
        );
        self
    }
    #[track_caller]
    fn exits(&self, code: i32) -> &Out {
        assert_eq!(self.code, Some(code), "{}", self.all());
        self
    }
}

/// PATH without any folder that holds a real `claude` or `codex`.
fn clean_path() -> Vec<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|d| {
            !["claude", "codex"].iter().any(|n| {
                ["", ".exe", ".cmd", ".bat", ".ps1"]
                    .iter()
                    .any(|x| d.join(format!("{n}{x}")).is_file())
            })
        })
        .collect()
}

impl Env {
    fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        for d in ["home", "cfg", "bin"] {
            fs::create_dir_all(tmp.path().join(d)).unwrap();
        }
        let stub = tmp.path().join("bin").join(if cfg!(windows) {
            "claude.cmd"
        } else {
            "claude"
        });
        #[cfg(windows)]
        fs::write(&stub, STUB.replace('\n', "\r\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&stub, STUB).unwrap();
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Env {
            tmp,
            exe: preci_testkit::preci_exe(),
            claude: true,
            vars: vec![],
        }
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }
    fn record(&self) -> PathBuf {
        self.tmp
            .path()
            .join("cfg")
            .join("preci")
            .join("installed.json")
    }
    fn settings_toml(&self) -> PathBuf {
        self.tmp
            .path()
            .join("cfg")
            .join("preci")
            .join("settings.toml")
    }
    fn settings(&self) -> PathBuf {
        self.home().join(".claude").join("settings.json")
    }
    fn skill(&self) -> PathBuf {
        self.home().join(".claude/skills/preci/SKILL.md")
    }
    fn calls(&self) -> String {
        fs::read_to_string(self.tmp.path().join("bin/claude-calls.txt")).unwrap_or_default()
    }

    /// Another copy of preci, in `dir` under the temp folder.
    fn copy_preci(&self, dir: &str) -> PathBuf {
        let from = preci_testkit::preci_exe();
        let to = self.tmp.path().join(dir).join(from.file_name().unwrap());
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        if fs::hard_link(&from, &to).is_err() {
            fs::copy(&from, &to).unwrap();
        }
        to
    }

    fn cmd(&self, dir: &Path, args: &[&str]) -> Command {
        let mut path = vec![self.exe.parent().unwrap().to_path_buf()];
        if self.claude {
            path.insert(0, self.tmp.path().join("bin"));
        }
        path.extend(clean_path());
        let mut cmd = preci_testkit::sandboxed(&self.exe);
        cmd.args(args)
            .current_dir(dir)
            .env("PRECI_CONFIG_DIR", self.tmp.path().join("cfg"))
            .env("PRECI_HOME", self.home())
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("NO_COLOR", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("PATH", std::env::join_paths(path).unwrap());
        for v in AGENT_ENV {
            cmd.env_remove(v);
        }
        for (k, v) in &self.vars {
            cmd.env(k, v);
        }
        cmd
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Out {
        run(self.cmd(dir, args))
    }

    #[track_caller]
    fn ok(&self, dir: &Path, args: &[&str]) -> Out {
        let out = self.run(dir, args);
        out.exits(0);
        out
    }

    /// The guided setup with `ticked` standing in for the menu.
    fn setup(&self, dir: &Path, ticked: &str) -> Out {
        let mut cmd = self.cmd(dir, &[]);
        cmd.env("PRECI_TEST_SETUP_SELECTION", ticked);
        run(cmd)
    }
}

fn run(mut cmd: Command) -> Out {
    let out = cmd.output().unwrap();
    Out {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn repo() -> FixtureRepo {
    fixture("node-vitest")
}

fn hook_file(fx: &FixtureRepo) -> PathBuf {
    fx.repo.common_dir.join("hooks").join("pre-push")
}

fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn append(p: &Path, text: &str) {
    fs::write(p, format!("{}{text}", read(p))).unwrap();
}

fn json(p: &Path) -> Value {
    serde_json::from_str(&read(p)).unwrap()
}

/// How often `needle` is an argument of a hook in the settings file.
fn hooks_calling(p: &Path, sub: &str) -> usize {
    if !p.exists() {
        return 0;
    }
    read(p).matches(&format!("\"{sub}\"")).count()
}

/// Every file under `dir` that holds `needle`.
fn files_with(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = vec![];
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            found.extend(files_with(&p, needle));
        } else if fs::read(&p).is_ok_and(|b| String::from_utf8_lossy(&b).contains(needle)) {
            found.push(p);
        }
    }
    found
}

// ---- C1: the user's edits to a file preci wrote ------------------------------------------

#[test]
fn c1_doctor_fix_never_touches_a_file_the_user_changed() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["add", "git-hook"]);
    env.ok(dir, &["add", "claude"]);
    append(&hook_file(&fx), "echo my own line\n");
    append(&env.skill(), "my own note\n");

    let out = env.run(dir, &["doctor"]);
    out.has("you changed").lacks("missing");
    env.run(dir, &["doctor", "--fix"]);
    assert!(read(&hook_file(&fx)).contains("echo my own line"));
    assert!(read(&env.skill()).contains("my own note"));

    // Also when the same part needs another repair.
    fs::write(env.settings(), "{}").unwrap();
    env.run(dir, &["doctor", "--fix"]);
    assert_eq!(hooks_calling(&env.settings(), "pre-tool-use"), 1);
    assert!(read(&env.skill()).contains("my own note"));
    // And when setup installs the part again.
    fs::write(env.settings(), "{}").unwrap();
    env.setup(dir, "claude,guard,git-hook");
    assert!(read(&env.skill()).contains("my own note"));
    assert!(read(&hook_file(&fx)).contains("echo my own line"));
}

#[test]
fn c1_an_asked_for_replacement_is_backed_up_and_the_path_is_printed() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["add", "git-hook"]);
    // A line beside preci's stays, and preci says so.
    append(&hook_file(&fx), "echo my own line\n");
    let out = env.ok(dir, &["add", "git-hook"]);
    out.has("lines that are not preci's");
    assert!(read(&hook_file(&fx)).contains("echo my own line"));
    // A hook that no longer calls preci has to be replaced to work.
    fs::write(
        hook_file(&fx),
        "#!/bin/sh\n# preci-managed\necho my own line\n",
    )
    .unwrap();
    let out = env.ok(dir, &["add", "git-hook"]);
    assert!(!read(&hook_file(&fx)).contains("echo my own line"));
    let kept = files_with(&env.tmp.path().join("cfg"), "echo my own line");
    assert_eq!(kept.len(), 1, "{kept:?}");
    out.has(&kept[0].display().to_string());
    // Later commands do not clean it up.
    env.ok(dir, &["remove", "git-hook"]);
    env.ok(dir, &["add", "signoff"]);
    assert!(kept[0].is_file());
}

#[test]
fn c1_a_changed_hook_that_no_longer_calls_preci_is_a_problem_but_is_left_alone() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["add", "git-hook"]);
    let mine = "#!/bin/sh\n# preci-managed\necho mine\n";
    fs::write(hook_file(&fx), mine).unwrap();
    env.run(dir, &["doctor", "--fix"])
        .exits(1)
        .has("you changed");
    env.setup(dir, "guard,git-hook")
        .exits(1)
        .has("Could not set up: git-hook")
        .lacks("✓ Done");
    assert_eq!(read(&hook_file(&fx)), mine);
}

// ---- I1, I2: other repos -----------------------------------------------------------------

#[test]
fn i1_a_git_hook_in_another_repo_is_not_installed_here() {
    let env = Env::new();
    let (a, b) = (repo(), repo());
    env.ok(a.dir.path(), &["add", "git-hook"]);
    env.ok(b.dir.path(), &["doctor"])
        .has("git-hook")
        .has("preci add git-hook");
    let out = env.setup(b.dir.path(), "guard,git-hook");
    out.exits(0).has("✓ Done");
    assert!(hook_file(&b).is_file(), "{}", out.all());

    // Removing covers this repo only, and says the other one remains.
    let out = env.ok(b.dir.path(), &["remove", "git-hook"]);
    assert!(!hook_file(&b).exists());
    assert!(hook_file(&a).is_file());
    out.has(&a.repo.root.file_name().unwrap().to_string_lossy());
}

#[test]
fn i1_a_project_install_in_another_repo_is_not_installed_here() {
    let env = Env::new();
    let (a, b) = (repo(), repo());
    env.ok(a.dir.path(), &["add", "claude", "--project"]);
    env.ok(b.dir.path(), &["doctor"]).has("other repo");
    let out = env.setup(b.dir.path(), "claude,guard");
    out.exits(0).has("✓ Done");
    assert_eq!(hooks_calling(&env.settings(), "pre-tool-use"), 1);
}

#[test]
fn i1_a_left_behind_config_dir_named_dot_claude_is_not_a_project() {
    let mut env = Env::new();
    let fx = repo();
    let prof = env.tmp.path().join("prof").join(".claude");
    env.vars = vec![("CLAUDE_CONFIG_DIR", prof)];
    env.ok(fx.dir.path(), &["add", "claude"]);
    env.vars.clear();
    for cmd in ["doctor", "status"] {
        env.run(fx.dir.path(), &[cmd])
            .has("Claude Code reads its settings from")
            .has("preci add claude")
            .lacks("--project");
    }
}

#[test]
fn i2_doctor_fix_drops_the_record_of_a_deleted_repo_and_installs_nothing_here() {
    let env = Env::new();
    let (a, b) = (repo(), repo());
    env.ok(a.dir.path(), &["add", "git-hook"]);
    env.ok(a.dir.path(), &["add", "claude", "--project"]);
    let gone = a
        .repo
        .root
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    drop(a);
    let here = b.dir.path();
    env.run(here, &["doctor"])
        .exits(1)
        .has("preci doctor --fix");
    env.run(here, &["doctor", "--fix"])
        .exits(0)
        .has(&gone)
        .has("no longer exists");
    assert!(!hook_file(&b).exists() && !here.join(".claude").exists());
    env.ok(here, &["doctor"]).lacks(&gone);
}

#[test]
fn i2_damage_in_another_repo_is_named_with_a_command_that_works_there() {
    let env = Env::new();
    let (a, b) = (repo(), repo());
    env.ok(a.dir.path(), &["add", "git-hook"]);
    fs::remove_file(hook_file(&a)).unwrap();
    let out = env.ok(b.dir.path(), &["doctor", "--fix"]);
    assert!(!hook_file(&b).exists());
    let root = a
        .repo
        .root
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let line = out
        .stdout
        .lines()
        .find(|l| l.contains(&root))
        .unwrap_or_else(|| panic!("{}", out.all()));
    assert!(
        line.contains("cd ") && line.contains("preci add git-hook"),
        "{line}"
    );
}

// ---- I3, I7: the MCP registration --------------------------------------------------------

#[test]
fn i3_a_registration_removed_behind_preci_is_found_and_repaired() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["add", "claude"]);
    env.ok(dir, &["doctor"])
        .has("✓ the preci search tools (MCP) are registered");
    fs::write(env.home().join(".claude.json"), "{\"mcpServers\":{}}").unwrap();
    env.run(dir, &["doctor"])
        .exits(1)
        .has("fix: preci add claude")
        .lacks("(MCP) are registered");
    env.run(dir, &["status"]).has("not registered");
    env.ok(dir, &["doctor", "--fix"]);
    assert_eq!(env.calls().matches("mcp add").count(), 2, "{}", env.calls());

    fs::write(env.home().join(".claude.json"), "{}").unwrap();
    env.ok(dir, &["add", "claude"]);
    assert_eq!(env.calls().matches("mcp add").count(), 3, "{}", env.calls());
}

#[test]
fn i3_a_registration_that_cannot_be_read_is_called_unchecked() {
    let env = Env::new();
    let fx = repo();
    env.ok(fx.dir.path(), &["add", "claude"]);
    fs::remove_file(env.home().join(".claude.json")).unwrap();
    env.ok(fx.dir.path(), &["doctor"])
        .has("recorded, not checked")
        .lacks("✓ the preci search tools (MCP) are registered");
}

#[test]
fn i7_a_registration_that_already_points_here_counts_as_done() {
    let env = Env::new();
    let fx = repo();
    env.ok(fx.dir.path(), &["add", "claude"]);
    fs::remove_file(env.record()).unwrap();
    let out = env.setup(fx.dir.path(), "claude,mcp,guard");
    out.exits(0).has("✓ Done").lacks("Could not set up");
    assert_eq!(env.calls().matches("mcp add").count(), 1, "{}", env.calls());
}

/// preci was stopped after `claude mcp add` and before it wrote that down.
#[test]
fn i7_a_registration_without_a_record_is_adopted_and_removed_again() {
    for finish in ["setup", "add", "remove at once"] {
        let env = Env::new();
        let fx = repo();
        let dir = fx.dir.path();
        env.ok(dir, &["add", "claude"]);
        let mut record = json(&env.record());
        let entries = record["entries"].as_array_mut().unwrap();
        entries.retain(|e| e["edit"]["preci_id"] != "claude.mcp");
        fs::write(env.record(), record.to_string()).unwrap();
        match finish {
            "setup" => {
                env.setup(dir, "claude,guard").exits(0).has("✓ Done");
            }
            "add" => {
                env.ok(dir, &["add", "claude"]);
                assert!(read(&env.record()).contains("claude.mcp"));
            }
            _ => {}
        }
        assert_eq!(env.calls().matches("mcp add").count(), 1, "{finish}");
        env.ok(dir, &["remove", "claude"]);
        let left = read(&env.home().join(".claude.json"));
        assert!(!left.contains("command"), "{finish}: {left}");
    }
}

#[test]
fn i7_a_registration_that_points_elsewhere_is_left_and_explained() {
    let env = Env::new();
    let fx = repo();
    let other =
        r#"{"mcpServers":{"preci":{"type":"stdio","command":"npx","args":["something-else"]}}}"#;
    fs::write(env.home().join(".claude.json"), other).unwrap();
    let out = env.setup(fx.dir.path(), "claude,guard");
    out.exits(1)
        .has("Could not set up: claude")
        .has("npx something-else")
        .has("claude mcp remove preci --scope user");
    assert_eq!(read(&env.home().join(".claude.json")), other);
    env.run(fx.dir.path(), &["doctor", "--fix"])
        .exits(1)
        .has("npx something-else");
    // Removing preci's part must not take someone else's registration with it.
    env.ok(fx.dir.path(), &["remove", "claude"]);
    assert_eq!(read(&env.home().join(".claude.json")), other);
}

/// Claude Code can only drop and add a server, which would lose what the user set on it.
#[test]
fn a_variable_on_the_server_in_claude_code_is_not_lost() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    let config = env.home().join(".claude.json");
    let theirs = |program: &str| {
        let env = serde_json::json!({"LEVEL": "secret-value"});
        let entry =
            serde_json::json!({"type": "stdio", "command": program, "args": ["mcp"], "env": env});
        serde_json::json!({"mcpServers": {"preci": entry}}).to_string()
    };
    let gone = theirs("/gone/preci");
    fs::write(&config, &gone).unwrap();
    env.run(dir, &["add", "claude"])
        .exits(1)
        .has("settings of yours (env)")
        .has(".claude.json")
        .lacks("secret-value");
    assert_eq!(read(&config), gone);

    fs::write(&config, theirs(env.exe.to_str().unwrap())).unwrap();
    env.ok(dir, &["add", "claude"]);
    assert!(read(&config).contains("secret-value"));
    let out = env.ok(dir, &["remove", "claude"]);
    out.has("settings of yours (env)").lacks("secret-value");
    let kept = files_with(&env.tmp.path().join("cfg"), "secret-value");
    assert_eq!(kept.len(), 1, "{kept:?}");
    out.has(&kept[0].display().to_string());
}

/// `preci setup --agent` with these arguments: its exit code and its JSON.
fn agent(env: &Env, dir: &Path, args: &str) -> (Option<i32>, serde_json::Value) {
    let words: Vec<&str> = args.split(' ').collect();
    let out = env.run(dir, &words);
    let said = serde_json::from_str(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", out.all()));
    (out.code, said)
}

#[test]
fn an_agent_is_told_what_to_run_after_the_way_is_clear() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    let config = env.home().join(".claude.json");
    let other = r#"{"mcpServers":{"preci":{"command":"npx","args":["something-else"]}}}"#;
    fs::write(&config, other).unwrap();
    let again = "setup --agent --parts claude,guard --yes";
    let (code, said) = agent(&env, dir, again);
    assert_eq!((code, &said["ok"]), (Some(1), &false.into()), "{said}");
    assert_eq!(said["next"], "claude mcp remove preci --scope user");
    assert_eq!(said["then"], "preci setup --agent --parts claude --yes");
    assert_eq!(read(&config), other);

    fs::write(&config, "{}").unwrap();
    let (code, said) = agent(&env, dir, again);
    assert_eq!((code, &said["ok"]), (Some(0), &true.into()), "{said}");
    assert!(said["then"].is_null(), "{said}");
}

#[test]
fn an_agent_can_finish_a_half_done_setup_and_undo_it() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["add", "claude"]);
    fs::remove_file(env.record()).unwrap();
    let (code, said) = agent(&env, dir, "setup --agent --parts claude --yes");
    assert_eq!(code, Some(0), "{said}");
    assert!(read(&env.record()).contains("claude.mcp"));
    assert_eq!(env.calls().matches("mcp add").count(), 1);
    let (code, said) = agent(&env, dir, "remove --agent --parts claude --yes");
    assert_eq!(code, Some(0), "{said}");
    assert!(!read(&env.home().join(".claude.json")).contains("command"));
    assert!(!env.settings().exists(), "it held nothing else");
}

/// `claude` reports success and registers nothing.
#[test]
fn an_agent_is_not_told_that_a_part_is_in_when_it_does_not_work() {
    let env = Env::new();
    let fx = repo();
    let stub = fs::read_dir(env.tmp.path().join("bin")).unwrap();
    let stub = stub.flatten().next().unwrap().path();
    let nothing = if cfg!(windows) {
        "@exit /b 0\r\n"
    } else {
        "#!/bin/sh\nexit 0\n"
    };
    fs::write(stub, nothing).unwrap();
    fs::write(env.home().join(".claude.json"), "{}").unwrap();
    let (code, said) = agent(&env, fx.dir.path(), "setup --agent --parts mcp --yes");
    assert_eq!((code, &said["ok"]), (Some(1), &false.into()), "{said}");
    assert_eq!(said["parts"][0]["result"], "not_installed", "{said}");
    assert!(said["parts"][0]["reason"].is_string(), "{said}");
    // The guided setup says the same.
    env.setup(fx.dir.path(), "mcp")
        .exits(1)
        .has("Could not set up: mcp");
}

#[test]
fn i7_codex_has_the_same_rule() {
    let env = Env::new();
    let fx = repo();
    let config = env.home().join(".codex").join("config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let other = "[mcp_servers.preci]\ncommand = \"npx\"\nargs = [\"something-else\"]\n";
    fs::write(&config, other).unwrap();
    env.run(fx.dir.path(), &["add", "codex"])
        .exits(1)
        .has("npx something-else");
    assert_eq!(read(&config), other);
    assert!(!config.with_file_name("hooks.json").exists());
}

// ---- I4: the program is gone --------------------------------------------------------------

#[test]
fn i4_hooks_that_call_a_missing_preci_are_reported_and_repaired() {
    let mut env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.exe = env.copy_preci("old");
    env.ok(dir, &["add", "claude"]);
    env.ok(dir, &["add", "git-hook"]);
    fs::remove_file(&env.exe).unwrap();
    env.exe = env.copy_preci("new");
    let out = env.run(dir, &["doctor"]);
    out.exits(1)
        .has("no longer exists")
        .has("fix: preci add claude")
        .has("fix: preci add git-hook");
    env.run(dir, &["status"]).has("no longer exists");
    env.ok(dir, &["doctor", "--fix"]);
    assert_eq!(hooks_calling(&env.settings(), "pre-tool-use"), 1);
    assert!(read(&env.settings()).contains("new"));
    assert!(read(&env.home().join(".claude.json")).contains("/new/"));
}

// ---- I5: never twice, never left behind ---------------------------------------------------

#[test]
fn i5_a_lost_record_does_not_double_the_hooks() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    fs::create_dir_all(env.settings().parent().unwrap()).unwrap();
    fs::write(env.settings(), "{\n  \"model\": \"opus\"\n}\n").unwrap();
    env.ok(dir, &["add", "claude"]);
    fs::write(env.record(), "broken").unwrap();
    env.run(dir, &["doctor"]).exits(1);
    fs::rename(env.record(), env.record().with_extension("bak")).unwrap();

    // The hooks still run, and doctor knows.
    env.run(dir, &["doctor"])
        .exits(1)
        .has("fix: preci add claude")
        .lacks("nothing is installed yet");
    env.ok(dir, &["add", "claude"]);
    for sub in ["pre-tool-use", "rewake", "stop"] {
        assert_eq!(hooks_calling(&env.settings(), sub), 1, "{sub}");
    }
    env.ok(dir, &["remove", "claude"]);
    assert_eq!(read(&env.settings()), "{\n  \"model\": \"opus\"\n}\n");
    assert!(!env.skill().exists());
}

#[test]
fn i5_remove_works_without_a_record() {
    let env = Env::new();
    let fx = repo();
    env.ok(fx.dir.path(), &["add", "claude"]);
    fs::remove_file(env.record()).unwrap();
    env.ok(fx.dir.path(), &["remove", "claude"]);
    assert_eq!(hooks_calling(&env.settings(), "pre-tool-use"), 0);
    assert!(env.calls().contains("mcp remove"), "{}", env.calls());
}

#[test]
fn i5_an_edited_timeout_is_kept_and_removed_with_the_hook() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["add", "claude"]);
    let edited = read(&env.settings()).replacen("1800", "900", 1);
    fs::write(env.settings(), &edited).unwrap();
    env.ok(dir, &["doctor", "--fix"]);
    env.ok(dir, &["add", "claude"]);
    assert_eq!(read(&env.settings()), edited, "the user's timeout stays");
    env.ok(dir, &["remove", "claude"]);
    assert_eq!(hooks_calling(&env.settings(), "pre-tool-use"), 0);
}

#[test]
fn i5_a_hook_that_only_looks_similar_is_not_touched() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    let theirs = r#"{
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [{ "type": "command", "command": "/x/notpreci", "args": ["hook", "claude", "pre-tool-use"] }] },
      { "matcher": "Bash", "hooks": [{ "type": "command", "command": "/x/preci", "args": ["hook", "claude", "pre-tool-use", "--mine"] }] }
    ]
  }
}
"#;
    fs::create_dir_all(env.settings().parent().unwrap()).unwrap();
    fs::write(env.settings(), theirs).unwrap();
    env.ok(dir, &["add", "claude"]);
    // Take the path that edits instead of restoring the original.
    let v = read(&env.settings()).replacen("{", "{\n  \"model\": \"opus\",", 1);
    fs::write(env.settings(), v).unwrap();
    env.ok(dir, &["remove", "claude"]);
    assert_eq!(
        read(&env.settings()),
        theirs.replacen("{", "{\n  \"model\": \"opus\",", 1)
    );
}

#[test]
fn i5_a_handler_the_user_added_beside_ours_survives() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["add", "claude"]);
    let mut v = json(&env.settings());
    v["hooks"]["Stop"][0]["hooks"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"type": "command", "command": "say done"}));
    fs::write(env.settings(), serde_json::to_string_pretty(&v).unwrap()).unwrap();
    env.ok(dir, &["remove", "claude"]);
    let left = read(&env.settings());
    assert!(
        left.contains("say done") && !left.contains("\"stop\""),
        "{left}"
    );
}

#[test]
fn i5_remove_says_when_a_changed_hook_file_stays() {
    let env = Env::new();
    let fx = repo();
    env.ok(fx.dir.path(), &["add", "git-hook"]);
    append(&hook_file(&fx), "echo my own line\n");
    env.run(fx.dir.path(), &["remove", "git-hook"])
        .has("you changed")
        .has("pre-push");
    assert!(read(&hook_file(&fx)).contains("echo my own line"));
}

// ---- I6: Done ------------------------------------------------------------------------------

#[test]
fn i6_done_needs_something_that_was_not_already_on() {
    let mut env = Env::new();
    let fx = repo();
    env.claude = false;
    env.setup(fx.dir.path(), "claude,mcp,guard")
        .exits(1)
        .has("Could not set up: claude")
        .lacks("✓ Done");
    let outside = tempfile::tempdir().unwrap();
    env.setup(outside.path(), "guard,git-hook")
        .exits(1)
        .lacks("✓ Done");
    env.setup(outside.path(), "guard").exits(0).lacks("✓ Done");
}

// ---- I8 and core Minor 3: the guard switch --------------------------------------------------

#[test]
fn i8_the_guard_state_comes_from_the_settings_file() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    // What blocks a push is only worth saying once a hook is there.
    env.ok(dir, &["add", "claude"]);
    fs::create_dir_all(env.settings_toml().parent().unwrap()).unwrap();
    fs::write(
        env.settings_toml(),
        "# mine\n[guard]\nenabled = false # off\n",
    )
    .unwrap();
    env.ok(dir, &["doctor"])
        .has("the test guard is off")
        .lacks("a guard finding");
    env.ok(dir, &["add", "guard"]).lacks("already on");
    env.ok(dir, &["status"]).lacks("guard: off");
    assert!(read(&env.settings_toml()).contains("# mine"));

    fs::write(env.settings_toml(), "[guard]\nenabled = false\n").unwrap();
    env.setup(dir, "guard").exits(0).has("✓ Done");
    env.ok(dir, &["status"]).lacks("guard: off");

    env.ok(dir, &["remove", "guard"]);
    env.ok(dir, &["doctor"]).has("the test guard is off");
    env.ok(dir, &["add", "guard"]);
    env.ok(dir, &["doctor"]).has("a guard finding only warns");
}

#[test]
fn i8_signoff_switched_on_by_hand_can_be_switched_off() {
    let env = Env::new();
    let fx = repo();
    fs::create_dir_all(env.settings_toml().parent().unwrap()).unwrap();
    fs::write(env.settings_toml(), "[signoff]\nenabled = true\n").unwrap();
    env.ok(fx.dir.path(), &["remove", "signoff"]);
    assert!(!read(&env.settings_toml()).contains("true"));
}

// ---- I9: status ------------------------------------------------------------------------------

#[test]
fn i9_status_reports_hooks_that_are_gone() {
    let env = Env::new();
    let fx = repo();
    env.ok(fx.dir.path(), &["add", "claude"]);
    fs::write(env.settings(), "{}").unwrap();
    env.run(fx.dir.path(), &["status"])
        .has("problem: claude")
        .has("missing")
        .has("next: run `preci doctor`");
    let out = env.run(fx.dir.path(), &["status", "--json"]);
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(v["problems"].as_array().unwrap().len(), 1, "{v}");
}

// ---- I10: CRLF in TOML -------------------------------------------------------------------------

#[test]
fn i10_a_crlf_codex_config_keeps_its_line_endings() {
    let env = Env::new();
    let fx = repo();
    let config = env.home().join(".codex").join("config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let mine = "model = \"a\"\r\n\r\n[tui]\r\nx = 1\r\n";
    fs::write(&config, mine).unwrap();
    env.ok(fx.dir.path(), &["add", "codex"]);
    let added = read(&config);
    assert!(added.starts_with(mine), "{added:?}");
    assert_eq!(
        added.matches('\n').count(),
        added.matches("\r\n").count(),
        "{added:?}"
    );
    fs::write(&config, added.replace("\"a\"", "\"b\"")).unwrap();
    env.ok(fx.dir.path(), &["remove", "codex"]);
    assert_eq!(read(&config), mine.replace("\"a\"", "\"b\""));
}

// ---- Minors --------------------------------------------------------------------------------------

#[test]
fn m1_doctor_does_not_claim_a_block_nobody_makes() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["doctor"])
        .has("no hook is installed here, so a push is not checked")
        .lacks("Everything looks fine");
    env.ok(dir, &["add", "claude"]);
    env.ok(dir, &["doctor"])
        .has("a failing check blocks the push")
        .has("Everything looks fine");
    env.ok(dir, &["init", "--yes"]);
    let yml = dir.join(".preci.yml");
    let text = read(&yml);
    let line = text
        .lines()
        .find(|l| l.starts_with("triggers:"))
        .unwrap()
        .to_string();
    fs::write(&yml, text.replace(&line, "triggers: [pr]")).unwrap();
    env.ok(dir, &["doctor"])
        .lacks("blocks the push")
        .has("opening a PR");
}

#[test]
fn m3_a_failed_check_says_what_an_approval_does_not_cover() {
    let env = Env::new();
    let fx = fixture("empty");
    let dir = fx.dir.path();
    let tool = preci_testkit::fake_tool_path()
        .to_string_lossy()
        .replace('\\', "/");
    let yml = |extra: &str| {
        format!(
            "version: 1\nmode: block\nguard: block\nchecks:\n  unit:\n    run: [\"{tool}\", \"--exit\", \"1\"{extra}]\n"
        )
    };
    fx.write(".preci.yml", &yml(""));
    for args in [
        &["add", "-A"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "c",
        ],
    ] {
        assert!(
            preci_testkit::sandboxed("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    fx.write(".preci.yml", &yml(", \"--stdout-lines\", \"1\""));
    env.run(dir, &["run"]);
    env.ok(dir, &["explain", "protected-file-edited"])
        .has("preci approve");
    env.ok(dir, &["explain", "unit"])
        .has("failed")
        .has("covers only the guard flags; this check still has to pass");
}

#[test]
fn m4_remove_undoes_the_registration_in_the_folder_it_was_made_in() {
    let mut env = Env::new();
    let fx = repo();
    let prof = env.tmp.path().join("prof");
    env.vars = vec![("CLAUDE_CONFIG_DIR", prof.clone())];
    env.ok(fx.dir.path(), &["add", "claude"]);
    env.vars.clear();
    env.ok(fx.dir.path(), &["add", "claude"]);
    env.ok(fx.dir.path(), &["remove", "claude"])
        .lacks("preci: warning");
    for dir in [prof, env.home()] {
        let text = read(&dir.join(".claude.json"));
        assert!(!text.contains("command"), "{}: {text}", dir.display());
    }
}

#[test]
fn m5_relative_config_folders_are_stored_absolute() {
    let mut env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.vars = vec![
        ("CLAUDE_CONFIG_DIR", "rel-claude".into()),
        ("CODEX_HOME", "rel-codex".into()),
    ];
    env.ok(dir, &["add", "claude"]);
    env.ok(dir, &["add", "codex"]);
    env.vars.clear();
    let elsewhere = tempfile::tempdir().unwrap();
    env.ok(elsewhere.path(), &["remove", "claude"]);
    env.ok(elsewhere.path(), &["remove", "codex"]);
    assert_eq!(
        hooks_calling(&dir.join("rel-claude/settings.json"), "stop"),
        0
    );
    assert!(!dir.join("rel-codex/hooks.json").exists());
}

#[test]
fn m6_remove_changes_only_the_bytes_of_its_own_entries() {
    let env = Env::new();
    let fx = repo();
    let mine = "{\n  \"permissions\": { \"allow\": [\"Bash(ls)\", \"Read\"] },\n  \"hooks\": { \"Stop\": [ { \"hooks\": [] } ] },\n  \"n\": 1.0e2\n}\n";
    fs::create_dir_all(env.settings().parent().unwrap()).unwrap();
    fs::write(env.settings(), mine).unwrap();
    env.ok(fx.dir.path(), &["add", "claude"]);
    let edited = read(&env.settings()).replace("Read", "Edit");
    assert!(
        edited.contains("{ \"allow\": [\"Bash(ls)\", \"Edit\"] }"),
        "{edited}"
    );
    fs::write(env.settings(), edited).unwrap();
    env.ok(fx.dir.path(), &["remove", "claude"]);
    assert_eq!(read(&env.settings()), mine.replace("Read", "Edit"));
}

#[test]
fn m7_remove_leaves_no_empty_skill_folders() {
    let env = Env::new();
    let fx = repo();
    env.ok(fx.dir.path(), &["add", "claude"]);
    env.ok(fx.dir.path(), &["remove", "claude"]);
    assert!(!env.home().join(".claude/skills").exists());
}

#[test]
fn m9_a_hook_wired_by_hand_is_recognised() {
    for (file, dir) in [("lefthook.yml", None), (".husky/pre-push", Some(".husky"))] {
        let env = Env::new();
        let fx = repo();
        let here = fx.dir.path();
        if let Some(d) = dir {
            fs::create_dir_all(here.join(d)).unwrap();
        }
        fx.write(file, "# nothing here yet\n");
        let out = env.run(here, &["add", "git-hook"]);
        out.has("Add this to");
        let snippet = out.stdout.split("\n\n").nth(1).unwrap().to_string();
        // A commented-out line does not count.
        fx.write(file, &format!("# {}\n", snippet.replace('\n', "\n# ")));
        env.run(here, &["add", "git-hook"]).has("Add this to");
        fx.write(file, &format!("{snippet}\n"));
        env.ok(here, &["add", "git-hook"])
            .has("already")
            .lacks("Add this to");
        env.ok(here, &["status"]).has("git-hook").has("by hand");
        env.setup(here, "guard,git-hook").exits(0).has("✓ Done");
    }
}

#[test]
fn m10_errors_say_things_once_and_keep_the_useful_half() {
    let mut env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    fs::create_dir_all(env.record().parent().unwrap()).unwrap();
    fs::write(env.record(), "broken").unwrap();
    for args in [&[][..], &["status"]] {
        let out = env.run(dir, args);
        out.exits(1).lacks("..");
        assert_eq!(
            out.stderr.matches("`preci doctor`").count(),
            1,
            "{}",
            out.all()
        );
    }
    fs::remove_file(env.record()).unwrap();

    fs::create_dir_all(env.settings().parent().unwrap()).unwrap();
    fs::write(env.settings(), "{ nope").unwrap();
    env.setup(dir, "claude,guard")
        .has("not valid JSON")
        .lacks("Fix or");

    if cfg!(windows) {
        env.exe = env.copy_preci("with space");
        env.setup(dir, "codex,guard")
            .has("Could not set up: codex")
            .has("path without spaces");
    }
}

#[test]
fn m11_user_and_project_damage_each_get_their_fix() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["add", "claude"]);
    env.ok(dir, &["add", "claude", "--project"]);
    fs::write(env.settings(), "{}").unwrap();
    fs::write(dir.join(".claude/settings.json"), "{}").unwrap();
    env.run(dir, &["doctor"])
        .has("fix: preci add claude\n")
        .has("fix: preci add claude --project\n");
    env.ok(dir, &["doctor", "--fix"]);
    assert_eq!(hooks_calling(&env.settings(), "pre-tool-use"), 1);
    assert_eq!(
        hooks_calling(&dir.join(".claude/settings.json"), "pre-tool-use"),
        1
    );
}

// ---- what a repo shares with everyone who clones it ----------------------------------------

/// The files of a project install get committed, so they must not hold a path of this computer.
#[test]
fn a_project_install_works_on_every_computer() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["add", "claude", "--project"]);
    let settings = read(&dir.join(".claude/settings.json"));
    assert_eq!(
        settings.matches("\"command\": \"preci\"").count(),
        3,
        "{settings}"
    );
    let folder = env.exe.parent().unwrap().file_name().unwrap();
    assert!(!settings.contains(&*folder.to_string_lossy()), "{settings}");
    let calls = env.calls();
    let add = calls.lines().find(|l| l.contains("mcp add")).unwrap();
    assert!(add.trim_end().ends_with("-- preci mcp"), "{add}");
    env.run(dir, &["doctor"]).lacks("add claude --project");

    // A second time changes nothing, and a removal takes it all out.
    env.ok(dir, &["add", "claude", "--project"]);
    assert_eq!(read(&dir.join(".claude/settings.json")), settings);
    env.ok(dir, &["remove", "claude"]);
    let left = dir.join(".claude/settings.json");
    assert_eq!(hooks_calling(&left, "pre-tool-use"), 0);
}

/// An older preci wrote its own path there. Adding again repairs that and adds no second hook.
#[test]
fn a_project_install_with_a_path_of_one_computer_is_repaired() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    env.ok(dir, &["add", "claude", "--project"]);
    let file = dir.join(".claude/settings.json");
    let new = read(&file);
    let old = env.exe.to_string_lossy().replace('\\', "\\\\");
    fs::write(
        &file,
        new.replace("\"command\": \"preci\"", &format!("\"command\": \"{old}\"")),
    )
    .unwrap();
    env.ok(dir, &["add", "claude", "--project"]);
    let now = read(&file);
    assert_eq!(hooks_calling(&file, "pre-tool-use"), 1, "{now}");
    assert_eq!(now.matches("\"command\": \"preci\"").count(), 3, "{now}");
}

/// Without `preci` on PATH the hooks do nothing, and installing again would not change that.
#[test]
fn a_project_install_says_when_preci_is_not_on_the_path() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    let without = |args: &[&str]| {
        let mut cmd = env.cmd(dir, args);
        let has = |d: &PathBuf| ["preci", "preci.exe"].iter().any(|n| d.join(n).is_file());
        let mut path = vec![env.tmp.path().join("bin")];
        path.extend(clean_path().into_iter().filter(|d| !has(d)));
        cmd.env("PATH", std::env::join_paths(path).unwrap());
        run(cmd)
    };
    without(&["add", "claude", "--project"]).has("not on your PATH");
    without(&["doctor"]).has("not on your PATH");
}
