//! The checks of a push are the ones on the remote's default branch now, also when this clone has not
//! fetched for a while.
#![cfg(debug_assertions)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use preci_cli::main_branch::HasMain;
use preci_testkit::{fake_tool_path, preci_command, sandboxed};
use serde_json::{Value, json};
use tempfile::TempDir;

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn write(dir: &Path, path: &str, text: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A check `name` that ends with this code.
fn check(name: &str, exit: i32) -> String {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    format!("  {name}: {{ run: [\"{tool}\", \"--exit\", \"{exit}\"] }}\n")
}

fn config(checks: &str) -> String {
    format!("version: 1\nchecks:\n{checks}")
}

/// A workflow whose job `test` has these steps.
fn workflow(steps: &[&str]) -> String {
    let mut text =
        "on: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n".to_string();
    for step in steps {
        text.push_str(&format!("      - run: {step}\n"));
    }
    text
}

const WORKFLOW: &str = ".github/workflows/ci.yml";

/// `app` is on the branch `feat` with one commit of its own. `other` is the clone of a colleague.
struct World {
    tmp: TempDir,
}

impl World {
    fn new(files: &[(&str, &str)]) -> World {
        let w = World {
            tmp: tempfile::tempdir().unwrap(),
        };
        let remote = w.tmp.path().join("remote.git");
        fs::create_dir_all(w.app()).unwrap();
        fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare", "-b", "main"]);
        git(&w.app(), &["init", "-q", "-b", "main"]);
        git(&w.app(), &["config", "core.autocrlf", "false"]);
        git(&w.app(), &["config", "commit.gpgsign", "false"]);
        git(&w.app(), &["config", "user.name", "t"]);
        git(&w.app(), &["config", "user.email", "t@example.com"]);
        write(&w.app(), "src/a.txt", "one\n");
        for (path, text) in files {
            write(&w.app(), path, text);
        }
        w.commit("first");
        let url = remote.to_string_lossy().into_owned();
        git(&w.app(), &["remote", "add", "origin", &url]);
        git(&w.app(), &["push", "-q", "origin", "main"]);
        git(w.tmp.path(), &["clone", "-q", &url, "other"]);
        git(&w.app(), &["checkout", "-q", "-b", "feat"]);
        write(&w.app(), "work.txt", "work\n");
        w.commit("work");
        w
    }

    fn app(&self) -> PathBuf {
        self.tmp.path().join("app")
    }

    fn commit(&self, message: &str) {
        git(&self.app(), &["add", "-A"]);
        git(&self.app(), &["commit", "-q", "-m", message]);
    }

    /// A colleague merges this to `main`. `app` hears nothing of it.
    fn merged(&self, files: &[(&str, &str)]) {
        let other = self.tmp.path().join("other");
        for (path, text) in files {
            write(&other, path, text);
        }
        git(&other, &["add", "-A"]);
        git(&other, &["commit", "-q", "--allow-empty", "-m", "merged"]);
        git(&other, &["push", "-q", "origin", "main"]);
    }

    /// As if the last look was hours ago.
    fn later(&self) {
        let file = self.app().join(".git/preci/main/state.json");
        let Ok(text) = fs::read_to_string(&file) else {
            return;
        };
        let mut state: Value = serde_json::from_str(&text).unwrap();
        for key in ["looked_at", "seen_at"] {
            let at = state[key].as_i64().unwrap();
            state[key] = json!(at - 3 * 3600);
        }
        fs::write(&file, state.to_string()).unwrap();
        // git wrote this when the branch was pushed.
        let log = self.app().join(".git/logs/refs/remotes/origin/main");
        let log = fs::File::options().append(true).open(log).unwrap();
        let ago = Duration::from_secs(3 * 3600);
        log.set_modified(std::time::SystemTime::now() - ago)
            .unwrap();
    }

    /// The remote can't be reached any more.
    fn offline(&self) {
        let remote = self.tmp.path().join("remote.git");
        fs::rename(remote, self.tmp.path().join("gone.git")).unwrap();
    }

    fn preci(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        cmd.args(args)
            .current_dir(self.app())
            .env("PRECI_CONFIG_DIR", self.tmp.path().join("config"))
            .env("PRECI_TEST_LOOK_MS", "120000")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in [
            "CLAUDECODE",
            "CODEX_SANDBOX",
            "CURSOR_AGENT",
            "COPILOT_AGENT",
        ] {
            cmd.env_remove(name);
        }
        cmd
    }

    fn feed(mut cmd: Command, stdin: &str) -> (i32, String) {
        let mut child = cmd.spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let out = child.wait_with_output().unwrap();
        (out.status.code().unwrap_or(-1), text(&out))
    }

    fn run(&self, args: &[&str]) -> (i32, String) {
        World::feed(self.preci(args), "")
    }

    fn refs_of_push(&self) -> String {
        let head = git(&self.app(), &["rev-parse", "HEAD"]);
        format!(
            "refs/heads/feat {head} refs/heads/feat {}\n",
            "0".repeat(40)
        )
    }

    /// `git push`, as git's own hook sees it.
    fn git_push(&self) -> (i32, String) {
        let cmd = self.preci(&["hook", "git", "pre-push", "origin", "x"]);
        World::feed(cmd, &self.refs_of_push())
    }

    fn agent_with(&self, cmd: Command, command: &str) -> (i32, String) {
        let payload = json!({
            "tool_name": "Bash",
            "tool_input": {"command": command},
            "cwd": self.app(),
        });
        World::feed(cmd, &payload.to_string())
    }

    /// `git push`, as an agent's hook sees it.
    fn agent(&self) -> (i32, String) {
        self.agent_with(
            self.preci(&["hook", "claude", "pre-tool-use"]),
            "git push origin feat",
        )
    }

    /// The newest report.
    fn report(&self) -> Value {
        let runs = self.app().join(".git/preci/runs");
        let newest = fs::read_dir(runs)
            .unwrap()
            .filter_map(|e| {
                let file = e.unwrap().path().join("report.json");
                Some((fs::metadata(&file).ok()?.modified().ok()?, file))
            })
            .max()
            .expect("a run left a report")
            .1;
        serde_json::from_slice(&fs::read(newest).unwrap()).unwrap()
    }

    fn checks(&self) -> Vec<String> {
        let report = self.report();
        let all = report["checks"].as_array().unwrap();
        all.iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect()
    }
}

/// How often git talked to a remote, from the logs that `GIT_TRACE2_EVENT` makes in `dir`.
fn asked(dir: &Path) -> usize {
    let starts = |text: String| {
        let asks = |l: &&str| l.contains(r#""event":"start""#) && l.contains("ls-remote");
        text.lines().filter(asks).count()
    };
    let files = fs::read_dir(dir).unwrap();
    files
        .map(|e| starts(fs::read_to_string(e.unwrap().path()).unwrap()))
        .sum()
}

// ---- which checks ----------------------------------------------------------------------------

#[test]
fn a_push_and_a_run_use_the_checks_that_are_on_main_now() {
    let w = World::new(&[(".preci.yml", &config(&check("old", 0)))]);
    w.merged(&[(".preci.yml", &config(&check("now", 1)))]);
    let refs = || git(&w.app(), &["for-each-ref"]);
    let before = refs();
    for (code, said) in [w.git_push(), w.agent(), w.run(&["run"])] {
        assert_ne!(code, 0, "{said}");
        assert!(said.contains("now"), "{said}");
        assert_eq!(w.checks(), ["now"], "{said}");
    }
    assert_eq!(w.report()["compliance"], "compliant");
    assert_eq!(refs(), before);
    assert!(!w.app().join(".git/FETCH_HEAD").exists());
    assert_eq!(git(&w.app(), &["status", "--porcelain"]), "");
}

/// As after a pull: nobody runs a colleague's new command without having seen it.
#[test]
fn new_commands_on_main_wait_for_a_person() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    assert_eq!(w.git_push(), (0, String::new()));
    w.merged(&[(".preci.yml", &config(&check("unit", 1)))]);
    w.later();
    let (code, said) = w.git_push();
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("preci approve policy"), "{said}");
}

