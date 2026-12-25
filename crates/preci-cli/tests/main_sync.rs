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
/// preci runs a step that it finds here only when it knows the command, such as `node --test`.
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
        for test in ["version", "files", "html", "exec", "man"] {
            write(&w.app(), &format!("{test}.test.js"), "\n");
        }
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

    /// A person looks at the new commands and approves them.
    fn approve(&self) {
        let mut cmd = self.preci(&["approve", "policy"]);
        cmd.env("PRECI_TEST_APPROVE_CODE", "amber-fern");
        let (code, said) = World::feed(cmd, "");
        assert_eq!(code, 0, "{said}");
    }

    fn remote(&self) -> PathBuf {
        self.tmp.path().join("remote.git")
    }

    fn state(&self) -> Value {
        let file = self.app().join(".git/preci/main/state.json");
        serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
    }

    /// The names of the checks that ran and passed.
    fn passed(&self) -> Vec<String> {
        let report = self.report();
        let all = report["checks"].as_array().unwrap().iter();
        all.filter(|c| c["status"] == "passed" || c["status"] == "cached")
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect()
    }

    /// `app` becomes a clone that has no file but the ones that are checked out.
    fn partial(&self) {
        self.partial_clone();
        git(&self.app(), &["checkout", "-q", "-b", "feat"]);
        write(&self.app(), "work.txt", "work\n");
        self.commit("work");
    }

    /// The clone of [`World::partial`], still on `main`.
    fn partial_clone(&self) {
        for key in ["uploadpack.allowFilter", "uploadpack.allowAnySHA1InWant"] {
            git(&self.remote(), &["config", key, "true"]);
        }
        fs::rename(self.app(), self.tmp.path().join("before")).unwrap();
        let url = format!("file://{}", slashes(&self.remote()));
        let clone = [
            "clone",
            "-q",
            "--filter=blob:none",
            "-c",
            "core.autocrlf=false",
        ];
        git(self.tmp.path(), &[&clone[..], &[&url, "app"]].concat());
    }

    /// The loose object `id` of `app` is gone.
    fn lose(&self, id: &str) {
        let object = self
            .app()
            .join(".git/objects")
            .join(&id[..2])
            .join(&id[2..]);
        let mut permissions = fs::metadata(&object).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&object, permissions).unwrap();
        fs::remove_file(object).unwrap();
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

fn slashes(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    match path.starts_with('/') {
        true => path,
        false => format!("/{path}"),
    }
}

/// The line of a run that says that `name` on the default branch waits, so the newest commit of it was
/// read, and the checks approved earlier ran.
fn waits_for(name: &str) -> String {
    format!("wait for a person (`{name}`)")
}

/// A check that leaves the folder `<name>` behind, so that nobody can doubt whether it ran.
fn marks(name: &str) -> String {
    format!("  {name}: {{ run: [git, init, -q, \"{name}\"] }}\n")
}

