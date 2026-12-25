//! The exit test of preci without a server: two projects, one central repo with shared checks, git
//! and one laptop. Nobody logs in anywhere.
//!
//! The remotes are bare repos in a temp folder. git's own `insteadOf` leads every address of
//! github.com there, so nothing here can reach the real one, and every proxy variable points at a
//! [`Trap`] that notes who tries.
//!
//! Two things stand in for what a test can't have. A person at a terminal approves commands with
//! `PRECI_TEST_APPROVE_CODE`, which only debug builds know. And [`Laptop::later`] sets back the
//! times that preci wrote down, because a copy of the shared checks is good for five minutes.
//!
//! Run it with `cargo test -p preci-e2e --test local -- --include-ignored`. It needs node and npm.
#![cfg(debug_assertions)]

#[path = "support/machine.rs"]
mod machine;

use std::cell::RefCell;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use machine::Machine;
use preci_testkit::install_program;
use serde_json::{Value, json};

const CENTRAL: &str = "acme/ci-checks";
const OFF_REASON: &str = "the format is still being discussed";
/// No command here takes long. One that does is waiting for an answer.
const HANG: Duration = Duration::from_secs(60);

const GOOD: &str = "exports.price = (n) => n * 2;\n";
const BAD: &str = "exports.price = (n) => {\n  debugger;\n  return n * 2;\n};\n";
const FINDING: &str = "src/app.js:2: error: debugger statement left in";

/// Fails when `src/app.js` has a `debugger` statement.
const LINT: &str = "const at = require('fs').readFileSync('src/app.js', 'utf8').split('\\n').findIndex((l) => l.includes('debugger')); if (at >= 0) { console.error('src/app.js:' + (at + 1) + ': error: debugger statement left in'); process.exit(1); }";
/// Fails when there is no changelog. Neither project has one.
const CHANGELOG: &str = "if (!require('fs').existsSync('CHANGELOG.md')) { console.error('error: CHANGELOG.md is missing'); process.exit(1); }";
/// The same check, as a later version of the central repo has it.
const CHANGELOG_2: &str = "if (!require('fs').existsSync('docs/CHANGELOG.md')) { console.error('error: docs/CHANGELOG.md is missing'); process.exit(1); }";

// ---- the parts ----------------------------------------------------------------------------------

/// Stands where a proxy would, and notes everything that wants to leave this computer.
struct Trap {
    address: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Trap {
    fn set() -> Trap {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let address = listener.local_addr().expect("its address");
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let notes = Arc::clone(&seen);
        // Ends with the test's process.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut line = String::new();
                let _ = BufReader::new(&stream).read_line(&mut line);
                notes.lock().expect("notes").push(line.trim().to_string());
                let _ = (&stream).write_all(b"HTTP/1.1 502 Trapped\r\ncontent-length: 0\r\n\r\n");
            }
        });
        Trap { address, seen }
    }

    /// Everything that came before this call.
    fn seen(&self) -> Vec<String> {
        // Connections are taken one after the other, so once this one is noted, all earlier ones are.
        let mut last = TcpStream::connect(self.address).expect("the trap");
        last.write_all(b"the test itself\r\n").expect("write");
        let mut answer = Vec::new();
        let _ = last.read_to_end(&mut answer);
        let mut seen = self.seen.lock().expect("notes").clone();
        seen.retain(|line| line != "the test itself");
        seen
    }
}

/// What a command said, and its exit code.
struct Said {
    code: Option<i32>,
    stdout: String,
    /// Both streams, with each run of whitespace as one space.
    text: String,
}

/// A computer with preci, a stub `gh` that nobody is logged in to, and no server address anywhere.
struct Laptop {
    machine: Machine,
    /// Everything preci said on this computer.
    said: RefCell<String>,
}