#[test]
fn an_edit_of_the_checks_here_still_runs_with_preci_run() {
    let w = World::new(&[(".preci.yml", &config(&check("old", 0)))]);
    w.merged(&[("other.txt", "x\n")]);
    write(&w.app(), ".preci.yml", &config(&check("mine", 0)));
    let (code, said) = w.run(&["run"]);
    // The guard names the edit, as it does without a newer main.
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("1 check passed"), "{said}");
    assert_eq!(w.checks(), ["mine"]);
    assert_eq!(w.report()["compliance"], "modified");
}

/// What a branch changes doesn't depend on what others merged after it began.
#[test]
fn changed_files_are_counted_from_where_the_branch_left_main() {
    let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
    let docs =
        format!("  docs: {{ run: [\"{tool}\", \"--exit\", \"1\"], paths: [\"docs/**\"] }}\n");
    let w = World::new(&[(".preci.yml", &config(&(check("unit", 0) + &docs)))]);
    w.merged(&[("docs/new.md", "x\n")]);
    let left = git(&w.app(), &["merge-base", "HEAD", "origin/main"]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    let report = w.report();
    assert_eq!(report["base"], format!("origin/main@{}", &left[..7]));
    let docs = &report["checks"][1];
    assert_eq!(docs["name"], "docs");
    assert_eq!(docs["status"], json!({"skipped": "paths_unaffected"}));
}

#[test]
fn a_mistake_in_the_file_on_main_does_not_stop_everyone() {
    let w = World::new(&[(".preci.yml", &config(&check("old", 0)))]);
    w.merged(&[(".preci.yml", "version: 1\nchecks: [\n")]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.checks(), ["old"]);
    assert!(said.contains("can't be read"), "{said}");
}

/// Without a `.preci.yml`, the workflows say what to run.
#[test]
fn checks_that_are_detected_come_from_the_workflows_on_main() {
    let w = World::new(&[(WORKFLOW, &workflow(&["git --version"]))]);
    w.merged(&[(WORKFLOW, &workflow(&["git --version", "git --exec-path"]))]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.checks(), ["test/git-version", "test/git-exec-path"]);
}

#[test]
fn a_branch_that_changes_only_ci_files_still_goes_ahead() {
    let w = World::new(&[(".preci.yml", &config(&check("old", 1)))]);
    git(&w.app(), &["checkout", "-q", "-B", "feat", "main"]);
    write(&w.app(), ".preci.yml", &config(&check("mine", 1)));
    w.commit("checks");
    w.merged(&[("src/a.txt", "two\n")]);
    for (code, said) in [w.git_push(), w.agent()] {
        assert_eq!(code, 0, "{said}");
        assert!(said.contains("did not run"), "{said}");
    }
}

// ---- the look itself -------------------------------------------------------------------------

#[test]
fn the_remote_is_asked_at_most_every_few_minutes() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    let logs = tempfile::tempdir().unwrap();
    let push = || {
        let mut cmd = w.preci(&["hook", "git", "pre-push", "origin", "x"]);
        cmd.env("GIT_TRACE2_EVENT", logs.path());
        let (code, said) = World::feed(cmd, &w.refs_of_push());
        assert_eq!((code, said.as_str()), (0, ""));
    };
    push();
    push();
    assert_eq!(asked(logs.path()), 1);
    w.later();
    push();
    assert_eq!(asked(logs.path()), 2);
}