/// The commands of the gits that wrote these logs.
fn gits(dir: &Path) -> Vec<String> {
    let mut all = Vec::new();
    for file in fs::read_dir(dir).unwrap() {
        let text = fs::read_to_string(file.unwrap().path()).unwrap();
        for line in text.lines().filter(|l| l.contains(r#""event":"start""#)) {
            let event: Value = serde_json::from_str(line).unwrap();
            let words = event["argv"].as_array().unwrap().iter();
            let words: Vec<&str> = words.map(|w| w.as_str().unwrap()).collect();
            all.push(words.join(" "));
        }
    }
    all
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
    // Also the first time that preci sees this repo: nobody here has seen the command.
    for (code, said) in [w.git_push(), w.agent(), w.run(&["run"])] {
        assert_eq!(code, 0, "{said}");
        assert!(said.contains(&waits_for("now")), "{said}");
        assert!(said.contains("preci approve policy"), "{said}");
        assert_eq!(w.checks(), ["old"], "{said}");
    }
    w.approve();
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
    // The command from before runs meanwhile, and passes.
    assert_eq!(code, 0, "{said}");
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

/// What the checkout has runs. What only the fetched commit has waits, at the first use too.
#[test]
fn only_the_new_command_on_main_waits_and_the_first_use_is_no_exception() {
    let w = World::new(&[(".preci.yml", &config(&marks("known")))]);
    w.merged(&[(".preci.yml", &config(&(marks("known") + &marks("fresh"))))]);
    for (_, said) in [w.git_push(), w.agent(), w.run(&["run"])] {
        assert!(said.contains(&waits_for("fresh")), "{said}");
        assert!(said.contains("preci approve policy"), "{said}");
        assert!(!w.app().join("fresh").exists(), "{said}");
        assert_eq!(w.passed(), ["known"], "{said}");
    }
    w.approve();
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert!(w.app().join("fresh").exists(), "{said}");
}

/// The other thing that `main` can have first: a `.preci.yml`, where there was none.
#[test]
fn the_first_file_on_main_waits_as_well() {
    let w = World::new(&[]);
    w.merged(&[(".preci.yml", &config(&marks("fresh")))]);
    let (code, said) = w.git_push();
    assert_ne!(code, 0, "{said}");
    assert!(said.contains("git init -q fresh"), "{said}");
    assert!(!w.app().join("fresh").exists());
}

/// Without a `.preci.yml`, the workflows say what to run.
#[test]
fn checks_that_are_detected_come_from_the_workflows_on_main() {
    let w = World::new(&[(WORKFLOW, &workflow(&["node --test version.test.js"]))]);
    w.merged(&[(
        WORKFLOW,
        &workflow(&["node --test version.test.js", "node --test files.test.js"]),
    )]);
    // There is no `.preci.yml` that could run as it was approved, so nothing runs.
    for (code, said) in [w.git_push(), w.run(&["run"])] {
        assert_ne!(code, 0, "{said}");
        assert!(said.contains("node --test files.test.js"), "{said}");
        assert!(said.contains("preci approve policy"), "{said}");
    }
    w.approve();
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert_eq!(
        w.passed(),
        [
            "test/node-test-version-test-js",
            "test/node-test-files-test-js"
        ]
    );
}

#[test]
fn a_workflow_that_main_removed_does_not_run_on_and_its_first_one_counts() {
    let w = World::new(&[
        (WORKFLOW, &workflow(&["node --test files.test.js"])),
        (
            ".github/workflows/b.yml",
            &workflow(&["node --test version.test.js"]),
        ),
    ]);
    fs::remove_file(w.tmp.path().join("other").join(WORKFLOW)).unwrap();
    w.merged(&[]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.checks(), ["test/node-test-version-test-js"], "{said}");

    let w = World::new(&[]);
    w.merged(&[(WORKFLOW, &workflow(&["node --test files.test.js"]))]);
    let (_, said) = w.git_push();
    assert!(said.contains("node --test files.test.js"), "{said}");
    assert!(said.contains("preci approve policy"), "{said}");
    w.approve();
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.passed(), ["test/node-test-files-test-js"], "{said}");
}

#[test]
fn a_branch_that_edits_a_workflow_runs_its_own_and_says_so() {
    let w = World::new(&[(WORKFLOW, &workflow(&["node --test version.test.js"]))]);
    write(&w.app(), WORKFLOW, &workflow(&["node --test html.test.js"]));
    w.commit("edit");
    write(&w.app(), "src/a.txt", "two\n");
    w.commit("more");
    w.merged(&[(WORKFLOW, &workflow(&["node --test exec.test.js"]))]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.checks(), ["test/node-test-html-test-js"]);
    assert!(said.contains("its own workflows"), "{said}");
}

/// `npm run go` runs what the `package.json` in the checkout says, whatever the one on main has.
#[test]
fn a_step_on_main_is_judged_by_the_scripts_that_would_run() {
    let scripts = |go: &str| format!("{{\"scripts\": {{\"go\": \"{go}\"}}}}\n");
    let w = World::new(&[
        ("package.json", &scripts("git init -q published")),
        (WORKFLOW, &workflow(&["node --test version.test.js"])),
    ]);
    w.merged(&[
        ("package.json", &scripts("node --test files.test.js")),
        (
            WORKFLOW,
            &workflow(&["node --test version.test.js", "npm run go"]),
        ),
    ]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.passed(), ["test/node-test-version-test-js"], "{said}");
    assert!(!said.contains("preci approve policy"), "{said}");
}

/// Branches from before the file had none, so a mistake in it is no reason to stop them.
#[test]
fn a_first_file_with_a_mistake_does_not_stop_older_branches() {
    let org = "org: { server: \"https://preci.test\", bundle_keys: [\"x\"] }\n";
    for more in ["", org, "shared: acme/ci\n"] {
        let w = World::new(&[(WORKFLOW, &workflow(&["node --test version.test.js"]))]);
        w.merged(&[(".preci.yml", &format!("version: 1\n{more}checks: [\n"))]);
        let (code, said) = w.git_push();
        assert_eq!(code, 0, "{more}: {said}");
        assert_eq!(
            w.passed(),
            ["test/node-test-version-test-js"],
            "{more}: {said}"
        );
        assert!(said.contains("can't be read"), "{said}");
    }
}

// ---- when the newest commit can't be read ------------------------------------------------------

/// `git prune` may delete the commit, because no ref holds it.
#[test]
fn a_newest_commit_that_was_deleted_here_is_fetched_again_or_said_to_be_gone() {
    let packs = |w: &World| -> Vec<PathBuf> {
        let dir = w.app().join(".git/objects/pack");
        let files = fs::read_dir(dir).unwrap();
        files.map(|f| f.unwrap().path()).collect()
    };
    for offline in [false, true] {
        let w = World::new(&[(".preci.yml", &config(&marks("known")))]);
        let before = packs(&w);
        w.merged(&[(".preci.yml", &config(&(marks("known") + &check("now", 0))))]);
        let (_, said) = w.git_push();
        assert!(said.contains("now"), "{said}");
        let new = packs(&w).into_iter().filter(|f| !before.contains(f));
        for file in new {
            #[cfg(windows)]
            sandboxed("attrib").arg("-r").arg(&file).status().unwrap();
            fs::remove_file(file).unwrap();
        }
        let tip = w.state()["tip"].as_str().unwrap().to_string();
        let there = || {
            let mut ask = sandboxed("git");
            ask.arg("-C").arg(w.app()).args(["cat-file", "-e", &tip]);
            ask.output().unwrap().status.success()
        };
        assert!(!there());
        if offline {
            w.offline();
        }
        let (code, said) = w.git_push();
        assert_eq!(there(), !offline);
        assert_eq!(w.passed(), ["known"], "{said}");
        if offline {
            assert_eq!(code, 0, "{said}");
            assert!(said.contains("could not ask `origin`"), "{said}");
        } else {
            assert!(said.contains(&waits_for("now")), "{said}");
        }
    }
}

/// A clone without all files gets the few that matter while it asks, and nothing at another time.
#[test]
fn a_partial_clone_gets_the_checks_and_never_waits_for_a_file() {
    let w = World::new(&[
        (".preci.yml", &config(&marks("known"))),
        (WORKFLOW, &workflow(&["node --test version.test.js"])),
    ]);
    w.partial();
    w.merged(&[
        (".preci.yml", &config(&(marks("known") + &marks("fresh")))),
        (WORKFLOW, &workflow(&["node --test exec.test.js"])),
    ]);
    let (_, said) = w.git_push();
    assert!(said.contains(&waits_for("fresh")), "{said}");

    // Now the commit is here, and its files are not.
    w.merged(&[
        (".preci.yml", &config(&(marks("known") + &marks("later")))),
        (WORKFLOW, &workflow(&["node --test html.test.js"])),
    ]);
    git(&w.app(), &["fetch", "-q", "origin"]);
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("git://{}/app.git", silent.local_addr().unwrap());
    git(&w.app(), &["remote", "set-url", "origin", &url]);
    let logs = tempfile::tempdir().unwrap();
    let mut cmd = w.preci(&["hook", "git", "pre-push", "origin", "x"]);
    cmd.env("PRECI_TEST_LOOK_MS", "3000")
        .env("PRECI_TEST_PATIENCE_MS", "1")
        .env("GIT_TRACE2_EVENT", logs.path());
    let (code, said) = World::feed(cmd, &w.refs_of_push());
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.checks(), ["known"], "{said}");
    assert!(said.contains("not on this computer"), "{said}");
    // A fetch gets no files here, so the command is the one that does.
    let line = said.lines().find(|l| l.contains("not on this computer"));
    assert!(line.is_some_and(|l| l.ends_with(":.preci.yml`")), "{said}");
    let fetches = gits(logs.path());
    let fetches: Vec<_> = fetches.iter().filter(|g| g.contains(" fetch ")).collect();
    assert!(fetches.is_empty(), "{fetches:?}");
}

