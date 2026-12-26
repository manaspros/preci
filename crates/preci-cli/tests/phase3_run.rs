//! Evals, build hosts, conditions and quarantine in `preci run`, `preci verify` and the push hook.
//!
//! The org server is the real one, the model provider and the eval tool are stand-ins, and the
//! remote is a bare repo on this computer behind a github.com address (`insteadOf`).
//! Debug builds only: approving, polling and stopping a host are test hooks.
#![cfg(debug_assertions)]

#[path = "../../preci-client/tests/support/mod.rs"]
mod support;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use preci_attest::dsse::Envelope;
use preci_attest::keys::SecretKey;
use preci_attest::statement::{Outcome, RunPredicate, RunResult};
use preci_client::host::unchecked;
use preci_core::report::EvalVerdict;
use preci_server::settings::Urls;
use preci_server::store::{Val, open_sqlite};
use preci_server::testutil::{device_session, host_session};
use preci_server::{App, router, vals};
use preci_stubs::{StubLlm, eval_tool_path};
use preci_testkit::{fake_tool_path, preci_command, sandboxed};
use serde_json::{Value, json};
use support::bundle_for;
use tempfile::TempDir;
use time::OffsetDateTime;

const REPO: &str = "github.com/acme/web";
const GITHUB: &str = "https://github.com/acme/web.git";
const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];
const GOOD: &str = "Think step by step.\n";
const BAD: &str = "Answer at once.\n";
const PLENTY: &str = "budget: { tokens: 1000000 }";
/// Only stops a hung test; nothing is measured against it.
const HANG: Duration = Duration::from_secs(120);

/// Stands in for pytest: `python -m pytest` finds it in the repo's root. `tests.txt` has one test
/// on each line, with its result. Like the real one, `--deselect` takes every id that starts so.
const PYTEST: &str = r#"
import os, sys
args = sys.argv[1:]
value = lambda flag: [a.split("=", 1)[1] for a in args if a.startswith(flag + "=")]
wanted = [a for a in args if "::" in a and not a.startswith("-")]
left_out = tuple(value("--deselect"))
cases, failed = [], False
for line in open("tests.txt").read().split("\n"):
    if not line.strip():
        continue
    test, result = line.rsplit(" ", 1)
    if (left_out and test.startswith(left_out)) or (wanted and test not in wanted):
        continue
    alone = wanted and os.path.exists("flaky-then-crash")
    bad = "" if result == "ok" or alone else '<failure message="assert 1 == 2">test_it.py:7: AssertionError</failure>'
    if result == "TWICE":
        bad += '<error message="teardown failed">test_it.py:9: OSError</error>'
    failed = failed or bool(bad)
    cases.append('<testcase classname="test_it" name="%s">%s</testcase>' % (test.split("::")[1], bad))
if os.path.exists("flaky-then-crash"):
    # In an ignored folder: a changed file would end the run.
    os.makedirs("__pycache__", exist_ok=True)
    ran = "__pycache__/ran"
    if not wanted and not left_out:
        if os.path.exists(ran):
            sys.exit(3)
        open(ran, "w").close()
if os.path.exists("crash"):
    print("Segmentation fault")
    sys.exit(3)
if not os.path.exists("no-report"):
    for path in value("--junitxml"):
        os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
        open(path, "w").write("<testsuites><testsuite>%s</testsuite></testsuites>" % "".join(cases))
if os.path.exists("low-coverage"):
    print("FAIL Required test coverage of 90% not reached")
    failed = True
sys.exit(1 if failed else 0)
"#;

/// An eval tool that goes on when the provider refuses, and scores such a case with 0. It uses the
/// key in `key.txt`, and asks a second time if there is a file `retry`.
const QUIET_EVAL: &str = r#"
import json, os, sys, urllib.request
base = os.environ["ANTHROPIC_BASE_URL"]
prompt, key = open("prompt.txt").read().strip(), open("key.txt").read().strip()
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
def ask(text):
    body = {"model": "stub-model", "max_tokens": 50, "messages": [{"role": "user", "content": text}]}
    call = urllib.request.Request(base + "/v1/messages", json.dumps(body).encode(),
        {"x-api-key": key, "content-type": "application/json", "anthropic-version": "2023-06-01"})
    for attempt in range(2 if os.path.exists("retry") else 1):
        try:
            return json.load(opener.open(call))["content"][0]["text"].strip()
        except OSError:
            pass
    return ""
rows = [{"id": "case %d" % i, "input": "case %d" % i, "score": int(ask("%s\ncase %d" % (prompt, i)) == "right")} for i in range(20)]
json.dump(rows, open(os.environ["PRECI_EVAL_OUT"], "w"))
"#;

const FAILING_JUNIT: &str = r#"<testsuites><testsuite name="gpu">
<testcase classname="" name="gpu › adds" file="src/gpu.test.ts" line="12"><failure message="expected 2, received 3">src/gpu.test.ts:12:5</failure></testcase>
</testsuite></testsuites>"#;

fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn quoted(path: &Path) -> String {
    serde_json::to_string(&slashes(path)).unwrap()
}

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
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `  <name>: { run: [fake-tool, <args>]<extra> }`
fn check(name: &str, args: &str, extra: &str) -> String {
    let tool = quoted(&fake_tool_path());
    format!("  {name}: {{ run: [{tool}, {args}]{extra} }}\n")
}