#[test]
fn a_command_that_is_no_push_starts_no_git() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    let mut cmd = w.preci(&["hook", "claude", "pre-tool-use"]);
    cmd.env("PRECI_TEST_TRIPWIRE", "process,config,index");
    assert_eq!(w.agent_with(cmd, "ls -la"), (0, String::new()));
}

#[test]
fn offline_the_known_checks_run_and_their_age_is_said() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    w.merged(&[("other.txt", "x\n")]);
    assert_eq!(w.git_push().0, 0);
    w.later();
    w.offline();
    for (code, said) in [w.git_push(), w.agent(), w.run(&["run"])] {
        assert_eq!(code, 0, "{said}");
        assert!(said.contains("3 hours ago"), "{said}");
        assert!(said.contains("`git fetch origin`"), "{said}");
    }
    assert_eq!(w.checks(), ["unit"]);
}

/// `origin/main` is left, and no remote has that name.
#[test]
fn without_the_remote_there_is_nobody_to_ask_and_nothing_to_say() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    let main = git(&w.app(), &["rev-parse", "origin/main"]);
    git(&w.app(), &["remote", "remove", "origin"]);
    git(&w.app(), &["update-ref", "refs/remotes/origin/main", &main]);
    assert_eq!(w.git_push(), (0, String::new()));
}