/// A push must not get to choose its own checks because nobody can read the approved ones.
#[test]
fn a_file_that_nobody_can_read_is_not_taken_for_none() {
    let w = World::new(&[(WORKFLOW, &workflow(&["node --test version.test.js"]))]);
    w.partial();
    w.merged(&[(".preci.yml", &config(&check("unit", 1)))]);
    git(&w.app(), &["fetch", "-q", "origin"]);
    w.offline();
    write(&w.app(), ".preci.yml", &config(&marks("mine")));
    for (code, said) in [w.git_push(), w.agent()] {
        assert_ne!(code, 0, "{said}");
        assert!(said.contains(":.preci.yml`"), "{said}");
        assert!(!w.app().join("mine").exists(), "{said}");
    }
}

// ---- who is asked ------------------------------------------------------------------------------

/// What another address said, five minutes ago or now, is no answer about this one.
#[test]
fn another_address_or_default_branch_is_asked_at_once() {
    let w = World::new(&[(".preci.yml", &config(&marks("known")))]);
    assert_eq!(w.git_push().0, 0);
    let second = w.tmp.path().join("second.git");
    let url = second.to_string_lossy().into_owned();
    git(
        w.tmp.path(),
        &["clone", "-q", "--bare", &slashes_plain(&w.remote()), &url],
    );
    let other = w.tmp.path().join("other");
    write(
        &other,
        ".preci.yml",
        &config(&(marks("known") + &marks("second"))),
    );
    git(&other, &["commit", "-qam", "second"]);
    git(&other, &["push", "-q", &url, "main"]);
    git(&w.app(), &["remote", "set-url", "origin", &url]);
    let (_, said) = w.git_push();
    assert!(said.contains(&waits_for("second")), "{said}");

    // Its answer doesn't hold for a third one, which can't be asked.
    git(&w.app(), &["remote", "set-url", "origin", &(url + ".gone")]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.checks(), ["known"], "{said}");
    assert!(matches!(has_main(&w), HasMain::Unknown(_)));

    let w = World::new(&[(".preci.yml", &config(&marks("known")))]);
    assert_eq!(w.git_push().0, 0);
    let other = w.tmp.path().join("other");
    git(&other, &["checkout", "-q", "-b", "trunk"]);
    write(
        &other,
        ".preci.yml",
        &config(&(marks("known") + &marks("trunk"))),
    );
    git(&other, &["commit", "-qam", "trunk"]);
    git(&other, &["push", "-q", "origin", "trunk"]);
    git(&w.remote(), &["symbolic-ref", "HEAD", "refs/heads/trunk"]);
    git(&w.app(), &["fetch", "-q", "origin"]);
    git(&w.app(), &["remote", "set-head", "origin", "trunk"]);
    let (_, said) = w.git_push();
    assert!(said.contains(&waits_for("trunk")), "{said}");
}

fn slashes_plain(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[test]
fn commits_that_were_taken_back_from_main_count_no_more() {
    let w = World::new(&[(".preci.yml", &config(&marks("known")))]);
    let old = git(&w.remote(), &["rev-parse", "main"]);
    w.merged(&[(".preci.yml", &config(&(marks("known") + &marks("dropped"))))]);
    let (_, said) = w.git_push();
    assert!(said.contains("dropped"), "{said}");
    let dropped = git(&w.remote(), &["rev-parse", "main"]);
    // The person even has it in the own copy of the branch.
    git(&w.app(), &["fetch", "-q", "origin"]);
    git(&w.remote(), &["update-ref", "refs/heads/main", &old]);
    w.later();
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.checks(), ["known"], "{said}");
    assert_eq!(has_main(&w), HasMain::Yes { tip: old.clone() });

    // Somebody replaced it: the commit with the old one doesn't have the new one.
    git(&w.app(), &["merge", "-q", "--no-edit", &dropped]);
    let other = w.tmp.path().join("other");
    git(&other, &["reset", "-q", "--hard", &old]);
    write(&other, "instead.txt", "x\n");
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-q", "-m", "instead"]);
    git(&other, &["push", "-q", "--force", "origin", "main"]);
    let now = git(&other, &["rev-parse", "HEAD"]);
    let said = has_main(&w);
    assert!(
        matches!(&said, HasMain::No { tip, .. } if *tip == now),
        "{said:?}"
    );
}