impl Laptop {
    fn new(forge: &Path, trap: &Trap) -> Laptop {
        let (mut machine, _) = Machine::install();
        let root = machine.root.path();
        let gh = format!("gh{}", std::env::consts::EXE_SUFFIX);
        install_program(preci_stubs::gh_path(), root.join("bin").join(gh));
        let forge = format!("file:///{}/", slashes(forge).trim_start_matches('/'));
        let config = format!(
            "[core]\n\tautocrlf = false\n[user]\n\tname = Dev\n\temail = dev@example.com\n\
             [url \"{forge}\"]\n\tinsteadOf = https://github.com/\n\
             \tinsteadOf = ssh://git@github.com/\n\tinsteadOf = git@github.com:\n"
        );
        fs::write(root.join("gitconfig"), config).expect("write gitconfig");
        let trap = format!("http://{}", trap.address);
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            machine.env.push((name, trap.clone().into()));
        }
        for name in ["NO_PROXY", "no_proxy", "GH_TOKEN", "GITHUB_TOKEN"] {
            machine.env.push((name, "".into()));
        }
        // `npm test` looks for a newer npm now and then. That is npm's own request.
        let npm = "NPM_CONFIG_UPDATE_NOTIFIER";
        machine.env.push((npm, "false".into()));
        Laptop {
            machine,
            said: RefCell::default(),
        }
    }

    /// Runs preci with nobody at the keyboard. One that waits for an answer fails the test.
    #[track_caller]
    fn preci_with(&self, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Said {
        let mut cmd = self.machine.command(&self.machine.preci);
        cmd.args(args).current_dir(dir).envs(env.iter().copied());
        let (code, stdout, stderr) = finish(cmd, &format!("preci {args:?}"));
        self.said
            .borrow_mut()
            .push_str(&format!("$ preci {}\n{stdout}{stderr}\n", args.join(" ")));
        let text = plain(&format!("{stdout}\n{stderr}"));
        Said { code, stdout, text }
    }

    #[track_caller]
    fn preci(&self, dir: &Path, args: &[&str]) -> Said {
        self.preci_with(dir, args, &[])
    }

    /// What a person at a terminal reads. Everybody else gets the agent's digest.
    #[track_caller]
    fn shows(&self, dir: &Path, code: i32, args: &[&str]) -> String {
        let said = self.preci_with(dir, args, &[("PRECI_HUMAN", "1")]);
        assert_eq!(said.code, Some(code), "preci {args:?}: {}", said.text);
        said.text
    }

    #[track_caller]
    fn says(&self, dir: &Path, code: i32, args: &[&str]) -> String {
        let said = self.preci(dir, args);
        assert_eq!(said.code, Some(code), "preci {args:?}: {}", said.text);
        said.text
    }

    /// The report of a run.
    #[track_caller]
    fn report(&self, dir: &Path) -> Value {
        let said = self.preci(dir, &["run", "--json"]);
        serde_json::from_str(&said.stdout).unwrap_or_else(|_| panic!("no report: {}", said.text))
    }

    /// A person reads the commands and agrees.
    #[track_caller]
    fn approve(&self, dir: &Path) -> String {
        let code = [("PRECI_TEST_APPROVE_CODE", "amber-fern")];
        let said = self.preci_with(dir, &["approve", "policy"], &code);
        assert_eq!(said.code, Some(0), "{}", said.text);
        said.text
    }

    /// The agent asks to push. `Some` is what blocked it, which the hook says with exit code 2.
    #[track_caller]
    fn agent_asks(&self, dir: &Path) -> Option<String> {
        let blocked = self.machine.pre_tool_use(dir, "git push origin HEAD");
        if let Some(digest) = &blocked {
            let mut said = self.said.borrow_mut();
            said.push_str(&format!("$ git push, by the agent\n{digest}\n"));
        }
        blocked
    }

    /// The agent's `git push`: the hook first, and git only if it lets the push through.
    #[track_caller]
    fn agent_push(&self, dir: &Path) -> Option<String> {
        let blocked = self.agent_asks(dir);
        if blocked.is_none() {
            self.git(dir, &["push", "-q", "origin", "HEAD"]);
        }
        blocked
    }

    /// What the agent hears about a push that may go ahead.
    #[track_caller]
    fn agent_hears(&self, dir: &Path) -> String {
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "cwd": dir.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": {"command": "git push origin HEAD"},
        });
        let file = self.machine.root.path().join("payload.json");
        fs::write(&file, payload.to_string()).expect("write the payload");
        let mut cmd = self.machine.command(&self.machine.preci);
        cmd.args(["hook", "claude", "pre-tool-use"])
            .env("CLAUDECODE", "1")
            .current_dir(dir);
        let input = fs::File::open(file).expect("open the payload").into();
        let (code, stdout, stderr) = finish_with(cmd, "the hook", input);
        assert_eq!(code, Some(0), "{stderr}");
        let answer: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|_| panic!("the agent hears nothing: {stdout}{stderr}"));
        let text = &answer["hookSpecificOutput"]["additionalContext"];
        let text = plain(text.as_str().expect("a text"));
        self.said
            .borrow_mut()
            .push_str(&format!("$ git push, by the agent\n{text}\n"));
        text
    }

    #[track_caller]
    fn git(&self, dir: &Path, args: &[&str]) -> String {
        self.machine.git_ok(dir, args)
    }

    #[track_caller]
    fn commit(&self, dir: &Path, message: &str) {
        self.git(dir, &["add", "-A"]);
        self.git(dir, &["commit", "-q", "-m", message]);
    }

    /// As if everything preci knows about central repos were `minutes` older.
    #[track_caller]
    fn later(&self, minutes: i64) {
        let shared = self.machine.root.path().join("config/preci/shared");
        let mut found = 0;
        for entry in fs::read_dir(shared).expect("copies").flatten() {
            let path = entry.path().join("state.json");
            let Ok(text) = fs::read(&path) else { continue };
            let mut state: Value = serde_json::from_slice(&text).expect("JSON");
            for at in ["/looked_at", "/copy/seen_at"] {
                let at = state.pointer_mut(at).expect("a time");
                *at = json!(at.as_i64().expect("seconds") - minutes * 60);
            }
            fs::write(path, state.to_string()).expect("save the times");
            found += 1;
        }
        assert_eq!(found, 1, "one central repo, one copy");
    }
}