fn exits(name: &str, code: i32, extra: &str) -> String {
    check(name, &format!("--exit, \"{code}\""), extra)
}

/// An eval of 20 cases named `answers`.
fn eval(settings: &str) -> String {
    eval_of(20, settings)
}

fn eval_of(cases: u32, settings: &str) -> String {
    let tool = quoted(&eval_tool_path());
    format!(
        "  answers: {{ kind: eval, run: [{tool}, --prompt, prompt.txt, --cases, \"{cases}\"], eval: {{ tool: cases, {settings} }} }}\n"
    )
}

fn python() -> &'static str {
    let works = |name: &&'static str| {
        let out = sandboxed(name).arg("--version").output();
        out.is_ok_and(|o| o.status.success())
    };
    ["python3", "python"]
        .into_iter()
        .find(works)
        .expect("python")
}

/// `test`, which runs the stand-in for pytest.
fn pytest() -> String {
    format!(
        "  test: {{ run: [{}, -m, pytest], rerun_failed: 0 }}\n",
        python()
    )
}

fn day(from_today: i64) -> String {
    let date = (OffsetDateTime::now_utc() + time::Duration::days(from_today)).date();
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

fn quarantine(test: &str, until: &str) -> String {
    format!(
        "quarantine: [{{ repo: web, check: test, test: \"{test}\", until: {until}, reason: flaky }}]\n"
    )
}

// ---- the server -------------------------------------------------------------

struct Server {
    url: String,
    port: u16,
    app: App,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    _data: TempDir,
}

impl Server {
    fn start() -> Server {
        let data = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");
        let store = open_sqlite(&data.path().join("preci.db")).unwrap();
        let clock = Arc::new(preci_server::clock::SystemClock);
        let app = App::new(store, clock, Urls::new(&url).unwrap()).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let served = app.clone();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                tokio::select! {
                    done = axum::serve(listener, router(served)) => done.unwrap(),
                    _ = stopped => {}
                }
            });
        });
        Server {
            url,
            port,
            app,
            stop: Some(stop),
            thread: Some(thread),
            _data: data,
        }
    }

    fn sql(&self, sql: &str, args: &[Val]) -> Vec<String> {
        let rows = self.app.store.query(sql, args).unwrap();
        rows.iter()
            .map(|r| r.text("it").unwrap().to_string())
            .collect()
    }

    fn publish(&self, files: &[(&str, &str)], signer: &SecretKey) {
        let now = self.app.clock.now();
        self.app
            .store
            .exec(
                "INSERT INTO bundle_keys (public_key, created_at) VALUES ($1, $2) ON CONFLICT DO NOTHING",
                &vals![signer.public().to_string(), now],
            )
            .unwrap();
        let envelope = bundle_for(&self.url, 1, files, signer);
        let mut answer = ureq::put(format!("{}/api/v1/bundles", self.url))
            .config()
            .http_status_as_error(false)
            .build()
            .header("content-type", "application/json")
            .send(serde_json::to_string(&envelope).unwrap())
            .unwrap();
        let said = answer.body_mut().read_to_string().unwrap();
        assert_eq!(answer.status().as_u16(), 204, "{said}");
    }

    /// The one signed result that was submitted.
    #[track_caller]
    fn submitted(&self) -> (Envelope, RunPredicate) {
        let sent = self.sql("SELECT envelope AS it FROM attestations ORDER BY id", &[]);
        assert_eq!(sent.len(), 1);
        let envelope: Envelope = serde_json::from_str(&sent[0]).unwrap();
        let (_, run) = unchecked(&envelope).unwrap();
        (envelope, run)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A login as `preci login` leaves it in the config folder `config`. Returns the device's id.
fn log_in(server: &Server, config: &Path, key: &SecretKey) -> String {
    let ids = server.sql(
        "SELECT id AS it FROM devices WHERE public_key = $1",
        &vals![key.public().to_string()],
    );
    let id = ids[0].clone();
    let dir = config.join("preci/devices");
    std::fs::create_dir_all(&dir).unwrap();
    let stem = format!("127.0.0.1_{}", server.port);
    key.save(&dir.join(format!("{stem}.key"))).unwrap();
    let file = json!({
        "server": server.url, "device_id": id,
        "expires_at": server.app.clock.now() + 86_400,
    });
    std::fs::write(dir.join(format!("{stem}.json")), file.to_string()).unwrap();
    id
}

/// Killed when the test ends.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ---- the repo ---------------------------------------------------------------

/// A clone on branch `feature`, one commit ahead of `main`, with a login and a model provider.
struct World {
    dir: TempDir,
    remote: TempDir,
    config: TempDir,
    signs: TempDir,
    llm: StubLlm,
    server: Option<Server>,
}

impl World {
    /// Without an org. `checks` are those of `.preci.yml` on both branches.
    fn alone(checks: &str) -> World {
        World::make(
            None,
            &format!("version: 1\nmode: block\nguard: warn\nchecks:\n{checks}"),
        )
    }

    /// `policy` are checks of the org policy, `checks` more of them in `.preci.yml`.
    fn org(policy: &str, quarantine: Option<&str>, checks: &str) -> World {
        World::org_with("", policy, quarantine, checks)
    }

    /// `more` goes into `org.yml`.
    fn org_with(more: &str, policy: &str, quarantine: Option<&str>, checks: &str) -> World {
        let server = Server::start();
        let signer = SecretKey::generate();
        let some = |name: &str, checks: &str| match checks {
            "" => String::new(),
            _ => format!("{name}:\n{checks}"),
        };
        let org = format!(
            "name: acme\nallow: [[{}], [{}], [{}]]\nstage: enforce\nmode: block\nguard: warn\n{more}{}",
            quoted(&fake_tool_path()),
            quoted(&eval_tool_path()),
            python(),
            some("checks", policy)
        );
        let mut files = vec![("org.yml", org.as_str())];
        files.extend(quarantine.map(|q| ("quarantine.yml", q)));
        server.publish(&files, &signer);
        let yml = format!(
            "org: {{ server: \"{}\", bundle_keys: [\"{}\"] }}\n{}",
            server.url,
            signer.public(),
            some("checks", checks)
        );
        let w = World::make(Some(server), &yml);
        log_in(
            w.server(),
            w.config.path(),
            &device_session(&w.server().app).0,
        );
        let out = w
            .preci(&["approve", "policy"])
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
        w
    }

    fn make(server: Option<Server>, preci_yml: &str) -> World {
        let dir = || tempfile::tempdir().unwrap();
        let w = World {
            dir: dir(),
            remote: dir(),
            config: dir(),
            signs: dir(),
            llm: StubLlm::start(),
            server,
        };
        let (p, bare) = (w.path(), w.remote.path());
        git(bare, &["init", "-q", "--bare", "-b", "main"]);
        git(p, &["init", "-q", "-b", "main"]);
        git(p, &["config", "core.autocrlf", "false"]);
        git(p, &["remote", "add", "origin", GITHUB]);
        let instead = format!("url.{}.insteadOf", slashes(bare));
        git(p, &["config", &instead, GITHUB]);
        w.write(".gitignore", "__pycache__/\n");
        w.write("prompt.txt", GOOD);
        w.write("pytest.py", PYTEST);
        w.write("tests.txt", "test_it.py::test_a ok\n");
        w.write(".preci.yml", preci_yml);
        w.commit();
        git(p, &["push", "-q", "origin", "main"]);
        git(p, &["checkout", "-q", "-b", "feature"]);
        w.change("feature.txt", "one\n");
        w
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn server(&self) -> &Server {
        self.server.as_ref().unwrap()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path().join(name), text).unwrap();
    }

    fn commit(&self) {
        git(self.path(), &["add", "-A"]);
        git(self.path(), &["commit", "-q", "-m", "x"]);
    }

    /// Write a file and commit it.
    fn change(&self, name: &str, text: &str) {
        self.write(name, text);
        self.commit();
    }

    fn push(&self) {
        git(self.path(), &["push", "-q", "--force", "origin", "feature"]);
    }

    fn preci(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        cmd.current_dir(self.path())
            .args(args)
            .stdin(Stdio::null())
            .env("PRECI_CONFIG_DIR", self.config.path())
            .env("PRECI_TEST_POLL_MS", "50")
            .env("ANTHROPIC_BASE_URL", self.llm.url())
            .env_remove("PRECI_TEST_APPROVE_CODE");
        for name in AGENT_ENV {
            cmd.env_remove(name);
        }
        cmd
    }

    /// The agent's digest, or whatever else `preci <args>` prints. It must end with `code`.
    #[track_caller]
    fn says(&self, code: i32, args: &[&str]) -> String {
        let out = self.preci(args).output().unwrap();
        let said = text(&out);
        assert_eq!(out.status.code(), Some(code), "{said}");
        said
    }

    #[track_caller]
    fn digest(&self, code: i32) -> String {
        self.says(code, &["run", "--agent"])
    }

    /// What a person sees, with the notes.
    #[track_caller]
    fn human(&self, code: i32) -> String {
        let out = self
            .preci(&["run"])
            .env("PRECI_HUMAN", "1")
            .output()
            .unwrap();
        let said = text(&out);
        assert_eq!(out.status.code(), Some(code), "{said}");
        said
    }

    /// The Claude Code hook before `command`.
    fn hook(&self, command: &str, set: impl FnOnce(&mut Command)) -> (Option<i32>, String) {
        let payload = json!({
            "tool_name": "Bash", "tool_input": {"command": command}, "cwd": self.path(),
        });
        let mut cmd = self.preci(&["hook", "claude", "pre-tool-use"]);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        set(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(payload.to_string().as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        (out.status.code(), text(&out))
    }

    /// The report of the last run.
    fn report(&self) -> Value {
        let runs = std::fs::read_dir(self.path().join(".git/preci/runs")).unwrap();
        let newest = runs
            .map(|e| e.unwrap().path().join("report.json"))
            .filter(|p| p.is_file())
            .max_by_key(|p| p.metadata().unwrap().modified().unwrap())
            .unwrap();
        serde_json::from_str(&std::fs::read_to_string(newest).unwrap()).unwrap()
    }

    fn result(&self, name: &str) -> Value {
        let report = self.report();
        let checks = report["checks"].as_array().unwrap();
        checks.iter().find(|c| c["name"] == name).unwrap().clone()
    }

    /// Verify the pushed commit, and return what was signed.
    #[track_caller]
    fn verified(&self, code: i32) -> (Envelope, RunPredicate) {
        self.push();
        self.says(code, &["verify"]);
        self.server().submitted()
    }

    fn sign(&self, name: &str) -> PathBuf {
        self.signs.path().join(name)
    }

    /// A build host for this repo. It works until the test ends.
    fn start_host(&self) -> (TempDir, Process) {
        let home = tempfile::tempdir().unwrap();
        let server = self.server();
        let id = log_in(server, home.path(), &host_session(&server.app).0);
        let repos = serde_json::to_string(&[REPO]).unwrap();
        server
            .app
            .store
            .exec(
                "INSERT INTO hosts (device_id, repos, labels, added_by, created_at) \
                 SELECT id, $2, '[]', user_id, $3 FROM devices WHERE id = $1",
                &vals![&id, repos, server.app.clock.now()],
            )
            .unwrap();
        let host = |args: &[&str]| {
            let mut cmd = self.preci(&["host"]);
            cmd.args(args)
                .current_dir(home.path())
                .env("PRECI_CONFIG_DIR", home.path());
            cmd
        };
        let out = host(&["trust", &server.url])
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
        let remote = format!("acme/web={}", slashes(self.remote.path()));
        let log = std::fs::File::create(self.sign("host.log")).unwrap();
        let child = host(&["run", &server.url, "--remote", &remote])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let process = Process(child);
        let started = Instant::now();
        while server
            .sql(
                "SELECT device_id AS it FROM hosts WHERE last_seen_at IS NOT NULL",
                &[],
            )
            .is_empty()
        {
            let log = std::fs::read_to_string(self.sign("host.log")).unwrap();
            assert!(started.elapsed() < HANG, "the host never came up: {log}");
            std::thread::sleep(Duration::from_millis(25));
        }
        (home, process)
    }
}

// ---- evals ------------------------------------------------------------------

#[test]
fn regressed_eval_exits_1_and_blocks_a_push() {
    let w = World::alone(&(exits("test", 0, "") + &eval(PLENTY)));
    w.change("prompt.txt", BAD);
    let said = w.digest(1);
    assert!(
        said.contains(
            "REGRESSED  score 100% → 60% (−40 points, 95% sure of −64 to −16), 20 cases × 3"
        ),
        "{said}"
    );
    assert!(said.contains("worst: "), "{said}");
    let (code, said) = w.hook("git push", |_| {});
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("REGRESSED"), "{said}");
}

#[test]
fn an_eval_that_passed_is_cached_like_any_check() {
    let w = World::alone(&eval(PLENTY));
    w.digest(0);
    let calls = w.llm.calls().len();
    assert_eq!(calls, 120);
    w.digest(0);
    assert_eq!(w.llm.calls().len(), calls, "it was paid for twice");
    assert_eq!(w.result("answers")["status"], "cached");
    // Other files, so another result.
    w.change("prompt.txt", BAD);
    w.digest(1);
    // One that failed is measured again, but the base isn't.
    let calls = w.llm.calls().len();
    w.digest(1);
    assert_eq!(w.llm.calls().len(), calls + 60);
}

#[test]
fn spent_budget_is_partial_and_exits_1() {
    let w = World::alone(&eval("budget: { tokens: 5000 }"));
    let said = w.digest(1);
    assert!(said.contains("PARTIAL"), "{said}");
    assert!(said.contains("5000 tokens"), "{said}");
    assert!(said.contains("proves nothing"), "{said}");
    assert!(!said.contains("passed"), "{said}");
}

#[test]
fn inconclusive_warns_by_default_and_fails_when_asked() {
    let w = World::alone(&eval_of(3, PLENTY));
    let said = w.digest(0);
    assert!(said.contains("CAN'T TELL"), "{said}");
    // It has to be said every time, so no cached pass may hide it.
    let said = w.digest(0);
    assert!(said.contains("CAN'T TELL"), "{said}");
    let w = World::alone(&eval_of(3, &format!("{PLENTY}, on_inconclusive: fail")));
    let said = w.digest(1);
    assert!(said.contains("✗ CAN'T TELL"), "{said}");
}

#[test]
fn failing_unit_test_spends_nothing() {
    let w = World::alone(&(eval(PLENTY) + &exits("test", 1, "")));
    w.digest(1);
    assert!(w.llm.calls().is_empty());
    let eval = w.result("answers");
    assert_eq!(eval["status"]["skipped"], "dependency_failed", "{eval}");
}

/// A check that is new has nothing to be compared with. One that the base has must never get away
/// with that, whatever happens to its base.
#[test]
fn only_a_new_eval_goes_without_a_base() {
    let w = World::alone(&exits("test", 0, ""));
    let yml = std::fs::read_to_string(w.path().join(".preci.yml")).unwrap();
    w.change(".preci.yml", &(yml + &eval(PLENTY)));
    let said = w.digest(0);
    assert!(said.contains("nothing to compare with"), "{said}");
    assert_eq!(w.llm.calls().len(), 60);

    // Of an org: `.preci.yml` on the base doesn't name it, but the policy does.
    let w = World::org(&eval(PLENTY), None, "");
    w.change("prompt.txt", BAD);
    let said = w.digest(1);
    assert!(said.contains("REGRESSED"), "{said}");
}

#[test]
fn removed_eval_cases_raise_a_guard_flag() {
    let w = World::alone(&eval(PLENTY));
    let yml = std::fs::read_to_string(w.path().join(".preci.yml")).unwrap();
    // The base is measured with the change's command, so the cases have to come from a file.
    let tool = serde_json::to_string(&slashes(&eval_tool_path())).unwrap();
    let script = |cases: u32| {
        format!(
            "import subprocess, sys\nsys.exit(subprocess.call([{tool}, '--prompt', 'prompt.txt', '--cases', '{cases}'] + sys.argv[1:]))\n"
        )
    };
    let run = format!("[{}, cases.py]", python());
    let start = yml.find("run: ").unwrap() + 5;
    let end = start + yml[start..].find(']').unwrap() + 1;
    let yml = format!("{}{run}{}", &yml[..start], &yml[end..]);
    git(w.path(), &["checkout", "-q", "main"]);
    w.write("cases.py", &script(20));
    w.change(".preci.yml", &yml);
    git(w.path(), &["push", "-q", "origin", "main"]);
    git(w.path(), &["checkout", "-q", "-B", "feature"]);
    w.change("cases.py", &script(12));

    let said = w.digest(0);
    assert!(said.contains("eval cases 20 → 12"), "{said}");
    let flags = w.report()["guard"].clone();
    let rules: Vec<&Value> = flags
        .as_array()
        .unwrap()
        .iter()
        .map(|f| &f["rule"])
        .collect();
    assert!(rules.contains(&&json!("test_count_drop")), "{flags}");
    // Again, although the eval itself passed.
    assert!(w.digest(0).contains("eval cases 20 → 12"));
}

/// `answers`, measured by [`QUIET_EVAL`]. `main` has a key that works only if `works`.
fn quiet(works: bool) -> World {
    let run = format!("[{}, quiet.py]", python());
    let w = World::alone(&format!(
        "  answers: {{ kind: eval, run: {run}, eval: {{ tool: cases, {PLENTY} }} }}\n"
    ));
    w.llm.require_key("good-key");
    git(w.path(), &["checkout", "-q", "main"]);
    w.write("quiet.py", QUIET_EVAL);
    w.change("key.txt", if works { "good-key" } else { "old-key" });
    git(w.path(), &["push", "-q", "origin", "main"]);
    git(w.path(), &["checkout", "-q", "-B", "feature"]);
    w.change("key.txt", "good-key\n");
    w
}

/// Every case of the base scores 0 there, only because the provider refused. A worse prompt must
/// not look like an improvement over that.
#[test]
fn a_base_without_real_answers_does_not_make_the_change_look_better() {
    let w = quiet(false);
    w.change("prompt.txt", BAD);
    let said = w.digest(1);
    assert!(said.contains("PARTIAL"), "{said}");
    assert!(said.contains("the base"), "{said}");
    assert!(said.contains("got an error instead of an answer"), "{said}");
}

#[test]
fn an_error_that_a_retry_repaired_does_not_count() {
    let w = quiet(true);
    w.change("retry", "");
    w.llm.fail_next(500);
    w.digest(0);
    let answers = w.result("answers");
    assert_eq!(answers["eval"]["verdict"], "passed", "{answers}");
    assert_eq!(answers["eval"]["head_bp"], 10_000, "{answers}");
}

// ---- the org's model proxy --------------------------------------------------

const ORG_KEY: &str = "sk-org-0123456789abcdef";

/// The provider takes only the org's key, and this computer has none and no address either.
fn proxied() -> World {
    let w = World::org_with("model_proxy: { required: true }\n", &eval(PLENTY), None, "");
    w.llm.require_key(ORG_KEY);
    let server = w.server();
    // As `preci-server admin model-key` saves it.
    let provider = preci_llm::Provider::Anthropic;
    preci_server::llm_proxy::save_provider(&server.app, provider, &w.llm.url(), ORG_KEY).unwrap();
    w
}

fn without_provider(cmd: &mut Command) -> &mut Command {
    cmd.env_remove("ANTHROPIC_BASE_URL")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
}

#[test]
fn eval_uses_the_org_proxy_when_policy_says_so() {
    let w = proxied();
    w.push();
    let out = without_provider(&mut w.preci(&["verify"]))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let (_, run) = w.server().submitted();
    let eval = run.checks[0].eval.as_ref().unwrap();
    assert_eq!(eval.verdict, EvalVerdict::Passed);
    // One run for each trial of each side, and the server counted the same tokens.
    assert_eq!(eval.proxy_runs.len(), 6);
    let runs = w
        .server()
        .sql("SELECT id AS it FROM llm_runs ORDER BY id", &[]);
    let mut named = eval.proxy_runs.clone();
    named.sort();
    assert_eq!(named, runs);
    assert_eq!(w.llm.calls().len(), 120);
    assert_eq!(eval.tokens, 12_000);
}

#[test]
fn provider_key_is_not_needed_then() {
    let w = proxied();
    let out = without_provider(&mut w.preci(&["run", "--agent"]))
        .output()
        .unwrap();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    // Nor does the org's own key get to this computer.
    assert!(!said.contains(ORG_KEY));
    let log = w.result("answers")["log_path"]
        .as_str()
        .unwrap()
        .to_string();
    let log = std::fs::read_to_string(log).unwrap();
    assert!(!log.contains(ORG_KEY), "{log}");

    // Without its account the proxy refuses, and that is no pass.
    let w = World::org_with("model_proxy: { required: true }\n", &eval(PLENTY), None, "");
    let said = w.digest(1);
    assert!(said.contains("PARTIAL"), "{said}");
    assert!(w.llm.calls().is_empty(), "it went around the proxy");
}

// ---- build hosts ------------------------------------------------------------

#[test]
fn host_check_result_is_shown_with_host_name() {
    let w = World::org(&exits("heavy", 0, ", where: host"), None, "");
    let _host = w.start_host();
    let said = w.human(0);
    assert!(said.contains("on the build host"), "{said}");
    let heavy = w.result("heavy");
    assert_eq!(heavy["status"], "passed", "{heavy}");
    assert!(!heavy["ran_on"].as_str().unwrap().is_empty());
}

#[test]
fn host_failure_has_file_and_line() {
    let junit = tempfile::tempdir().unwrap();
    let junit = junit.path().join("junit.xml");
    std::fs::write(&junit, FAILING_JUNIT).unwrap();
    let args = format!(
        "--write-file, \".preci/out/j.xml\", --from, {}, --exit, \"1\"",
        quoted(&junit)
    );
    let extra = ", where: host, kind: test, rerun_failed: 0, report: { format: junit, path: .preci/out/j.xml }";
    let w = World::org(&check("heavy", &args, extra), None, "");
    let _host = w.start_host();
    let said = w.digest(1);
    assert!(said.contains("gpu › adds"), "{said}");
    assert!(said.contains("src/gpu.test.ts:12"), "{said}");
    assert!(said.contains("on the build host"), "{said}");
    let next = said.lines().find(|l| l.starts_with("more: "));
    assert!(next.unwrap().contains("preci "), "{said}");
}

#[test]
fn unreachable_host_is_not_a_pass() {
    let heavy = exits("heavy", 0, ", where: host, host: { queue_timeout: 1s }");
    let w = World::org(&heavy, None, "");
    let said = w.digest(1);
    let result = w.result("heavy");
    assert_eq!(result["status"], "failed", "{said}");
    assert!(result["not_started"].is_object(), "{result}");
    assert_eq!(result["failures"], json!([]));
    // Uncommitted files can't get to a host, so that is a refusal.
    w.write("feature.txt", "two\n");
    let said = w.digest(1);
    assert!(said.contains("Commit your changes first"), "{said}");
    assert!(said.contains("nothing was sent"), "{said}");

    // Without an org there are no build hosts at all.
    let w = World::alone(&heavy);
    let out = w.preci(&["run"]).output().unwrap();
    assert_ne!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn local_checks_do_not_wait_for_the_host() {
    let signs = tempfile::tempdir().unwrap();
    let mark = signs.path().join("local-ran");
    // The host's check passes only once the local one has run.
    let heavy = check(
        "heavy",
        &format!(
            "--wait-for-file, {}, --wait-cap-ms, \"60000\"",
            quoted(&mark)
        ),
        ", where: host",
    );
    let local = check("local", &format!("--touch-file, {}", quoted(&mark)), "");
    let w = World::org(&(heavy + &local), None, "");
    let _host = w.start_host();
    w.digest(0);
    assert_eq!(w.result("heavy")["status"], "passed");
}

/// `os` says which host may take the check, not that this computer can leave it out.
#[test]
fn a_host_check_for_another_os_still_asks_for_a_host() {
    let other = if cfg!(target_os = "linux") {
        "windows"
    } else {
        "linux"
    };
    let extra = format!(", where: host, os: [{other}], host: {{ queue_timeout: 1s }}");
    let w = World::org(&exits("heavy", 0, &extra), None, "");
    w.digest(1);
    assert_eq!(w.result("heavy")["status"], "failed");
}

/// The run can't count any more, so nothing is spent on it.
#[test]
fn an_eval_is_not_paid_for_when_files_changed_during_the_run() {
    let edits = check("test", "--touch-file, feature.txt", "");
    let w = World::alone(&(edits + &eval(PLENTY)));
    w.digest(1);
    assert!(w.llm.calls().is_empty());
}

#[test]
fn an_eval_is_not_paid_for_when_the_host_fails() {
    let heavy = exits("heavy", 0, ", where: host, host: { queue_timeout: 1s }");
    let w = World::org(&heavy, None, &eval(PLENTY));
    w.digest(1);
    assert!(w.llm.calls().is_empty());
}

// ---- conditions -------------------------------------------------------------

#[test]
fn false_condition_skips_and_says_why() {
    let mark = tempfile::tempdir().unwrap();
    let mark = mark.path().join("started");
    let when = ", when: 'files.exists(f, f.startsWith(\"docs/\"))'";
    let docs = check("docs", &format!("--touch-file, {}", quoted(&mark)), when);
    let w = World::alone(&(exits("test", 0, "") + &docs));
    let said = w.human(0);
    assert!(said.contains("`when` is false for this change"), "{said}");
    assert!(!mark.exists());
    std::fs::create_dir(w.path().join("docs")).unwrap();
    // Uncommitted files are part of the change.
    w.write("docs/a.md", "a\n");
    w.human(0);
    assert!(mark.exists());
}

/// What can't be answered runs, and here every check fails when it runs.
#[test]
fn a_condition_that_cannot_be_answered_runs_the_check() {
    for when in ["files[99] == 'x'", "branch", "author == 'me'", "branch =="] {
        let w = World::alone(&exits("docs", 1, &format!(", when: \"{when}\"")));
        let out = w.preci(&["run"]).output().unwrap();
        assert_ne!(out.status.code(), Some(0), "{when}: {}", text(&out));
    }
    let w = World::alone(&exits("docs", 1, ", when: \"branch == 'x'\""));
    w.human(0);
    git(w.path(), &["checkout", "-q", "--detach"]);
    w.human(1);
}

#[test]
fn condition_applies_in_verified_runs_too() {
    let when = |branch: &str| format!(", when: \"branch == '{branch}'\"");
    let policy = exits("test", 0, "")
        + &exits("off", 1, &when("release"))
        + &exits("on", 0, &when("feature"));
    let w = World::org(&policy, None, "");
    let (_, run) = w.verified(0);
    assert_eq!(run.result, RunResult::Passed);
    let status = |name: &str| run.checks.iter().find(|c| c.name == name).unwrap().status;
    assert_eq!(status("off"), Outcome::Skipped);
    assert_eq!(status("on"), Outcome::Passed);
}

/// The approved config asks for the check always, so a `when` that was only edited in here can't
/// make the signed result green.
#[test]
fn an_edited_condition_does_not_excuse_a_required_check() {
    let w = World::org(&exits("test", 0, ""), None, &exits("mine", 1, ""));
    let yml = std::fs::read_to_string(w.path().join(".preci.yml")).unwrap();
    let edited = yml.replace("\"1\"] }", "\"1\"], when: \"branch == 'x'\" }");
    assert_ne!(edited, yml);
    w.change(".preci.yml", &edited);
    w.push();
    let out = w.preci(&["verify"]).output().unwrap();
    let (_, run) = w.server().submitted();
    assert_eq!(run.result, RunResult::Failed, "{}", text(&out));
}

// ---- quarantine -------------------------------------------------------------

const TESTS: &str = "test_it.py::test_a ok\ntest_it.py::test_b FAIL\ntest_it.py::test_c ok\n";

fn with_quarantine(test: &str, until: &str) -> World {
    World::org(&pytest(), Some(&quarantine(test, until)), "")
}

#[test]
fn quarantined_failure_passes_and_is_shown() {
    let until = day(10);
    let w = with_quarantine("test_it.py::test_b", &until);
    w.change("tests.txt", TESTS);
    for _ in 0..2 {
        let said = w.digest(0);
        let line = format!("test ✓ with 1 QUARANTINED failure  test_it.py::test_b (until {until})");
        assert!(said.contains(&line), "{said}");
    }
    let test = w.result("test");
    assert_eq!(test["quarantined"], json!(["test_it.py::test_b"]));
    assert_eq!(test["failures"].as_array().unwrap().len(), 1, "{test}");
}

#[test]
fn one_unlisted_failure_fails_the_check() {
    let w = with_quarantine("test_it.py::test_b", &day(10));
    w.change("tests.txt", &TESTS.replace("test_c ok", "test_c FAIL"));
    let said = w.digest(1);
    assert!(said.contains("test_c"), "{said}");
    assert!(!said.contains("QUARANTINED"), "{said}");
}

/// The listed name is the beginning of another one, and pytest leaves out both.
#[test]
fn a_listed_name_does_not_excuse_a_longer_one() {
    let w = with_quarantine("test_it.py::test_b", &day(10));
    let longer = TESTS.replace("test_c ok", "test_bc FAIL");
    w.change("tests.txt", &longer);
    let said = w.digest(1);
    assert!(said.contains("test_bc"), "{said}");
    // Also when the longer one passes: it was left out, so nobody knows.
    w.change("tests.txt", &longer.replace("test_bc FAIL", "test_bc ok"));
    let said = w.human(1);
    assert!(said.contains("left out other tests too"), "{said}");
}

/// One test can fail twice, itself and while it cleans up. Counted as two, it would hide that
/// another test was left out.
#[test]
fn a_test_that_fails_twice_counts_once() {
    let w = with_quarantine("test_it.py::test_b", &day(10));
    let twice = TESTS.replace("FAIL", "TWICE");
    w.change("tests.txt", &twice.replace("test_c", "test_bc"));
    let said = w.human(1);
    assert!(said.contains("left out other tests too"), "{said}");
    w.change("tests.txt", &twice);
    assert!(w.digest(0).contains("QUARANTINED"));
}

#[test]
fn a_second_reason_is_never_hidden() {
    let w = with_quarantine("test_it.py::test_b", &day(10));
    w.write("tests.txt", TESTS);
    w.change("low-coverage", "");
    let said = w.human(1);
    assert!(said.contains("it also fails without them"), "{said}");
}

#[test]
fn unstructured_failure_is_never_quarantined() {
    let w = with_quarantine("test_it.py::test_b", &day(10));
    w.write("tests.txt", TESTS);
    w.change("no-report", "");
    assert!(!w.digest(1).contains("QUARANTINED"));
}

#[test]
fn crash_without_failures_is_never_quarantined() {
    let w = with_quarantine("test_it.py::test_b", &day(10));
    w.write("tests.txt", TESTS);
    w.change("crash", "");
    assert!(!w.digest(1).contains("QUARANTINED"));
}

#[test]
fn expired_quarantine_fails_again() {
    let w = with_quarantine("test_it.py::test_b", &day(-1));
    w.change("tests.txt", TESTS);
    let said = w.digest(1);
    assert!(said.contains("test_b"), "{said}");
    assert!(!said.contains("QUARANTINED"), "{said}");
}

/// The listed test fails, passes alone, and then the whole check is killed and says nothing. The
/// list knows nothing of that, although the run without the listed test passes.
#[test]
fn a_crash_after_a_flaky_failure_is_never_quarantined() {
    let checks = pytest().replace("rerun_failed: 0", "rerun_failed: 1");
    let list = quarantine("test_it.py::test_b", &day(10));
    let w = World::org(&checks, Some(&list), "");
    w.write("tests.txt", TESTS);
    w.change("flaky-then-crash", "");
    let said = w.digest(1);
    assert!(!said.contains("QUARANTINED"), "{said}");
}

/// Behind a wrapper no test can be left out, so there is no proof.
#[test]
fn a_wrapper_keeps_the_check_failed_and_says_so() {
    let junit = tempfile::tempdir().unwrap();
    let junit = junit.path().join("junit.xml");
    std::fs::write(&junit, FAILING_JUNIT).unwrap();
    let args = format!(
        "--write-file, \".preci/out/j.xml\", --from, {}, --exit, \"1\"",
        quoted(&junit)
    );
    let extra = ", kind: test, rerun_failed: 0, report: { format: junit, path: .preci/out/j.xml }";
    let list = quarantine("gpu › adds", &day(10));
    let w = World::org(&check("test", &args, extra), Some(&list), "");
    let said = w.human(1);
    assert!(said.contains("stays failed"), "{said}");
    assert!(said.contains("call the test tool itself"), "{said}");
}

// ---- what is signed ---------------------------------------------------------

#[test]
fn attestation_carries_eval_host_and_quarantine() {
    let policy = pytest() + &exits("heavy", 0, ", where: host");
    let list = quarantine("test_it.py::test_b", &day(10));
    let w = World::org(&policy, Some(&list), &eval(PLENTY));
    let _host = w.start_host();
    w.change("tests.txt", TESTS);
    let (_, run) = w.verified(0);
    assert_eq!(run.result, RunResult::Passed);
    let of = |name: &str| run.checks.iter().find(|c| c.name == name).unwrap();
    assert_eq!(of("test").quarantined, ["test_it.py::test_b"]);
    let eval = of("answers").eval.as_ref().unwrap();
    assert_eq!(eval.verdict, EvalVerdict::Passed);
    assert_eq!((eval.pairs, eval.trials), (20, 3));
    assert_eq!(eval.base_commit.as_deref(), Some(run.base_commit.as_str()));
    let [host] = run.host_runs.as_slice() else {
        panic!("{} statements of hosts", run.host_runs.len());
    };
    let (commit, host) = unchecked(host).unwrap();
    assert_eq!(commit, git(w.path(), &["rev-parse", "HEAD"]));
    assert_eq!(host.checks[0].name, "heavy");
    assert_eq!(host.checks[0].status, Outcome::Passed);
    // The versions of this computer say nothing about a check that ran elsewhere.
    assert_eq!(of("heavy").toolchain, None);
    assert!(of("test").toolchain.is_some());
    assert!(host.checks[0].toolchain.is_some());
}

#[test]
fn eval_case_names_stay_on_this_computer() {
    let w = World::org(&eval(PLENTY), None, "");
    w.change("prompt.txt", BAD);
    let (_, run) = w.verified(1);
    let worst = w.result("answers")["eval"]["worst"].clone();
    let case = worst[0]["case"].as_str().unwrap().to_string();
    assert!(!case.is_empty());
    let eval = run.checks[0].eval.as_ref().unwrap();
    assert_eq!(eval.verdict, EvalVerdict::Regressed);
    assert!(eval.worst.is_empty());
    assert!(eval.why.is_empty());
    assert!(!serde_json::to_string(&run).unwrap().contains(&case));
}

/// Review 2026-12-24: the statement leaves the names out (`eval_case_names_stay_on_this_computer`),
/// but the digest that is sent next to it must not bring them along.
#[test]
fn eval_case_names_are_not_in_the_digest_that_the_server_gets() {
    let w = World::org(&eval(PLENTY), None, "");
    w.change("prompt.txt", BAD);
    let _ = w.verified(1);
    let worst = w.result("answers")["eval"]["worst"].clone();
    let case = worst[0]["case"].as_str().unwrap().to_string();
    let sent = w
        .server()
        .sql("SELECT digest AS it FROM attestations ORDER BY id", &[]);
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].contains(&case), "`{case}` was sent: {}", sent[0]);
}

/// With every new kind of check in the config, a command that is no push still starts no process
/// and reads no index and no config.
#[test]
fn hook_fast_path_unchanged() {
    let checks = eval(PLENTY)
        + &exits("heavy", 0, ", where: host")
        + &exits("docs", 0, ", when: \"branch == 'x'\"");
    let w = World::alone(&checks);
    for command in ["ls -la", "git status"] {
        let (code, said) = w.hook(command, |cmd| {
            cmd.env("PRECI_TEST_TRIPWIRE", "process,config,index");
        });
        assert_eq!(code, Some(0), "{command}: {said}");
    }
}