/// In a fork, the pull request goes to the parent, so its default branch counts.
#[test]
fn in_a_fork_the_parent_is_asked_as_propose_does() {
    let w = World::new(&[(".preci.yml", &config(&marks("known")))]);
    let parent = w.tmp.path().join("parent.git");
    let plain = slashes_plain(&parent);
    git(
        w.tmp.path(),
        &["clone", "-q", "--bare", &slashes_plain(&w.remote()), &plain],
    );
    let app = w.app();
    let mine = "https://github.com/me/app";
    let theirs = "https://github.com/acme/app";
    git(&app, &["remote", "set-url", "origin", mine]);
    git(&app, &["remote", "add", "upstream", theirs]);
    let lead = |url: &str, to: &str| git(&app, &["config", &format!("url.{to}.insteadOf"), url]);
    lead(mine, &slashes_plain(&w.remote()));
    lead(theirs, &plain);
    let other = w.tmp.path().join("other");
    write(
        &other,
        ".preci.yml",
        &config(&(marks("known") + &marks("theirs"))),
    );
    git(&other, &["commit", "-qam", "theirs"]);
    git(&other, &["push", "-q", &plain, "main"]);

    let bin = w.tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let gh = if cfg!(windows) { "gh.exe" } else { "gh" };
    fs::copy(preci_stubs::gh_path(), bin.join(gh)).unwrap();
    let answers = w.tmp.path().join("answers.json");
    let push = || {
        let rest = std::env::var_os("PATH").unwrap_or_default();
        let paths = std::iter::once(bin.clone()).chain(std::env::split_paths(&rest));
        let mut cmd = w.preci(&["hook", "git", "pre-push", "origin", "x"]);
        cmd.env("PATH", std::env::join_paths(paths).unwrap())
            .env("PRECI_STUB_GH_ANSWERS", &answers);
        World::feed(cmd, &w.refs_of_push())
    };
    // Without an answer from GitHub it is a repo like any other.
    let (code, said) = push();
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.checks(), ["known"], "{said}");
    let answer = json!({"api repos/me/app": {"parent": {"full_name": "acme/app"}}});
    fs::write(&answers, answer.to_string()).unwrap();
    w.later();
    for _ in 0..2 {
        let (_, said) = push();
        assert!(said.contains(&waits_for("theirs")), "{said}");
        assert!(
            said.contains("git pull --no-rebase upstream main"),
            "{said}"
        );
    }
    let calls = fs::read_to_string(w.tmp.path().join("answers.json.calls")).unwrap();
    assert_eq!(calls.lines().count(), 2, "{calls}");
    let said = has_main(&w);
    assert!(
        matches!(&said, HasMain::No { command, .. } if command.contains("upstream")),
        "{said:?}"
    );
    // Once it was fetched, too.
    git(&app, &["fetch", "-q", "upstream"]);
    let (_, said) = push();
    assert!(said.contains(&waits_for("theirs")), "{said}");
    let base = w.report()["base"].as_str().unwrap().to_string();
    assert!(base.starts_with("upstream/main@"), "{base}");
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

/// Two worktrees push at the same moment: one asks, the other takes its answer.
#[test]
fn two_pushes_at_once_ask_once() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    w.merged(&[("other.txt", "x\n")]);
    let logs = tempfile::tempdir().unwrap();
    let push = || {
        let mut cmd = w.preci(&["hook", "git", "pre-push", "origin", "x"]);
        cmd.env("GIT_TRACE2_EVENT", logs.path());
        World::feed(cmd, &w.refs_of_push())
    };
    std::thread::scope(|s| {
        for push in [s.spawn(push), s.spawn(push)] {
            let (code, said) = push.join().unwrap();
            assert_eq!(code, 0, "{said}");
            assert!(!said.contains("could not ask"), "{said}");
        }
    });
    assert_eq!(asked(logs.path()), 1);
}

/// A fetch that takes longer than a push may wait goes on, and the next push has it.
#[test]
fn a_long_fetch_ends_in_the_background_and_leaves_nothing_half_done() {
    let w = World::new(&[(".preci.yml", &config(&marks("known")))]);
    w.merged(&[(".preci.yml", &config(&(marks("known") + &marks("fresh"))))]);
    // It says where main is, and then sends nothing until `go` is there.
    let mark = |name: &str| slashes_plain(&w.tmp.path().join(name));
    let (asked_once, go) = (mark("asked"), mark("go"));
    let slow = format!(
        "if test -e '{asked_once}'; then until test -e '{go}'; do sleep 1; done; fi; touch '{asked_once}'; git-upload-pack"
    );
    git(&w.app(), &["config", "remote.origin.uploadpack", &slow]);
    let mut cmd = w.preci(&["hook", "git", "pre-push", "origin", "x"]);
    cmd.env("PRECI_TEST_LOOK_MS", "15000");
    let (code, said) = World::feed(cmd, &w.refs_of_push());
    assert_eq!(code, 0, "{said}");
    assert_eq!(w.checks(), ["known"], "{said}");
    assert!(said.contains("could not ask `origin`"), "{said}");
    assert!(!w.app().join(".git/preci/main/incoming").exists());
    fs::write(&go, "").unwrap();
    let tip = git(&w.remote(), &["rev-parse", "main"]);
    let until = Instant::now() + Duration::from_secs(180);
    while w.state()["tip"] != tip.as_str() {
        assert!(Instant::now() < until, "it never came: {}", w.state());
        std::thread::sleep(Duration::from_millis(300));
    }
    let logs = tempfile::tempdir().unwrap();
    let mut cmd = w.preci(&["hook", "git", "pre-push", "origin", "x"]);
    cmd.env("GIT_TRACE2_EVENT", logs.path());
    let (_, said) = World::feed(cmd, &w.refs_of_push());
    assert!(said.contains(&waits_for("fresh")), "{said}");
    assert_eq!(asked(logs.path()), 0);
    let mut dirs = vec![
        w.app().join(".git/objects"),
        w.app().join(".git/preci/main"),
    ];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with("tmp_") && name != "incoming", "{name}");
            if entry.path().is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    git(&w.app(), &["fsck", "--connectivity-only"]);
}