/// [`finish_with`] for a command that gets no input.
#[track_caller]
fn finish(cmd: Command, what: &str) -> (Option<i32>, String, String) {
    finish_with(cmd, what, Stdio::null())
}

/// Waits for `cmd` and ends it with its children when it hangs.
#[track_caller]
fn finish_with(mut cmd: Command, what: &str, input: Stdio) -> (Option<i32>, String, String) {
    cmd.stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("start preci");
    fn reader(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
        let mut pipe = pipe.expect("a pipe");
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        })
    }
    let (stdout, stderr) = (reader(child.stdout.take()), reader(child.stderr.take()));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for preci") {
            break status;
        }
        if started.elapsed() > HANG {
            end_tree(&mut child);
            let said = format!("{}{}", stdout.join().unwrap(), stderr.join().unwrap());
            panic!("{what} didn't end. Does it ask something? It said: {said}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let read = |out: std::thread::JoinHandle<String>| out.join().expect("read the output");
    (status.code(), read(stdout), read(stderr))
}

fn end_tree(child: &mut Child) {
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &child.id().to_string()])
        .output();
    let _ = child.kill();
    let _ = child.wait();
}

fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn plain(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The product's budget rule: `ceil(chars / 4)`.
fn tokens(digest: &str) -> usize {
    digest.trim_end().chars().count().div_ceil(4)
}

fn names(report: &Value) -> Vec<&str> {
    let checks = report["checks"].as_array().expect("checks");
    checks
        .iter()
        .map(|check| check["name"].as_str().expect("a name"))
        .collect()
}

/// `  <name>: { run: [node, -e, <script>] }`
fn check(name: &str, script: &str) -> String {
    format!("  {name}: {{ run: [node, -e, {}] }}\n", json!(script))
}

fn org_yml(checks: &[(&str, &str)], rest: &str) -> String {
    let checks: String = checks.iter().map(|(n, script)| check(n, script)).collect();
    format!("name: acme\nallow: [[node]]\nmode: block\nchecks:\n{checks}{rest}")
}

fn off() -> String {
    format!("disabled:\n  - {{ check: changelog, reason: {OFF_REASON} }}\n")
}

struct World {
    trap: Trap,
    forge: tempfile::TempDir,
    laptop: Laptop,
}

impl World {
    fn remotes(&self) -> PathBuf {
        self.forge.path().join("remotes")
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.laptop.machine.root.path().join("src").join(name)
    }

    /// A repo on the forge with `files` on `main`, and the developer's clone of it.
    fn create(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let (dir, bare) = (
            self.dir(name),
            self.remotes().join(format!("acme/{name}.git")),
        );
        for dir in [&dir, &bare] {
            fs::create_dir_all(dir).expect("create folders");
        }
        let git = |dir: &Path, args: &[&str]| self.laptop.git(dir, args);
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(&dir, &["init", "-q", "-b", "main"]);
        let url = format!("https://github.com/acme/{name}.git");
        git(&dir, &["remote", "add", "origin", &url]);
        self.merge(&dir, files);
        git(&dir, &["remote", "set-head", "origin", "main"]);
        dir
    }

    /// Puts `files` on the default branch, as a merged pull request does.
    fn merge(&self, dir: &Path, files: &[(&str, &str)]) {
        if self
            .laptop
            .machine
            .git(dir, &["rev-parse", "HEAD"])
            .status
            .success()
        {
            self.laptop.git(dir, &["checkout", "-q", "main"]);
        }
        write(dir, files);
        let git = |args: &[&str]| self.laptop.git(dir, args);
        git(&["add", "-A"]);
        // It may only put back what is there already, after a case that stopped early.
        git(&["commit", "-q", "--allow-empty", "-m", "Merged"]);
        self.laptop.git(dir, &["push", "-q", "origin", "main"]);
    }

    /// A new branch from `main` with one commit.
    fn branch(&self, dir: &Path, branch: &str, files: &[(&str, &str)]) {
        self.laptop
            .git(dir, &["checkout", "-q", "-b", branch, "main"]);
        write(dir, files);
        self.laptop.commit(dir, branch);
    }

    /// The commit of the branch on the remote, or an empty string.
    fn pushed(&self, dir: &Path, branch: &str) -> String {
        let bare = format!("acme/{}.git", dir.file_name().unwrap().to_string_lossy());
        let branch = format!("refs/heads/{branch}");
        let format = "--format=%(objectname)";
        self.laptop.git(
            &self.remotes().join(bare),
            &["for-each-ref", format, &branch],
        )
    }

    #[track_caller]
    fn is_blocked(&self, dir: &Path, branch: &str, why: &str) -> String {
        let digest = self.laptop.agent_push(dir);
        let digest = digest.unwrap_or_else(|| panic!("the push went through, in spite of: {why}"));
        assert!(plain(&digest).contains(why), "no {why:?} in:\n{digest}");
        assert_eq!(self.pushed(dir, branch), "", "a blocked push reached git");
        digest
    }

    #[track_caller]
    fn goes_through(&self, dir: &Path, branch: &str) {
        assert_eq!(self.laptop.agent_push(dir), None, "the push was blocked");
        let head = self.laptop.git(dir, &["rev-parse", "HEAD"]);
        assert_eq!(self.pushed(dir, branch), head);
    }
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().expect("a folder")).expect("create folders");
        fs::write(path, text).expect("write a file");
    }
}