/// A server that takes the connection and never answers, and one that wants a password.
#[test]
fn a_remote_that_hangs_or_asks_for_a_password_does_not_hold_the_push() {
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_url = format!("git://{}/app.git", silent.local_addr().unwrap());
    let locked = TcpListener::bind("127.0.0.1:0").unwrap();
    let locked_url = format!("http://{}/app.git", locked.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in locked.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(
                b"HTTP/1.1 401 No\r\nWWW-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    for url in [silent_url, locked_url] {
        let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
        git(&w.app(), &["remote", "set-url", "origin", &url]);
        let started = Instant::now();
        let mut cmd = w.preci(&["hook", "git", "pre-push", "origin", "x"]);
        cmd.env_remove("PRECI_TEST_LOOK_MS");
        let (code, said) = World::feed(cmd, &w.refs_of_push());
        assert_eq!(code, 0, "{said}");
        assert!(said.contains("could not ask `origin`"), "{said}");
        // Ten seconds, and what a busy computer needs for the rest of a push.
        assert!(started.elapsed() < Duration::from_secs(110), "{url}");
        // Not again right away. On a busy computer the push alone may take that long.
        let state = fs::read_to_string(w.app().join(".git/preci/main/state.json")).unwrap();
        let state: Value = serde_json::from_str(&state).unwrap();
        let since = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_secs();
        let logs = tempfile::tempdir().unwrap();
        let mut cmd = w.preci(&["hook", "git", "pre-push", "origin", "x"]);
        cmd.env("GIT_TRACE2_EVENT", logs.path());
        assert_eq!(World::feed(cmd, &w.refs_of_push()).0, 0);
        if since < state["looked_at"].as_u64().unwrap() + 30 {
            assert_eq!(asked(logs.path()), 0, "{url}");
        }
    }
}

// ---- hosted CI and .preci.yml ----------------------------------------------------------------

const UPDATE: &str = "`preci propose --update`";

/// The line about checks that `.preci.yml` lacks. The results name all checks too.
fn about_drift(said: &str) -> &str {
    let line = said.lines().find(|line| line.contains(UPDATE));
    line.unwrap_or_else(|| panic!("nothing about it: {said}"))
}

fn drifted() -> World {
    let file = format!(
        "# Ours\nversion: 1\nchecks:\n  \"test/git-version\":\n    run: \"git --version\"\n    shell: true\n{}mode: block # keep\n",
        check("unit", 0)
    );
    let w = World::new(&[
        (".preci.yml", &file),
        (WORKFLOW, &workflow(&["git --version"])),
    ]);
    w.merged(&[(WORKFLOW, &workflow(&["git --version", "git --exec-path"]))]);
    w
}

#[test]
fn a_new_check_in_a_workflow_is_named_once() {
    let w = drifted();
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    let line = about_drift(&said);
    assert!(line.contains("test/git-exec-path"), "{said}");
    assert!(!line.contains("test/git-version"), "{said}");
    let (_, said) = w.git_push();
    assert!(!said.contains(UPDATE), "{said}");
    // Another commit on main doesn't make it news.
    w.merged(&[("other.txt", "x\n")]);
    w.later();
    let (_, said) = w.git_push();
    assert!(!said.contains(UPDATE), "{said}");
}

#[test]
fn a_changed_step_replaces_the_old_command_only_if_nobody_edited_it() {
    let own = "  \"test/first\":\n    run: \"git --version\"\n    shell: true\n  \"test/second\":\n    run: \"git --version --build-options\"\n    shell: true\n";
    let steps = |first: &str, second: &str| {
        format!(
            "on: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - name: first\n        run: {first}\n      - name: second\n        run: {second}\n"
        )
    };
    let w = World::new(&[
        (".preci.yml", &config(own)),
        (WORKFLOW, &steps("git --version", "git --html-path")),
    ]);
    w.merged(&[(WORKFLOW, &steps("git --exec-path", "git --man-path"))]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    let line = about_drift(&said);
    assert!(line.contains("test/first"), "{said}");
    assert!(!line.contains("test/second"), "{said}");
    let (code, said) = w.run(&["propose", "--update", "--dry-run"]);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("git --version → "), "{said}");
    assert!(said.contains("git --exec-path"), "{said}");
    assert!(!said.contains("test/second"), "{said}");
}

/// Whoever last changed `.preci.yml` saw the workflows of that time.
#[test]
fn checks_that_were_left_out_or_turned_off_are_not_named() {
    let file = format!(
        "{}disabled:\n  - check: test/git-exec-path\n    reason: slow\n",
        config(&check("unit", 0))
    );
    let w = World::new(&[
        (".preci.yml", &file),
        (WORKFLOW, &workflow(&["git --version"])),
    ]);
    w.merged(&[(WORKFLOW, &workflow(&["git --version", "git --exec-path"]))]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert!(!said.contains(UPDATE), "{said}");
}

// ---- main has moved --------------------------------------------------------------------------

#[test]
fn commits_that_the_branch_lacks_are_said_in_one_line() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    assert_eq!(w.git_push(), (0, String::new()));
    w.merged(&[("other.txt", "x\n")]);
    w.merged(&[("other.txt", "y\n")]);
    w.later();
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    let lines: Vec<&str> = said.lines().filter(|l| l.contains("2 commits")).collect();
    assert_eq!(lines.len(), 1, "{said}");
    assert!(lines[0].contains("`main`"), "{said}");
    assert!(!said.contains("conflict"), "{said}");
}

#[test]
fn files_that_would_conflict_are_named_and_nothing_is_written() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    write(&w.app(), "src/a.txt", "mine\n");
    w.commit("mine");
    w.merged(&[("src/a.txt", "theirs\n")]);
    for (code, said) in [w.git_push(), w.agent()] {
        assert_eq!(code, 0, "{said}");
        assert!(said.contains("1 commit "), "{said}");
        assert!(said.contains("conflict"), "{said}");
        assert!(said.contains("src/a.txt"), "{said}");
    }
    assert_eq!(git(&w.app(), &["status", "--porcelain"]), "");
    // The merge that was tried left no file with both sides in the repo.
    let listed = git(
        &w.app(),
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objecttype) %(objectname)",
        ],
    );
    for blob in listed.lines().filter_map(|l| l.strip_prefix("blob ")) {
        let text = git(&w.app(), &["cat-file", "blob", blob]);
        assert!(!text.contains("<<<<<<<"), "{text}");
    }
}