/// The Stop hook runs at the end of each turn of an agent, so it asks no remote and does not read
/// the newest workflows again and again.
#[test]
fn the_stop_hook_does_not_do_more_because_main_moved() {
    let count = |moved: bool| {
        let w = World::new(&[(WORKFLOW, &workflow(&["node --test version.test.js"]))]);
        if moved {
            w.merged(&[(WORKFLOW, &workflow(&["node --test exec.test.js"]))]);
        }
        w.git_push();
        let stop = || {
            let logs = tempfile::tempdir().unwrap();
            let mut cmd = w.preci(&["hook", "claude", "stop"]);
            cmd.env("GIT_TRACE2_EVENT", logs.path());
            World::feed(cmd, "{}");
            gits(logs.path())
        };
        stop();
        stop()
    };
    let (still, moved) = (count(false), count(true));
    for git in &moved {
        assert!(
            !git.contains("ls-remote") && !git.contains(" fetch"),
            "{git}"
        );
    }
    // 27 is what the hook started before preci looked at the remote.
    assert!(
        moved.len() <= still.len() + 1 && moved.len() <= 27,
        "{still:#?}\n{moved:#?}"
    );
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
        // The one of the computer can take longer to start than a push waits.
        git(&w.app(), &["config", "credential.helper", ""]);
        let logs = tempfile::tempdir().unwrap();
        let mut cmd = w.preci(&["hook", "git", "pre-push", "origin", "x"]);
        cmd.env_remove("PRECI_TEST_LOOK_MS")
            .env("PRECI_TEST_PATIENCE_MS", "1")
            .env("GIT_TRACE2_EVENT", logs.path());
        let (code, said) = World::feed(cmd, &w.refs_of_push());
        assert_eq!(code, 0, "{said}");
        assert!(said.contains("could not ask `origin`"), "{said}");
        if url.starts_with("http") {
            // `git fetch` would ask for the password again, and preci can't answer.
            assert!(said.contains("credential.helper"), "{said}");
        }
        // From the start of the git that asks. The rest of a push can take long on a busy computer.
        // A look that ran out of time goes on in the background and asks again, so this is the
        // first of those gits, whichever log the folder lists first.
        let asking = fs::read_dir(logs.path()).unwrap().filter_map(|file| {
            let file = file.unwrap().path();
            let text = fs::read_to_string(&file).unwrap();
            let meta = fs::metadata(&file).unwrap();
            text.contains("ls-remote")
                .then(|| meta.created().or(meta.modified()).unwrap())
        });
        let asking = asking.min().unwrap().duration_since(std::time::UNIX_EPOCH);
        let looked = w.state()["looked_at"].as_u64().unwrap();
        let took = looked.saturating_sub(asking.unwrap().as_secs());
        assert!(took <= 15, "{url}: {took} seconds");
        assert!(
            url.starts_with("http") || took >= 8,
            "{url}: {took} seconds"
        );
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
        "# Ours\nversion: 1\nchecks:\n  \"test/node-test-version-test-js\":\n    run: \"node --test version.test.js\"\n    shell: true\n{}mode: block # keep\n",
        check("unit", 0)
    );
    let w = World::new(&[
        (".preci.yml", &file),
        (WORKFLOW, &workflow(&["node --test version.test.js"])),
    ]);
    w.merged(&[(
        WORKFLOW,
        &workflow(&["node --test version.test.js", "node --test exec.test.js"]),
    )]);
    w
}

#[test]
fn a_new_check_in_a_workflow_is_named_once() {
    let w = drifted();
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    let line = about_drift(&said);
    assert!(line.contains("test/node-test-exec-test-js"), "{said}");
    assert!(!line.contains("test/node-test-version-test-js"), "{said}");
    let (_, said) = w.git_push();
    assert!(!said.contains(UPDATE), "{said}");
    // Another commit on main doesn't make it news.
    w.merged(&[("other.txt", "x\n")]);
    w.later();
    let (_, said) = w.git_push();
    assert!(!said.contains(UPDATE), "{said}");
}

/// An edit that only this person has is nothing that hosted CI and the others know.
#[test]
fn a_check_that_only_the_file_here_has_is_still_named() {
    let w = drifted();
    let own = "  \"test/node-test-exec-test-js\":\n    run: \"node --test exec.test.js\"\n    shell: true\n";
    write(&w.app(), ".preci.yml", &config(&(check("unit", 0) + own)));
    let (_, said) = w.run(&["run"]);
    assert!(
        about_drift(&said).contains("test/node-test-exec-test-js"),
        "{said}"
    );
}

/// The result of a background run may never be read, so it doesn't use up the line.
#[test]
fn a_new_check_counts_as_named_only_after_somebody_saw_it() {
    let w = drifted();
    let (code, id) = w.run(&["run", "--detach"]);
    assert_eq!(code, 0, "{id}");
    let done = || {
        let runs = fs::read_dir(w.app().join(".git/preci/runs"));
        let mut runs = runs.into_iter().flatten();
        runs.any(|run| run.unwrap().path().join("done").exists())
    };
    let until = Instant::now() + Duration::from_secs(180);
    while !done() {
        assert!(Instant::now() < until, "{id}");
        std::thread::sleep(Duration::from_millis(200));
    }
    let (_, said) = w.git_push();
    assert!(
        about_drift(&said).contains("test/node-test-exec-test-js"),
        "{said}"
    );
}