/// The cases that went wrong. They don't depend on each other, so one doesn't hide the next.
#[derive(Default)]
struct Wrong(Vec<&'static str>);

impl Wrong {
    fn case(&mut self, name: &'static str, case: impl FnOnce()) {
        if catch_unwind(AssertUnwindSafe(case)).is_err() {
            eprintln!("WRONG: {name}");
            self.0.push(name);
        }
    }
}

// ---- the story ----------------------------------------------------------------------------------

/// Step 1: a new developer sets up two projects with the same central repo.
fn new_developer(w: &World, web: &Path, api: &Path) {
    let laptop = &w.laptop;
    laptop.machine.add_claude();
    // Nobody is there to answer, so preci shows what it would do and the command for it.
    let plan = laptop.says(web, 0, &[]);
    assert!(plan.contains("preci add "), "{plan}");
    let table = laptop.says(web, 0, &["init"]);
    assert!(table.contains("`preci init --yes`"), "{table}");
    assert!(!web.join(".preci.yml").exists());

    laptop.says(web, 0, &["init", "--yes"]);
    let written = fs::read_to_string(web.join(".preci.yml")).expect("init wrote the file");
    let shared = format!("version: 1\nshared: {CENTRAL}\n");
    let config = written.replacen("version: 1\n", &shared, 1);
    assert_ne!(config, written, "where does the key go? {written}");
    w.merge(web, &[(".preci.yml", &config)]);
    w.merge(api, &[(".preci.yml", &api_yml(""))]);

    // Commands from another repo wait for a person, who sees where they come from.
    let asked = laptop.says(web, 2, &["run", "--agent"]);
    for part in [CENTRAL, "debugger statement left in"] {
        assert!(asked.contains(part), "no {part:?} in: {asked}");
    }
    assert!(asked.ends_with("preci approve policy"), "{asked}");
    let refused = laptop.says(web, 1, &["approve", "policy"]);
    assert!(refused.contains("a human at a terminal"), "{refused}");
    let approved = laptop.approve(web);
    assert!(approved.contains(CENTRAL), "{approved}");

    // Once for this computer, so the second project doesn't ask.
    for (dir, own) in [(web, "test"), (api, "unit")] {
        laptop.says(dir, 0, &["run"]);
        let report = laptop.report(dir);
        assert_eq!(names(&report), ["lint", own], "{report:#}");
        assert_eq!(report["compliance"], "compliant", "{report:#}");
    }
}

fn api_yml(rest: &str) -> String {
    let unit = "  unit: { run: [node, test.js], kind: test }\n";
    format!("version: 1\nshared: {CENTRAL}\nchecks:\n{unit}{rest}")
}

/// Step 2: the agent's push is held until the code is right.
fn agent_pushes(w: &World, web: &Path) {
    w.branch(web, "discount", &[("src/app.js", BAD)]);
    let digest = w.is_blocked(web, "discount", FINDING);
    assert!(
        digest.starts_with("preci ✗ 1 of 2 checks failed"),
        "{digest}"
    );
    assert!(digest.contains("lint"), "{digest}");
    assert!(tokens(&digest) <= 400, "{} tokens", tokens(&digest));
    write(web, &[("src/app.js", GOOD), ("src/discount.js", GOOD)]);
    w.laptop.commit(web, "Without the debugger");
    w.goes_through(web, "discount");
}

/// Step 3: a new shared check counts when it is merged, and then in both projects.
fn new_shared_check(w: &World, central: &Path, web: &Path, api: &Path) {
    let laptop = &w.laptop;
    let two = org_yml(&[("lint", LINT), ("changelog", CHANGELOG)], "");
    w.branch(central, "changelog", &[("org.yml", &two)]);
    laptop.git(central, &["push", "-q", "origin", "HEAD"]);
    laptop.later(6);
    for (dir, own) in [(web, "test"), (api, "unit")] {
        laptop.says(dir, 0, &["run"]);
        assert_eq!(names(&laptop.report(dir)), ["lint", own], "only a branch");
    }

    laptop.git(central, &["checkout", "-q", "main"]);
    laptop.git(
        central,
        &["merge", "-q", "--no-ff", "--no-edit", "changelog"],
    );
    laptop.git(central, &["push", "-q", "origin", "main"]);
    laptop.later(6);
    w.branch(web, "cart", &[("src/cart.js", GOOD)]);
    w.branch(api, "orders", &[("src/orders.js", GOOD)]);
    // A new command waits for a person again. The one that is known is not marked as new.
    let asked = w.is_blocked(web, "cart", "not run, a person has to approve it first");
    let new: Vec<&str> = asked.lines().filter(|l| l.contains("(new) ")).collect();
    assert_eq!(new.len(), 1, "{asked}");
    assert!(new[0].contains("CHANGELOG.md is missing"), "{asked}");
    // The shared rules require it, so it holds the push although the others pass.
    assert!(
        asked.contains("the shared rules require changelog"),
        "{asked}"
    );
    laptop.approve(web);
    for (dir, branch, own) in [(web, "cart", "test"), (api, "orders", "unit")] {
        w.is_blocked(dir, branch, "CHANGELOG.md is missing");
        assert_eq!(names(&laptop.report(dir)), ["lint", "changelog", own]);
    }
}

/// `changelog` doesn't run in `dir`, and the digest and the report say who turned it off and why.
#[track_caller]
fn stays_off(w: &World, dir: &Path, own: &str) {
    let report = w.laptop.report(dir);
    assert_eq!(names(&report), ["lint", own], "{report:#}");
    let by = format!("org.yml in {CENTRAL}");
    let off = &report["off"][0];
    assert_eq!(
        (&off["name"], &off["by"], &off["reason"]),
        (&json!("changelog"), &json!(by), &json!(OFF_REASON)),
        "{report:#}"
    );
    let digest = w.laptop.says(dir, 0, &["run", "--agent"]);
    assert!(digest.contains("2 checks passed, 1 off"), "{digest}");
    let line = format!("off: changelog ({by}: {OFF_REASON})");
    assert!(digest.contains(&line), "{digest}");
}

/// Step 4: what the central repo turns off stays off, whoever changes the check.
fn turned_off(w: &World, central: &Path, web: &Path, api: &Path, wrong: &mut Wrong) {
    let yml = org_yml(&[("lint", LINT), ("changelog", CHANGELOG)], &off());
    w.merge(central, &[("org.yml", &yml)]);
    w.laptop.later(6);
    // The pushes that it held go ahead now.
    for (dir, branch, own) in [(web, "cart", "test"), (api, "orders", "unit")] {
        w.goes_through(dir, branch);
        stays_off(w, dir, own);
    }

    wrong.case("4. a project changes a check that is off", || {
        let mine = api_yml(&check("changelog", "process.exit(3)"));
        w.merge(api, &[(".preci.yml", &mine)]);
        stays_off(w, api, "unit");
        // Not from a branch either.
        let edited = mine.replace("process.exit(3)", "process.exit(4)");
        w.branch(api, "sneak", &[(".preci.yml", &edited)]);
        let report = w.laptop.report(api);
        assert_eq!(names(&report), ["lint", "unit"], "{report:#}");
    });
    w.merge(api, &[(".preci.yml", &api_yml(""))]);

    wrong.case(
        "4. a new central version changes a check that is off",
        || {
            let yml = org_yml(&[("lint", LINT), ("changelog", CHANGELOG_2)], &off());
            w.merge(central, &[("org.yml", &yml)]);
            w.laptop.later(6);
            stays_off(w, web, "test");
            stays_off(w, api, "unit");
        },
    );

    wrong.case("4. status says what is off", || {
        for dir in [web, api] {
            let status = w.laptop.says(dir, 0, &["status"]);
            for part in ["changelog", CENTRAL, OFF_REASON] {
                assert!(status.contains(part), "no {part:?} in: {status}");
            }
        }
    });
}

/// Step 5: a project can't make a shared check easier.
fn weakened(w: &World, api: &Path, wrong: &mut Wrong) {
    let laptop = &w.laptop;
    let easy = check("lint", "process.exit(0)");
    let lint_off = "disabled:\n  - { check: lint, reason: too slow }\n";
    let cases = [
        (
            "5. a project weakens a shared check",
            "weaken",
            easy.clone(),
            "check `lint` changes `run`",
        ),
        (
            "5. a project switches a shared check off",
            "switch-off",
            lint_off.to_string(),
            "`disabled` names the check `lint`, which only org.yml can turn off",
        ),
        (
            "5. a project renames a shared check",
            "rename",
            format!("{}{lint_off}", check("style", "process.exit(0)")),
            "`disabled` names the check `lint`, which only org.yml can turn off",
        ),
    ];
    let mut digests = Vec::new();
    for (name, branch, rest, told) in cases {
        wrong.case(name, || {
            w.merge(api, &[(".preci.yml", &api_yml(&rest))]);
            w.branch(api, branch, &[("src/app.js", BAD)]);
            if branch == "rename" {
                // The project's own new command waits for a person, as any other. The shared check
                // that failed beside it decides the exit code.
                let asked = laptop.says(api, 1, &["run"]);
                assert!(asked.contains("preci approve policy"), "{asked}");
                assert!(asked.contains(FINDING), "{asked}");
                let waits = "not run, a person has to approve it first: style";
                assert!(asked.contains(waits), "{asked}");
                laptop.approve(api);
            }
            digests.push((told, w.is_blocked(api, branch, FINDING)));
            let shown = laptop.shows(api, 1, &["run"]);
            assert!(shown.contains(told), "no {told:?} in: {shown}");
        });
    }
    wrong.case("5. the agent's digest says what has no effect", || {
        assert_eq!(digests.len(), 3);
        for (told, digest) in digests {
            assert!(plain(&digest).contains(told), "no {told:?} in: {digest}");
        }
    });
    w.merge(api, &[(".preci.yml", &api_yml(""))]);

    // The same edit where nobody has reviewed it: in the push itself.
    wrong.case(
        "5. a push brings its own weaker version of a shared check",
        || {
            let files = [(".preci.yml", api_yml(&easy)), ("src/app.js", BAD.into())];
            let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
            w.branch(api, "in-the-push", &files);
            let digest = w.is_blocked(api, "in-the-push", FINDING);
            assert!(digest.contains(".preci.yml"), "{digest}");
        },
    );
}

/// Part 3 of the central checks: what a push does to CI files counts once it is merged.
fn ci_files(w: &World, api: &Path, wrong: &mut Wrong) {
    let laptop = &w.laptop;
    // `style` was approved in this repo, so it stays: with an approved command gone, a new check
    // could be that one renamed, and would hold the push.
    let style = check("style", "process.exit(0)");
    let audit = style.clone() + &check("audit", "console.error('the audit ran'); process.exit(1)");
    let not_approved = "a person has not approved these commands";

    wrong.case("part 3. a push of only CI files", || {
        // Now the checks fail on every branch, so a push that goes ahead was not checked.
        w.merge(api, &[("src/app.js", BAD)]);
        let workflow = ".github/workflows/ci.yml";
        let yml = api_yml(&audit);
        let files = [(".preci.yml", yml.as_str()), (workflow, "on: push\n")];
        w.branch(api, "add-audit", &files);
        let told = laptop.agent_hears(api);
        for part in [
            "changes only CI files",
            ".preci.yml",
            workflow,
            "the checks did not run",
            "counts once its pull request is merged to `main`",
        ] {
            assert!(told.contains(part), "no {part:?} in: {told}");
        }
        w.goes_through(api, "add-audit");
        w.branch(api, "with-code", &[("src/more.js", GOOD)]);
        w.is_blocked(api, "with-code", FINDING);
        w.merge(api, &[("src/app.js", GOOD)]);

        // It is on the remote, and counts for nobody yet.
        w.branch(api, "before", &[("src/before.js", GOOD)]);
        w.goes_through(api, "before");
        assert_eq!(names(&laptop.report(api)), ["lint", "unit"]);

        laptop.git(api, &["checkout", "-q", "main"]);
        laptop.git(api, &["merge", "-q", "--no-ff", "--no-edit", "add-audit"]);
        laptop.git(api, &["push", "-q", "origin", "main"]);
        w.branch(api, "after", &[("src/after.js", GOOD)]);
        // A new check of the project's own doesn't hold a push whose other checks pass. It is
        // never taken for one that passed (DECISIONS.md).
        // Signoff speaks of being logged in to `gh`. Step 7 looks for a preci server to log in
        // to, so what these commands say is not part of its transcript.
        let aside = |args: &[&str]| {
            let heard = laptop.said.borrow().len();
            let said = laptop.preci(api, args);
            laptop.said.borrow_mut().truncate(heard);
            said
        };
        assert_eq!(aside(&["add", "signoff"]).code, Some(0));
        let told = laptop.agent_hears(api);
        let waits = "not run, a person has to approve it first: audit";
        for part in [waits, "preci approve policy"] {
            assert!(told.contains(part), "no {part:?} in: {told}");
        }
        w.goes_through(api, "after");
        let message = laptop.git(api, &["log", "-1", "--format=%B"]);
        assert!(!message.contains("Preci-Verified"), "{message}");
        for args in [&["signoff", "--post"][..], &["verify"]] {
            let said = aside(args);
            assert_ne!(said.code, Some(0), "preci {args:?}: {}", said.text);
            assert!(
                said.text.contains("approv"),
                "preci {args:?}: {}",
                said.text
            );
        }
        assert_eq!(aside(&["remove", "signoff"]).code, Some(0));
        laptop.says(api, 2, &["run"]);
        let report = laptop.report(api);
        assert_eq!(names(&report), ["lint", "unit", "style", "audit"]);
        let status = &report["checks"][3]["status"];
        assert_eq!(*status, json!({"skipped": "not_approved"}), "{report:#}");

        laptop.approve(api);
        w.branch(api, "approved", &[("src/approved.js", GOOD)]);
        w.is_blocked(api, "approved", "the audit ran");
        assert_eq!(
            names(&laptop.report(api)),
            ["lint", "unit", "style", "audit"]
        );

        // A check that was approved and then changed is not new: it holds the push until a
        // person approves the change. Here the changed one is the broken one.
        let changed = style.clone() + &check("audit", "process.exit(3)");
        w.merge(api, &[(".preci.yml", &api_yml(&changed))]);
        w.branch(api, "changed", &[("src/changed.js", GOOD)]);
        let held = "The push is held until a person approves what waits for `audit`";
        w.is_blocked(api, "changed", held);
        laptop.says(api, 2, &["run"]);
    });
    wrong.case("part 3. nothing at all may run", || {
        let alone = check("alone", "console.log('alone')");
        let yml = format!("version: 1\nchecks:\n{alone}");
        w.merge(api, &[(".preci.yml", &yml)]);
        w.branch(api, "nothing", &[("src/nothing.js", GOOD)]);
        w.is_blocked(api, "nothing", not_approved);
        laptop.says(api, 2, &["run"]);
    });
    let clean = api_yml("");
    w.merge(api, &[(".preci.yml", &clean), ("src/app.js", GOOD)]);

    wrong.case("part 3. a push of checks and code together", || {
        // Its own checks would hold it, and its own `lint` would let everything through.
        let mine = check("only-here", "process.exit(3)") + &check("lint", "process.exit(0)");
        let yml = api_yml(&mine);
        let files = [(".preci.yml", yml.as_str()), ("src/both.js", GOOD)];
        w.branch(api, "both", &files);
        // The merged checks pass. The guard holds an edit of the checks that comes with code, and
        // the agent hears how to send the two apart.
        let digest = w.is_blocked(api, "both", ".preci.yml is a protected file and was edited");
        let digest = plain(&digest);
        for part in [
            "2 checks passed",
            "also changes CI files (.preci.yml)",
            "the approved ones from `main`, without that change",
            "`preci propose`",
        ] {
            assert!(digest.contains(part), "no {part:?} in: {digest}");
        }
        assert!(!digest.contains("only-here"), "{digest}");

        write(api, &[("src/app.js", BAD)]);
        laptop.commit(api, "With a debugger");
        let digest = w.is_blocked(api, "both", FINDING);
        assert!(!digest.contains("only-here"), "{digest}");

        write(api, &[("src/app.js", GOOD), (".preci.yml", &api_yml(""))]);
        laptop.commit(api, "Only the code");
        w.goes_through(api, "both");
    });
}

/// Step 6: without a network.
fn offline(w: &World, web: &Path, wrong: &mut Wrong) {
    // A colleague's computer has the project, and has never seen the central repo.
    let colleague = Laptop::new(&w.remotes(), &w.trap);
    let theirs = colleague.machine.root.path().join("api");
    let url = "https://github.com/acme/api.git";
    let to = theirs.to_string_lossy().into_owned();
    colleague.git(colleague.machine.root.path(), &["clone", "-q", url, &to]);

    let gone = w.forge.path().join("unplugged");
    fs::rename(w.remotes(), &gone).expect("pull the plug");
    w.laptop.later(3 * 60);
    wrong.case("6. offline, the last merged state is used", || {
        let shown = w.laptop.shows(web, 0, &["run"]);
        for part in ["3 hours ago", CENTRAL] {
            assert!(shown.contains(part), "no {part:?} in: {shown}");
        }
        let report = w.laptop.report(web);
        assert_eq!(names(&report), ["lint", "test"], "{report:#}");
        assert_eq!(report["compliance"], "stale", "{report:#}");
        w.branch(web, "on-a-train", &[("src/app.js", BAD)]);
        let digest = w.laptop.agent_asks(web).expect("lint still holds the push");
        assert!(digest.contains(FINDING), "{digest}");
    });
    wrong.case("6. offline, the agent's digest shows the age", || {
        w.laptop.git(web, &["checkout", "-q", "main"]);
        let digest = w.laptop.says(web, 0, &["run", "--agent"]);
        assert!(digest.contains("3 hours ago"), "{digest}");
    });
    let missing = format!("the shared checks of {CENTRAL} did not run");
    wrong.case(
        "6. never fetched, the agent's digest names the next command",
        || {
            let digest = colleague.says(&theirs, 0, &["run", "--agent"]);
            assert!(digest.contains(&missing), "{digest}");
            assert!(digest.contains("run `preci doctor`"), "{digest}");
        },
    );
    wrong.case("6. offline and never fetched", || {
        let shown = colleague.shows(&theirs, 0, &["run"]);
        assert!(shown.contains(&missing), "{shown}");
        assert!(shown.contains("run `preci doctor`"), "{shown}");
        let report = colleague.report(&theirs);
        assert_eq!(names(&report), ["unit"], "{report:#}");
        assert_eq!(report["compliance"], "unknown", "{report:#}");
        let doctor = colleague.says(&theirs, 1, &["doctor"]);
        assert!(
            doctor.contains("has no copy of the shared checks"),
            "{doctor}"
        );
    });
    fs::rename(gone, w.remotes()).expect("plug it in again");
    w.laptop
        .said
        .borrow_mut()
        .push_str(&colleague.said.borrow());
}

/// Step 7: nothing talked to a server, and nobody was asked to log in.
fn no_server(w: &World, web: &Path) {
    assert_eq!(w.trap.seen(), Vec::<String>::new(), "requests left here");
    let said = w.laptop.said.borrow().to_lowercase();
    assert!(said.contains("$ preci run"), "nothing was written down");
    for word in ["preci login", "log in", "logged in", "org server"] {
        let line = said.lines().find(|line| line.contains(word));
        assert_eq!(line, None, "{word:?}");
    }
    let status = w.laptop.preci(web, &["status", "--json"]);
    let status: Value = serde_json::from_str(&status.stdout).expect("JSON");
    assert_eq!(status["org"], Value::Null, "{status:#}");

    // The trap does see what preci and git send. Without this, its silence would prove nothing.
    let login = ["login", "https://preci.invalid"];
    assert_ne!(w.laptop.preci(web, &login).code, Some(0));
    let seen = w.trap.seen();
    assert!(
        seen.iter().any(|line| line.contains("preci.invalid")),
        "preci's own requests go past the trap: {seen:?}"
    );
    let mut git = w.laptop.machine.command("git");
    git.args(["ls-remote", "https://git.invalid/acme/app.git"]);
    finish(git, "git ls-remote");
    let seen = w.trap.seen();
    assert!(
        seen.iter().any(|line| line.contains("git.invalid")),
        "git's requests go past the trap: {seen:?}"
    );
}

#[test]
#[ignore = "slow, needs node: cargo test -p preci-e2e --test local -- --include-ignored"]
fn local_exit() {
    let started = Instant::now();
    let forge = tempfile::tempdir().expect("temp dir");
    let remotes = forge.path().join("remotes");
    fs::create_dir_all(&remotes).expect("create the forge");
    let trap = Trap::set();
    let laptop = Laptop::new(&remotes, &trap);
    let w = World {
        trap,
        forge,
        laptop,
    };
    let mut last = started;
    let mut done = |step: &str| {
        eprintln!("{:>7.1}s  {step}", last.elapsed().as_secs_f64());
        last = Instant::now();
    };

    let project = [
        (
            "package.json",
            "{\n  \"scripts\": { \"test\": \"node test.js\" }\n}\n",
        ),
        ("src/app.js", GOOD),
        (
            "test.js",
            "if (require('./src/app.js').price(2) !== 4) process.exit(1);\n",
        ),
    ];
    let central = w.create("ci-checks", &[("org.yml", &org_yml(&[("lint", LINT)], ""))]);
    let (web, api) = (w.create("web", &project), w.create("api", &project));
    done("set up");

    let mut wrong = Wrong::default();
    new_developer(&w, &web, &api);
    done("1. a new developer");
    agent_pushes(&w, &web);
    done("2. an agent pushes");
    new_shared_check(&w, &central, &web, &api);
    done("3. a new shared check");
    turned_off(&w, &central, &web, &api, &mut wrong);
    done("4. a check is off");
    weakened(&w, &api, &mut wrong);
    done("5. a project can't weaken a shared check");
    ci_files(&w, &api, &mut wrong);
    done("part 3. CI files in a push");
    offline(&w, &web, &mut wrong);
    done("6. offline");
    wrong.case("7. no server and no login", || no_server(&w, &web));
    done("7. no server");
    eprintln!("{:>7.1}s  in all", started.elapsed().as_secs_f64());
    assert_eq!(wrong.0, Vec::<&str>::new(), "these cases went wrong");
}