// ---- does a commit have it? ------------------------------------------------------------------

fn has_main(w: &World) -> HasMain {
    let repo = preci_core::git::Repo::discover(&w.app()).unwrap().unwrap();
    // This runs in the test itself, with the ten seconds that a person gets.
    for _ in 0..5 {
        match preci_cli::main_branch::has_main(&repo, "HEAD") {
            HasMain::Unknown(why) if why.contains("did not answer") => {
                fs::remove_file(w.app().join(".git/preci/main/state.json")).unwrap();
            }
            other => return other,
        }
    }
    panic!("this computer is too busy for a git that takes ten seconds");
}

#[test]
fn a_commit_without_the_newest_main_gets_the_command_that_brings_it() {
    let files = [(".preci.yml", &*config(&check("unit", 0)))];
    for (setting, command) in [
        (("x.y", "z"), "git pull --no-rebase origin main"),
        (("pull.rebase", "true"), "git pull --rebase origin main"),
        (
            ("branch.feat.rebase", "merges"),
            "git pull --rebase origin main",
        ),
        (("pull.ff", "only"), "git pull --no-rebase --ff origin main"),
    ] {
        let w = World::new(&files);
        git(&w.app(), &["config", "pull.rebase", "false"]);
        git(&w.app(), &["config", setting.0, setting.1]);
        w.merged(&[("other.txt", "x\n")]);
        let expected = HasMain::No {
            branch: "main".into(),
            command: command.into(),
        };
        assert_eq!(has_main(&w), expected);
        // The command does what it promises.
        let mut args: Vec<&str> = command.split(' ').skip(1).collect();
        if !command.contains("--rebase") {
            args.insert(1, "--no-edit");
        }
        git(&w.app(), &args);
        assert_eq!(has_main(&w), HasMain::Yes, "{command}");
    }
}

#[test]
fn a_look_that_failed_says_why_and_a_fetch_ends_it() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    w.offline();
    // Twice: the second time, the failure is the known answer.
    for _ in 0..2 {
        let HasMain::Unknown(why) = has_main(&w) else {
            panic!("the remote is gone");
        };
        assert!(why.contains("could not ask `origin`"), "{why}");
        assert!(why.contains("`git fetch origin`"), "{why}");
    }
    let remote = w.tmp.path().join("remote.git");
    fs::rename(w.tmp.path().join("gone.git"), remote).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    git(&w.app(), &["fetch", "-q", "origin"]);
    assert_eq!(has_main(&w), HasMain::Yes);
}

#[test]
fn a_clone_without_history_and_a_repo_without_a_remote_can_not_tell() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    w.merged(&[("other.txt", "x\n")]);
    let head = git(&w.app(), &["rev-parse", "HEAD"]);
    fs::write(w.app().join(".git/shallow"), head + "\n").unwrap();
    let said = has_main(&w);
    assert!(
        matches!(&said, HasMain::Unknown(why) if why.contains("--unshallow")),
        "{said:?}"
    );
    let alone = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    git(&alone.app(), &["remote", "remove", "origin"]);
    let said = has_main(&alone);
    assert!(matches!(said, HasMain::Unknown(_)), "{said:?}");
}

/// Nothing connects the two histories, so a plain pull would refuse.
#[test]
fn a_branch_with_a_history_of_its_own_gets_a_pull_that_works() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    git(&w.app(), &["checkout", "-q", "--orphan", "alone"]);
    w.commit("alone");
    let HasMain::No { command, .. } = has_main(&w) else {
        panic!("it has nothing of main");
    };
    let mut args: Vec<&str> = command.split(' ').skip(1).collect();
    args.insert(1, "--no-edit");
    git(&w.app(), &args);
    assert_eq!(has_main(&w), HasMain::Yes);
}