#[test]
fn a_changed_step_replaces_the_old_command_only_if_nobody_edited_it() {
    let own = "  \"test/first\":\n    run: \"node --test version.test.js\"\n    shell: true\n  \"test/second\":\n    run: \"node --test files.test.js\"\n    shell: true\n";
    let steps = |first: &str, second: &str| {
        format!(
            "on: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - name: first\n        run: {first}\n      - name: second\n        run: {second}\n"
        )
    };
    let w = World::new(&[
        (".preci.yml", &config(own)),
        (
            WORKFLOW,
            &steps("node --test version.test.js", "node --test html.test.js"),
        ),
    ]);
    w.merged(&[(
        WORKFLOW,
        &steps("node --test exec.test.js", "node --test man.test.js"),
    )]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    let line = about_drift(&said);
    assert!(line.contains("test/first"), "{said}");
    assert!(!line.contains("test/second"), "{said}");
    let (code, said) = w.run(&["propose", "--update", "--dry-run"]);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("node --test version.test.js → "), "{said}");
    assert!(said.contains("node --test exec.test.js"), "{said}");
    assert!(!said.contains("test/second"), "{said}");
}

/// Whoever last changed `.preci.yml` saw the workflows of that time.
#[test]
fn checks_that_were_left_out_or_turned_off_are_not_named() {
    let file = format!(
        "{}disabled:\n  - check: test/node-test-exec-test-js\n    reason: slow\n",
        config(&check("unit", 0))
    );
    let w = World::new(&[
        (".preci.yml", &file),
        (WORKFLOW, &workflow(&["node --test version.test.js"])),
    ]);
    w.merged(&[(
        WORKFLOW,
        &workflow(&["node --test version.test.js", "node --test exec.test.js"]),
    )]);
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
    assert!(
        lines[0].contains("`git pull --no-rebase origin main`"),
        "{said}"
    );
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
        let tip = git(&w.remote(), &["rev-parse", "main"]);
        let expected = HasMain::No {
            branch: "main".into(),
            command: command.into(),
            tip: tip.clone(),
        };
        assert_eq!(has_main(&w), expected);
        // The command does what it promises.
        let mut args: Vec<&str> = command.split(' ').skip(1).collect();
        if !command.contains("--rebase") {
            args.insert(1, "--no-edit");
        }
        git(&w.app(), &args);
        assert_eq!(has_main(&w), HasMain::Yes { tip }, "{command}");
    }
}

/// Each answer is about the remote as it is now, however short ago somebody asked.
#[test]
fn a_merge_right_after_a_push_is_seen() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    assert!(matches!(has_main(&w), HasMain::Yes { .. }));
    w.merged(&[("other.txt", "x\n")]);
    assert!(matches!(has_main(&w), HasMain::No { .. }));
}

/// A remote that is gone, and an org repo, whose signed run asks for itself.
#[test]
fn where_nobody_is_asked_the_reason_is_the_real_one() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    let main = git(&w.app(), &["rev-parse", "origin/main"]);
    git(&w.app(), &["remote", "remove", "origin"]);
    git(&w.app(), &["update-ref", "refs/remotes/origin/main", &main]);
    let said = has_main(&w);
    assert!(
        matches!(&said, HasMain::Unknown(why) if why.contains("git remote add origin")),
        "{said:?}"
    );
    let key = preci_attest::keys::SecretKey::generate().public();
    let org = format!(
        "version: 1\norg: {{ server: \"https://preci.test\", bundle_keys: [\"{key}\"] }}\n"
    );
    let w = World::new(&[(".preci.yml", &org)]);
    let said = has_main(&w);
    assert!(
        matches!(&said, HasMain::Unknown(why) if why.contains("`preci verify`")),
        "{said:?}"
    );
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
    assert!(matches!(has_main(&w), HasMain::Yes { .. }));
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
    assert!(matches!(has_main(&w), HasMain::Yes { .. }));
}

// ---- what a second review found --------------------------------------------------------------

#[test]
fn a_branch_name_from_the_server_moves_no_branch_in_a_push() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    w.merged(&[("new.txt", "new\n")]);
    git(&w.app(), &["branch", "victim", "main"]);
    let before = git(&w.app(), &["rev-parse", "victim"]);
    let proxy = fake_tool_path().to_string_lossy().replace('\\', "/");
    let remote = slashes_plain(&w.remote());
    git(
        &w.app(),
        &[
            "config",
            "remote.origin.uploadpack",
            &format!(
                "\"{proxy}\" --upload-pack-head refs/heads/main:refs/heads/victim \"{remote}\""
            ),
        ],
    );
    let (_, said) = w.git_push();
    assert_eq!(git(&w.app(), &["rev-parse", "victim"]), before, "{said}");
}

/// The commit of the default branch is not here yet, so a plain look for it would make git fetch it,
/// without a limit.
#[test]
fn a_partial_clone_asks_for_a_new_commit_only_within_the_limit() {
    let w = World::new(&[(".preci.yml", &config(&marks("known")))]);
    w.partial();
    w.merged(&[("new.txt", "new\n")]);
    // The first connection answers, every later one hangs.
    let once = slashes_plain(&w.tmp.path().join("once"));
    git(
        &w.app(),
        &[
            "config",
            "remote.origin.uploadpack",
            &format!("sh -c 'mkdir \"{once}\" && exec git-upload-pack \"$1\"; sleep 45' -"),
        ],
    );
    let mut cmd = w.preci(&["hook", "git", "pre-push", "origin", "x"]);
    cmd.env("PRECI_TEST_LOOK_MS", "8000")
        .env("PRECI_TEST_PATIENCE_MS", "1");
    let started = Instant::now();
    let (code, said) = World::feed(cmd, &w.refs_of_push());
    let took = started.elapsed();
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("could not ask `origin`"), "{said}");
    assert!(took < Duration::from_secs(40), "{took:?}: {said}");
}

#[test]
fn a_remote_whose_head_names_no_branch_is_asked_for_the_known_one() {
    let w = World::new(&[(".preci.yml", &config(&marks("old")))]);
    w.merged(&[(".preci.yml", &config(&marks("old").replace("old", "now")))]);
    git(&w.remote(), &["symbolic-ref", "HEAD", "refs/heads/gone"]);
    let (_, said) = w.git_push();
    assert!(said.contains(&waits_for("now")), "{said}");
    w.approve();

    git(&w.remote(), &["branch", "-m", "main", "trunk"]);
    git(&w.remote(), &["symbolic-ref", "HEAD", "refs/heads/gone"]);
    w.later();
    let (_, said) = w.git_push();
    assert!(said.contains("could not ask `origin`"), "{said}");
    assert!(said.contains("no branch `main`"), "{said}");
}

#[test]
fn a_file_that_main_removed_does_not_run_on_in_an_older_branch() {
    let w = World::new(&[
        (".preci.yml", &config(&marks("stale"))),
        (WORKFLOW, &workflow(&["node --test version.test.js"])),
    ]);
    let other = w.tmp.path().join("other");
    fs::remove_file(other.join(".preci.yml")).unwrap();
    w.merged(&[]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert!(!w.app().join("stale").exists(), "{said}");
    assert!(said.contains("node-test-version"), "{said}");
}

#[test]
fn workflows_that_can_not_be_compared_with_main_are_said_to_be_the_own_ones() {
    let w = World::new(&[(WORKFLOW, &workflow(&["node --test version.test.js"]))]);
    git(&w.app(), &["checkout", "-q", "--orphan", "alone"]);
    w.commit("alone");
    w.merged(&[(WORKFLOW, &workflow(&["node --test files.test.js"]))]);
    let (_, said) = w.git_push();
    assert!(said.contains("no commit in common"), "{said}");
}

#[test]
fn a_first_file_that_is_gone_again_is_said_to_be_unknown() {
    let w = World::new(&[(WORKFLOW, &workflow(&["node --test version.test.js"]))]);
    w.merged(&[(".preci.yml", &config(&marks("fresh")))]);
    let (_, said) = w.git_push();
    assert!(said.contains("git init -q fresh"), "{said}");
    git(&w.app(), &["gc", "-q", "--prune=now"]);
    w.offline();
    w.later();
    let (_, said) = w.git_push();
    assert!(said.contains("newest checks are unknown"), "{said}");
}

#[test]
fn an_approved_budget_covers_a_lower_one_and_stays_what_was_seen() {
    let eval = |tokens: u32| {
        let run = marks("fresh").replace(
            " }\n",
            &format!(", kind: eval, eval: {{ tool: cases, budget: {{ tokens: {tokens} }} }} }}\n"),
        );
        config(&(check("unit", 0) + &run))
    };
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    let asks = |tokens: u32| {
        w.merged(&[(".preci.yml", &eval(tokens))]);
        w.later();
        w.git_push().1.contains("preci approve policy")
    };
    assert!(asks(100));
    w.approve();
    assert!(!asks(50));
    assert!(asks(101));
    assert!(!asks(100));
}

/// The ruling on the only check of a repo: the new command waits, and the one that the checkout has
/// still runs, so a push is not held for it.
#[test]
fn a_changed_command_on_main_waits_while_the_one_from_here_runs() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    let new = marks("fresh").replace("  fresh:", "  unit:");
    w.merged(&[(".preci.yml", &config(&new))]);
    for (code, said) in [w.git_push(), w.agent(), w.run(&["run"])] {
        assert_eq!(code, 0, "{said}");
        assert!(said.contains("preci approve policy"), "{said}");
        assert!(!w.app().join("fresh").exists(), "{said}");
        assert_eq!(w.passed(), ["unit"], "{said}");
    }
    assert_eq!(w.report()["compliance"], "stale");
    w.approve();
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert!(w.app().join("fresh").exists(), "{said}");
}

#[test]
fn a_check_that_waits_beside_others_runs_as_it_was() {
    let before = check("unit", 0) + &check("lint", 0);
    let w = World::new(&[(".preci.yml", &config(&before))]);
    let new = marks("fresh").replace("  fresh:", "  unit:") + &check("lint", 0);
    w.merged(&[(".preci.yml", &config(&new))]);
    let (code, said) = w.git_push();
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("preci approve policy"), "{said}");
    let mut passed = w.passed();
    passed.sort();
    assert_eq!(passed, ["lint", "unit"], "{said}");
    assert!(!w.app().join("fresh").exists(), "{said}");
}

/// preci's own fetch of the default branch offers git only commits that the remote gave this clone.
#[test]
fn the_look_names_no_commit_that_was_never_pushed() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    git(&w.app(), &["switch", "-q", "-c", "private"]);
    git(
        &w.app(),
        &["commit", "-q", "--allow-empty", "-m", "private"],
    );
    let private = git(&w.app(), &["rev-parse", "HEAD"]);
    git(&w.app(), &["switch", "-q", "-c", "feat2"]);
    git(
        &w.app(),
        &["commit", "-q", "--allow-empty", "-m", "unpushed"],
    );
    let unpushed = git(&w.app(), &["rev-parse", "HEAD"]);
    w.merged(&[("other.txt", "x\n")]);
    w.later();
    let trace = w.tmp.path().join("packets.log");
    let mut cmd = w.preci(&["run"]);
    cmd.env("GIT_TRACE_PACKET", &trace);
    let (code, said) = World::feed(cmd, "");
    assert_eq!(code, 0, "{said}");
    let trace = fs::read_to_string(&trace).unwrap();
    // What this side of a fetch said.
    let sent: Vec<&str> = trace.lines().filter(|l| l.contains("fetch> ")).collect();
    assert!(sent.iter().any(|l| l.contains("want ")), "{trace}");
    for id in [private, unpushed] {
        let told: Vec<&&str> = sent.iter().filter(|l| l.contains(&id)).collect();
        assert!(told.is_empty(), "{id} was sent: {told:#?}");
    }
}

#[test]
fn the_default_branch_is_asked_where_the_push_goes() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    // Fetched from a mirror that stays behind, pushed to the repo itself.
    let mirror = w.tmp.path().join("mirror.git");
    let path = |p: PathBuf| p.to_string_lossy().into_owned();
    let (from, to) = (path(w.remote()), path(mirror));
    git(w.tmp.path(), &["clone", "-q", "--mirror", &from, &to]);
    git(&w.app(), &["remote", "set-url", "origin", &to]);
    git(&w.app(), &["remote", "set-url", "--push", "origin", &from]);
    w.merged(&[("new.txt", "x\n")]);
    let (_, said) = w.run(&["run"]);
    assert!(said.contains("`main` has 1 commit"), "{said}");
}

#[test]
fn a_look_that_cannot_keep_its_lock_is_said() {
    let w = World::new(&[(".preci.yml", &config(&check("unit", 0)))]);
    // A folder where the lock file belongs can't be opened as one.
    fs::create_dir_all(w.app().join(".git/preci/main/lock")).unwrap();
    let (_, said) = w.run(&["run"]);
    assert!(
        said.contains("the newest checks there are unknown"),
        "{said}"
    );
    assert!(said.contains("preci doctor"), "{said}");
}

/// A repo of an org with a `lint` that fails. `feat` has edited `.preci.yml` and is pushed, and
/// `main` has a newer one, so the file where `feat` began is in neither of the two.
fn org_with_an_edited_file() -> World {
    let key = preci_attest::keys::SecretKey::generate().public();
    let org = format!("org: {{ server: \"https://preci.test\", bundle_keys: [\"{key}\"] }}\n");
    let first = format!("version: 1\n{org}checks:\n{}", check("lint", 1));
    let w = World::new(&[(".preci.yml", &first)]);
    write(&w.app(), ".preci.yml", &format!("{first}# mine\n"));
    w.commit("mine");
    git(&w.app(), &["push", "-q", "origin", "feat"]);
    w.merged(&[(".preci.yml", &format!("{first}{}", check("unit", 0)))]);
    w
}

/// Without the file where the branch began, nobody can tell which checks of the repo count.
fn holds_for_the_file_where_the_branch_began(w: &World) {
    for ((code, said), held) in [(w.git_push(), 1), (w.agent(), 2)] {
        assert_eq!(code, held, "{said}");
        assert!(said.contains("where this branch began"), "{said}");
        assert!(said.contains(":.preci.yml`"), "{said}");
    }
}

#[test]
fn a_partial_clone_of_an_org_repo_without_the_file_it_began_with_holds_the_push() {
    let w = org_with_an_edited_file();
    w.partial_clone();
    git(&w.app(), &["checkout", "-q", "feat"]);
    write(&w.app(), "work.txt", "more\n");
    w.commit("more");
    holds_for_the_file_where_the_branch_began(&w);
}

#[test]
fn a_lost_object_of_the_file_an_org_branch_began_with_holds_the_push() {
    let w = org_with_an_edited_file();
    git(&w.app(), &["fetch", "-q", "origin"]);
    let id = git(&w.app(), &["rev-parse", "HEAD~1:.preci.yml"]);
    w.lose(&id);
    holds_for_the_file_where_the_branch_began(&w);
}

/// The newest workflow is there on `main` and can't be read, and this branch has none: that is why
/// nothing is checked.
#[test]
fn a_new_workflow_that_cannot_be_read_is_said_to_be_why_nothing_is_checked() {
    let w = World::new(&[]);
    w.merged(&[(WORKFLOW, &workflow(&["node --test version.test.js"]))]);
    git(&w.app(), &["fetch", "-q", "origin"]);
    let id = git(&w.app(), &["rev-parse", &format!("origin/main:{WORKFLOW}")]);
    w.lose(&id);
    for (code, said) in [w.git_push(), w.agent()] {
        assert_eq!(code, 0, "{said}");
        assert!(said.contains("The newest workflows"), "{said}");
        assert!(!said.contains("This repo has no check"), "{said}");
    }
}

/// It is there already. What is left to do is to approve it.
#[test]
fn a_held_address_is_not_said_to_count_once_it_is_on_the_default_branch() {
    let key = preci_attest::keys::SecretKey::generate().public();
    let org = format!("org: {{ server: \"https://preci.test\", bundle_keys: [\"{key}\"] }}\n");
    for more in ["shared: acme/ci\n", &org] {
        let first = config(&check("unit", 0));
        let w = World::new(&[(".preci.yml", &first)]);
        w.merged(&[(".preci.yml", &format!("{first}{more}"))]);
        let (_, said) = w.git_push();
        assert!(said.contains("is new here"), "{more}: {said}");
        assert!(!said.contains("counts once it is on"), "{more}: {said}");
    }
}
