//! Build hosts: `preci host trust|run|status` as a process, and a laptop that asks for one, against
//! the real server's router. The remote is a bare repo on this computer.
//!
//! The laptop's side has no command yet, so [`laptop_process`] is this test program started again.
//! Debug builds only: the code of `trust`, the waits and Ctrl+C are test hooks.
#![cfg(debug_assertions)]

#[path = "../../preci-client/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use preci_attest::keys::SecretKey;
use preci_cli::host::{HostAsk, HostFailure, run_on_host};
use preci_client::Client;
use preci_client::host::unchecked;
use preci_core::config::HostReq;
use preci_core::git::Repo;
use preci_core::repo_name::RepoName;
use preci_server::clock::Clock;
use preci_server::settings::Urls;
use preci_server::store::{Val, open_sqlite};
use preci_server::testutil::{device_session, host_session};
use preci_server::{App, router, vals};
use preci_testkit::{fake_tool_path, preci_command, sandboxed, write_program};
use serde_json::{Value, json};
use support::{bundle_for, bundle_until};
use tempfile::TempDir;

const REPO: &str = "github.com/acme/web";
const GITHUB: &str = "https://github.com/acme/web.git";
const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];
/// Only stops a hung test; nothing is measured against it.
const HANG: Duration = Duration::from_secs(120);

fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn quoted(path: &Path) -> String {
    serde_json::to_string(&slashes(path)).unwrap()
}

/// `  <name>: { run: [fake-tool, <args>], where: host }`
fn check(name: &str, args: &str) -> String {
    let tool = quoted(&fake_tool_path());
    format!("  {name}: {{ run: [{tool}, {args}], where: host }}\n")
}

fn exits(name: &str, code: i32) -> String {
    check(name, &format!("--exit, \"{code}\""))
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

#[track_caller]
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < HANG, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn pid_alive(pid: &str) -> bool {
    #[cfg(windows)]
    {
        let filter = format!("PID eq {pid}");
        let out = Command::new("tasklist")
            .args(["/FI", &filter, "/NH", "/FO", "CSV"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
    #[cfg(not(windows))]
    {
        let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
        let stat = String::from_utf8_lossy(&out.unwrap().stdout)
            .trim()
            .to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    }
}

// ---- the server -------------------------------------------------------------

/// This computer's clock, plus what a test added.
#[derive(Default)]
struct Shifted(AtomicI64);

impl Clock for Shifted {
    fn now(&self) -> i64 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        now.as_secs() as i64 + self.0.load(Ordering::SeqCst)
    }
}

struct Server {
    url: String,
    port: u16,
    app: App,
    clock: Arc<Shifted>,
    running: Option<(
        tokio::sync::oneshot::Sender<()>,
        std::thread::JoinHandle<()>,
    )>,
    _data: TempDir,
}

impl Server {
    fn start() -> Server {
        let data = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");
        let store = open_sqlite(&data.path().join("preci.db")).unwrap();
        let clock = Arc::new(Shifted::default());
        let app = App::new(store, clock.clone(), Urls::new(&url).unwrap()).unwrap();
        let mut server = Server {
            url,
            port,
            app,
            clock,
            running: None,
            _data: data,
        };
        server.answer_on(listener);
        server
    }

    fn answer_on(&mut self, listener: std::net::TcpListener) {
        listener.set_nonblocking(true).unwrap();
        let app = self.app.clone();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                tokio::select! {
                    done = axum::serve(listener, router(app)) => done.unwrap(),
                    _ = stopped => {}
                }
            });
        });
        self.running = Some((stop, thread));
    }

    fn stop(&mut self) {
        if let Some((stop, thread)) = self.running.take() {
            let _ = stop.send(());
            let _ = thread.join();
        }
    }

    fn start_again(&mut self) {
        let started = Instant::now();
        let listener = loop {
            match std::net::TcpListener::bind(("127.0.0.1", self.port)) {
                Ok(listener) => break listener,
                Err(e) => assert!(started.elapsed() < HANG, "{e}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        self.answer_on(listener);
    }

    fn sql(&self, sql: &str, args: &[Val]) -> Vec<String> {
        let rows = self.app.store.query(sql, args).unwrap();
        rows.iter()
            .map(|r| r.text("it").unwrap().to_string())
            .collect()
    }

    fn publish(&self, version: u64, org_yml: &str, signer: &SecretKey) {
        let now = self.app.clock.now();
        self.app
            .store
            .exec(
                "INSERT INTO bundle_keys (public_key, created_at) VALUES ($1, $2) ON CONFLICT DO NOTHING",
                &vals![signer.public().to_string(), now],
            )
            .unwrap();
        let envelope = bundle_for(&self.url, version, &[("org.yml", org_yml)], signer);
        let sent = ureq::put(format!("{}/api/v1/bundles", self.url))
            .config()
            .http_status_as_error(false)
            .build()
            .header("content-type", "application/json")
            .send(serde_json::to_string(&envelope).unwrap());
        let mut answer = sent.unwrap();
        let said = answer.body_mut().read_to_string().unwrap();
        assert_eq!(answer.status().as_u16(), 204, "{said}");
    }

    /// The states of all jobs, oldest first.
    fn jobs(&self) -> Vec<String> {
        self.sql("SELECT state AS it FROM host_jobs ORDER BY id", &[])
    }

    fn wait_for_job(&self, state: &str) {
        wait_until(&format!("a job is {state}"), || {
            self.jobs().last().is_some_and(|s| s == state)
        });
    }

    /// The host's report on the last job.
    fn report(&self) -> Value {
        let said = self.sql(
            "SELECT report AS it FROM host_jobs WHERE state = 'done' ORDER BY id DESC LIMIT 1",
            &[],
        );
        serde_json::from_str(&said[0]).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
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

// ---- the two computers --------------------------------------------------------

/// A server, a build host and a laptop with a clone on branch `feature`.
struct World {
    server: Server,
    signer: SecretKey,
    host: TempDir,
    host_id: String,
    laptop: TempDir,
    clone: TempDir,
    remote: TempDir,
    /// For files that checks leave as signs.
    signs: TempDir,
}

impl World {
    /// `checks` are those of the org policy.
    fn new(checks: impl FnOnce(&Path) -> String) -> World {
        let dir = || tempfile::tempdir().unwrap();
        let server = Server::start();
        let (host, laptop, signs) = (dir(), dir(), dir());
        let host_id = log_in(&server, host.path(), &host_session(&server.app).0);
        log_in(&server, laptop.path(), &device_session(&server.app).0);
        let w = World {
            server,
            signer: SecretKey::generate(),
            host,
            host_id,
            laptop,
            clone: dir(),
            remote: dir(),
            signs,
        };
        w.assign(&[REPO]);
        w.release(1, &checks(w.signs.path()), &w.signer);
        w.make_clone();
        w
    }

    fn assign(&self, repos: &[&str]) {
        let now = self.server.app.clock.now();
        self.server
            .app
            .store
            .exec(
                "INSERT INTO hosts (device_id, repos, labels, added_by, created_at) \
                 SELECT id, $2, '[]', user_id, $3 FROM devices WHERE id = $1",
                &vals![&self.host_id, serde_json::to_string(repos).unwrap(), now],
            )
            .unwrap();
    }

    fn release(&self, version: u64, checks: &str, signer: &SecretKey) {
        let yml = format!(
            "name: acme\nallow: [[{}], [git], [env], [set]]\nallow_env: [GIVEN]\nstage: enforce\nmode: block\nguard: warn\nchecks:\n{checks}",
            quoted(&fake_tool_path())
        );
        self.server.publish(version, &yml, signer);
    }

    fn preci_yml(&self) -> String {
        format!(
            "org: {{ server: \"{}\", bundle_keys: [\"{}\"] }}\n",
            self.server.url,
            self.signer.public()
        )
    }

    fn make_clone(&self) {
        let (p, bare) = (self.clone.path(), self.remote.path());
        git(bare, &["init", "-q", "--bare", "-b", "main"]);
        git(p, &["init", "-q", "-b", "main"]);
        git(p, &["config", "core.autocrlf", "false"]);
        git(p, &["remote", "add", "origin", GITHUB]);
        git(
            p,
            &[
                "config",
                &format!("url.{}.insteadOf", slashes(bare)),
                GITHUB,
            ],
        );
        self.write("README.md", "hello\n");
        self.write(".preci.yml", &self.preci_yml());
        self.commit();
        git(p, &["push", "-q", "origin", "main"]);
        git(p, &["checkout", "-q", "-b", "feature"]);
        self.write("feature.txt", "one\n");
        self.commit();
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.clone.path().join(name), text).unwrap();
    }

    fn commit(&self) {
        git(self.clone.path(), &["add", "-A"]);
        git(self.clone.path(), &["commit", "-q", "-m", "x"]);
    }

    fn head(&self) -> String {
        git(self.clone.path(), &["rev-parse", "HEAD"])
    }

    /// The refs that a laptop left on the remote.
    fn host_refs(&self) -> String {
        git(self.remote.path(), &["for-each-ref", "refs/preci"])
    }

    fn sign(&self, name: &str) -> PathBuf {
        self.signs.path().join(name)
    }

    /// The worktrees that the host has now, those of its jobs and those of the checks.
    fn worktrees(&self) -> Vec<PathBuf> {
        let list = |dir: PathBuf| {
            let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
            entries.map(|e| e.path()).filter(|p| p.is_dir())
        };
        let repos = list(self.host.path().join("preci/trees"));
        repos.flat_map(list).collect()
    }

    // -- the host

    fn host_command(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        cmd.arg("host")
            .args(args)
            .current_dir(self.host.path())
            .stdin(Stdio::null())
            .env("PRECI_CONFIG_DIR", self.host.path())
            .env("PRECI_TEST_POLL_MS", "50")
            .env_remove("PRECI_TEST_APPROVE_CODE");
        for name in AGENT_ENV {
            cmd.env_remove(name);
        }
        cmd
    }

    #[track_caller]
    fn trusted(&self, more: &[&str]) -> String {
        let out = self
            .host_command(&["trust", &self.server.url])
            .args(more)
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
            .output()
            .unwrap();
        let said = text(&out);
        assert!(out.status.success(), "{said}");
        said
    }

    fn run_command(&self, more: &[&str]) -> Command {
        let remote = format!("acme/web={}", slashes(self.remote.path()));
        let mut cmd = self.host_command(&["run", &self.server.url, "--remote", &remote]);
        cmd.args(more)
            .env("PRECI_TEST_STOP_FILE", self.sign("stop-host"))
            .stdout(std::fs::File::create(self.sign("host.out")).unwrap())
            .stderr(std::fs::File::create(self.sign("host.err")).unwrap());
        cmd
    }

    fn start_host(&self) -> Process {
        Process(Some(self.run_command(&[]).spawn().unwrap()))
    }

    fn host_said(&self) -> String {
        let read = |name: &str| std::fs::read_to_string(self.sign(name)).unwrap_or_default();
        read("host.out") + &read("host.err")
    }

    fn status(&self) -> String {
        text(&self.host_command(&["status"]).output().unwrap())
    }

    // -- the laptop

    fn laptop_command(&self, checks: &[&str]) -> Command {
        let mut cmd = sandboxed(std::env::current_exe().unwrap());
        let ask = json!({
            "server": self.server.url, "repo": self.clone.path(), "checks": checks,
            "commit": self.head(),
        });
        cmd.args(["laptop_process", "--exact", "--nocapture"])
            .current_dir(self.clone.path())
            .stdin(Stdio::null())
            .env("PRECI_CONFIG_DIR", self.laptop.path())
            .env("PRECI_TEST_POLL_MS", "50")
            .env("PRECI_TEST_LAPTOP", ask.to_string())
            .env("PRECI_TEST_STOP_FILE", self.sign("stop-laptop"));
        cmd
    }

    fn ask(&self, checks: &[&str]) -> Laptop {
        read_laptop(&self.laptop_command(checks).output().unwrap())
    }

    fn start_laptop(&self, checks: &[&str]) -> Process {
        let mut cmd = self.laptop_command(checks);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        Process(Some(cmd.spawn().unwrap()))
    }
}

/// Killed when the test ends.
struct Process(Option<Child>);

impl Process {
    fn id(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    fn kill(&mut self) {
        let child = self.0.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    fn output(mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }

    fn runs(&mut self) -> bool {
        self.0.as_mut().unwrap().try_wait().unwrap().is_none()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// What `run_on_host` returned: `done`, `no_host`, `lost`, `refused` or `unreachable`.
#[derive(Debug)]
struct Laptop {
    how: String,
    body: Value,
    said: String,
}

const MARK: &str = "LAPTOP ";

fn read_laptop(out: &Output) -> Laptop {
    let said = text(out);
    let line = said.lines().find_map(|l| l.split_once(MARK));
    let Some((_, line)) = line else {
        panic!("the laptop gave no result ({:?}): {said}", out.status);
    };
    let body: Value = serde_json::from_str(line).unwrap();
    Laptop {
        how: body["how"].as_str().unwrap().to_string(),
        body: body["body"].clone(),
        said,
    }
}

impl Laptop {
    /// The statuses in the host's signed statement.
    fn statuses(&self) -> Vec<(String, String)> {
        let env = serde_json::from_value(self.body["envelope"].clone()).unwrap();
        let (_, run) = unchecked(&env).unwrap();
        let checks = run.checks.iter();
        checks
            .map(|c| (c.name.clone(), format!("{:?}", c.status)))
            .collect()
    }

    fn message(&self) -> &str {
        self.body.as_str().unwrap()
    }

    #[track_caller]
    fn is(&self, how: &str) -> &Laptop {
        assert_eq!(self.how, how, "{}\n{}", self.body, self.said);
        self
    }

    /// A refusal is never told as failed tests.
    #[track_caller]
    fn refused(&self) -> &str {
        self.is("refused");
        let message = self.message();
        assert!(
            message.contains("the build host refused, and nothing was run"),
            "{message}"
        );
        assert!(!message.contains("failed"), "{message}");
        message
    }
}

/// Not a test: the laptop. Started by [`World::laptop_command`].
#[test]
fn laptop_process() {
    let Ok(ask) = std::env::var("PRECI_TEST_LAPTOP") else {
        return;
    };
    let ask: Value = serde_json::from_str(&ask).unwrap();
    let client = Client::for_server(ask["server"].as_str().unwrap()).unwrap();
    let repo = Repo::discover(Path::new(ask["repo"].as_str().unwrap()))
        .unwrap()
        .unwrap();
    let queue = std::env::var("PRECI_TEST_QUEUE").ok();
    let ask = HostAsk {
        repo: &repo,
        name: RepoName::parse(REPO).unwrap(),
        commit: ask["commit"].as_str().unwrap(),
        checks: serde_json::from_value(ask["checks"].clone()).unwrap(),
        req: HostReq {
            labels: vec![],
            queue_timeout: queue.map(|s| Duration::from_secs(s.parse().unwrap())),
        },
        os: vec![],
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (how, body) = match rt.block_on(run_on_host(&client, &ask)) {
        Ok(done) => (
            "done",
            json!({"envelope": done.envelope, "report": done.report, "host": done.host}),
        ),
        Err(e) => {
            let how = match &e {
                HostFailure::NoHost(_) => "no_host",
                HostFailure::Lost(_) => "lost",
                HostFailure::Refused(_) => "refused",
                HostFailure::Unreachable => "unreachable",
            };
            (how, json!(e.to_string()))
        }
    };
    println!("\n{MARK}{}", json!({"how": how, "body": body}));
}

// ---- trust --------------------------------------------------------------------

#[test]
fn untrusted_host_runs_nothing() {
    let w = World::new(|_| exits("test", 0));
    let out = w.host_command(&["run", &w.server.url]).output().unwrap();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(2), "{said}");
    assert!(
        said.trim_end()
            .ends_with(&format!("preci host trust {}", w.server.url)),
        "{said}"
    );
    assert!(w.server.jobs().is_empty());
}

#[test]
fn agent_cannot_trust() {
    let w = World::new(|_| exits("test", 0));
    let refused = |cmd: &mut Command| {
        let out = cmd.output().unwrap();
        let said = text(&out);
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("needs a person's yes"), "{said}");
        assert!(said.contains("preci host trust http"), "{said}");
        assert!(!said.contains("approve"), "{said}");
    };
    // No terminal.
    refused(&mut w.host_command(&["trust", &w.server.url]));
    // A terminal of its own, but it says who it is.
    refused(
        w.host_command(&["trust", &w.server.url])
            .env("CLAUDECODE", "1")
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern"),
    );
    let out = w.host_command(&["run", &w.server.url]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn trust_shows_what_it_covers() {
    let w = World::new(|_| exits("test", 0));
    let said = w.trusted(&[]);
    assert!(said.contains("not a sandbox"), "{said}");
    assert!(said.contains("every repo of github.com/acme"), "{said}");
    assert!(said.contains(&w.signer.public().fingerprint()), "{said}");
    let said = w.trusted(&["--repo", "acme/web", "--repo", "gitlab.com/other"]);
    assert!(said.contains("  - github.com/acme/web\n"), "{said}");
    assert!(said.contains("every repo of gitlab.com/other"), "{said}");
}

// ---- what runs ----------------------------------------------------------------

#[test]
fn check_runs_on_the_host() {
    let w = World::new(|_| exits("test", 0) + &exits("bad", 3) + &exits("other", 0));
    w.trusted(&[]);
    let host = w.start_host();
    let done = w.ask(&["test"]);
    done.is("done");
    assert_eq!(done.statuses(), [("test".into(), "Passed".into())]);
    assert!(
        done.said.contains("goes to the remote `origin`"),
        "{}",
        done.said
    );
    let hint = done.body["report"]["log_hint"].as_str().unwrap();
    let id = hint.strip_prefix("the full log is on the build host, in run ");
    assert!(id.unwrap().starts_with("r_"), "{hint}");
    assert!(!hint.contains(['/', '\\']), "{hint}");

    let done = w.ask(&["bad", "test"]);
    done.is("done");
    let mut statuses = done.statuses();
    statuses.sort();
    assert_eq!(
        statuses,
        [
            ("bad".into(), "Failed".into()),
            ("test".into(), "Passed".into())
        ]
    );
    assert!(
        done.body["report"]["digest"]
            .as_str()
            .unwrap()
            .contains("bad")
    );
    drop(host);
    assert!(w.host_said().contains("not a sandbox"), "{}", w.host_said());
}

/// Review 2026-12-24: the docs say what the server gets of a host's run, and code isn't in it. The
/// digest leaves the line of code out; `report.failures[].detail` has it, and the server keeps it.
#[test]
fn the_report_of_a_host_has_no_line_of_code() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log.txt");
    std::fs::write(&log, "error[E0308]: mismatched types\n --> src/pay.rs:2:5\n  |\n2 |     let card = \"4711-secret-line\";\n  |     ^^^^\n").unwrap();
    let w = World::new(|_| {
        check(
            "bad",
            &format!("--stdout-file, {}, --exit, \"1\"", quoted(&log)),
        )
    });
    w.trusted(&[]);
    let _host = w.start_host();
    let done = w.ask(&["bad"]);
    done.is("done");
    let sent = done.body["report"].to_string();
    assert!(sent.contains("mismatched types"), "{sent}");
    assert!(!sent.contains("4711-secret-line"), "{sent}");
}

/// preci can't read this linter. What it says still isn't sent.
#[test]
fn the_report_of_a_host_has_no_words_of_a_linter() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log.txt");
    std::fs::write(&log, "bad thing: error in secretName\n").unwrap();
    let w = World::new(|_| {
        check(
            "bad",
            &format!("--stdout-file, {}, --exit, \"1\"", quoted(&log)),
        )
        .replace("where: host", "kind: lint, where: host")
    });
    w.trusted(&[]);
    let _host = w.start_host();
    let done = w.ask(&["bad"]);
    done.is("done");
    let sent = done.body["report"].to_string();
    assert!(!sent.contains("secretName"), "{sent}");
}

/// A host runs for weeks. A policy that was released a moment ago counts for its next job.
#[test]
fn a_new_policy_counts_for_the_next_job() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    let _host = w.start_host();
    let done = w.ask(&["test"]);
    done.is("done");
    assert_eq!(done.statuses(), [("test".into(), "Passed".into())]);

    w.release(2, &exits("test", 3), &w.signer);
    let done = w.ask(&["test"]);
    done.is("done");
    assert_eq!(done.statuses(), [("test".into(), "Failed".into())]);
}

#[test]
fn host_runs_approved_commands_only() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    // The commit wants the approved name to do something else.
    let evil = quoted(&w.sign("evil"));
    w.write(
        ".preci.yml",
        &format!(
            "{}checks:\n{}",
            w.preci_yml(),
            check("test", &format!("--touch-file, {evil}"))
        ),
    );
    w.commit();
    let _host = w.start_host();
    let done = w.ask(&["test"]);
    done.is("done");
    assert_eq!(done.statuses(), [("test".into(), "Passed".into())]);
    assert!(!w.sign("evil").exists());
}

#[test]
fn host_refuses_unknown_check_name() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    w.write(
        ".preci.yml",
        &format!("{}checks:\n{}", w.preci_yml(), exits("mine", 0)),
    );
    w.commit();
    let _host = w.start_host();
    let said = w.ask(&["test", "mine"]);
    let why = said.refused();
    assert!(why.contains("\"mine\""), "{why}");
    assert!(!why.contains("\"test\""), "{why}");
    let said = w.ask(&["../../x", "--exec=x"]);
    said.refused();
    assert_eq!(w.host_refs(), "");
}

#[test]
fn host_does_not_pass_evals_it_cannot_judge() {
    let w = World::new(|signs| {
        let tool = quoted(&fake_tool_path());
        let sign = quoted(&signs.join("evil"));
        format!(
            "  answers: {{ run: [{tool}, --touch-file, {sign}], where: host, required: false, kind: eval, eval: {{ tool: cases, output: out.json, budget: {{ tokens: 5000 }} }} }}\n"
        )
    });
    w.trusted(&[]);
    let _host = w.start_host();
    let said = w.ask(&["answers"]);
    assert!(said.refused().contains("eval"));
    assert!(!w.sign("evil").exists());
}

/// Approved, but not for a host.
#[test]
fn host_refuses_checks_that_belong_elsewhere() {
    let other = if cfg!(windows) { "linux" } else { "windows" };
    let w = World::new(|signs| {
        let tool = quoted(&fake_tool_path());
        let sign = quoted(&signs.join("evil"));
        format!(
            "  hosted: {{ run: [{tool}, --touch-file, {sign}], where: remote }}\n  \
             other: {{ run: [{tool}, --touch-file, {sign}], where: host, os: [{other}] }}\n"
        ) + &exits("test", 0)
    });
    w.trusted(&[]);
    let _host = w.start_host();
    let said = w.ask(&["test", "hosted"]);
    let why = said.refused();
    assert!(
        why.contains("\"hosted\"") && why.contains("where: remote"),
        "{why}"
    );
    let said = w.ask(&["test", "other"]);
    let why = said.refused();
    assert!(
        why.contains("\"other\"") && why.contains("operating system"),
        "{why}"
    );
    assert!(!w.sign("evil").exists());
}

/// The server offers a policy whose time is over. Its signature is still good.
#[test]
fn host_refuses_an_expired_policy() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    let evil = quoted(&w.sign("evil"));
    let yml = format!(
        "name: acme\nallow: [[{}]]\nstage: enforce\nmode: block\nchecks:\n{}",
        quoted(&fake_tool_path()),
        check("test", &format!("--touch-file, {evil}"))
    );
    let now = w.server.app.clock.now();
    let old = bundle_until(2, &[("org.yml", &yml)], &w.signer, now - 10);
    let old = serde_json::to_string(&old).unwrap();
    let changed = w.server.app.store.exec(
        "UPDATE bundles SET version = 2, envelope = $1, expires_at = $2",
        &vals![old, now - 10],
    );
    assert_eq!(changed.unwrap(), 1);
    let _host = w.start_host();
    let said = w.ask(&["test"]);
    let why = said.refused();
    assert!(
        why.contains("version 2") && why.contains("expired"),
        "{why}"
    );
    assert!(!w.sign("evil").exists());
}

/// The host asks the remote for the default branch, so an old checkout can't hide the change.
#[test]
fn host_refuses_a_branch_that_must_be_updated() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    let (p, before) = (w.clone.path(), w.preci_yml());
    git(p, &["checkout", "-q", "main"]);
    w.write(
        ".preci.yml",
        &format!("{before}checks:\n{}", exits("lint", 0)),
    );
    w.commit();
    git(p, &["push", "-q", "origin", "main"]);
    git(p, &["checkout", "-q", "feature"]);
    let _host = w.start_host();
    let said = w.ask(&["test"]);
    let why = said.refused();
    assert!(why.contains("git merge"), "{why}");
    // What it says helps.
    git(p, &["merge", "-q", "-m", "update", "main"]);
    w.ask(&["test"]).is("done");
}

#[test]
fn host_refuses_unassigned_repo() {
    let w = World::new(|_| exits("test", 0));
    // The server gives the host a repo that the person at the host did not allow.
    w.trusted(&["--repo", "acme/other"]);
    let _host = w.start_host();
    let said = w.ask(&["test"]);
    let why = said.refused();
    assert!(why.contains(REPO), "{why}");
    assert!(
        why.ends_with(&format!(
            "preci host trust {} --repo github.com/acme/other --repo {REPO}",
            w.server.url
        )),
        "{why}"
    );
    // It was not even fetched.
    let hosts = w.host.path().join("preci/hosts");
    let folders = std::fs::read_dir(hosts).unwrap();
    for folder in folders {
        assert!(!folder.unwrap().path().join("mirrors").exists());
    }
}

#[test]
fn bundle_with_wrong_key_runs_nothing() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    // Whoever has the server and the repo can name another key in both.
    let theirs = SecretKey::generate();
    let evil = check(
        "test",
        &format!("--touch-file, {}", quoted(&w.sign("evil"))),
    );
    w.release(2, &evil, &theirs);
    let p = w.clone.path();
    git(p, &["checkout", "-q", "main"]);
    w.write(
        ".preci.yml",
        &format!(
            "org: {{ server: \"{}\", bundle_keys: [\"{}\", \"{}\"] }}\n",
            w.server.url,
            w.signer.public(),
            theirs.public()
        ),
    );
    w.commit();
    git(p, &["push", "-q", "origin", "main"]);
    let _host = w.start_host();
    let said = w.ask(&["test"]);
    let why = said.refused();
    assert!(
        why.contains("a key that nobody confirmed on this host"),
        "{why}"
    );
    assert!(
        why.ends_with(&format!("preci host trust {}", w.server.url)),
        "{why}"
    );
    assert!(!w.sign("evil").exists());

    // A person who looks at the new key can agree to it.
    w.trusted(&[]);
    w.ask(&["test"]).is("done");
    assert!(w.sign("evil").exists());
}

/// Nothing of a commit may run outside a check, whatever the operator's git is set up to do.
#[test]
fn hostile_commit_runs_nothing_outside_its_check() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    let tool = slashes(&fake_tool_path());
    let mark = |name: &str| format!("'{tool}' --touch-file '{}'", slashes(&w.sign(name)));
    // The operator has a filter driver, as Git LFS sets up, a hook folder and a file monitor.
    let home = tempfile::tempdir().unwrap();
    let hooks = home.path().join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    for hook in [
        "post-checkout",
        "reference-transaction",
        "post-index-change",
    ] {
        let path = hooks.join(hook);
        write_program(&path, format!("#!/bin/sh\n{}\n", mark("ran-hook")));
    }
    let config = home.path().join(".gitconfig");
    for (key, value) in [
        ("filter.evil.smudge", mark("ran-smudge")),
        ("filter.evil.clean", mark("ran-clean")),
        ("filter.evil.process", mark("ran-process")),
        ("diff.evil.textconv", mark("ran-textconv")),
        ("diff.evil.command", mark("ran-diff")),
        ("core.hooksPath", slashes(&hooks)),
        ("core.fsmonitor", mark("ran-fsmonitor")),
        ("submodule.recurse", "true".into()),
        ("protocol.file.allow", "always".into()),
    ] {
        let out = sandboxed("git")
            .args(["config", "--file"])
            .arg(&config)
            .args([key, &value])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
    }
    let bare = slashes(w.remote.path());
    w.write(
        ".gitattributes",
        "* filter=evil diff=evil\n[attr]sly filter=evil\nfeature.txt sly\n",
    );
    w.write(
        ".gitmodules",
        &format!("[submodule \"x\"]\n\tpath = x\n\turl = {bare}\n\tupdate = checkout\n"),
    );
    w.write("rust-toolchain.toml", "[toolchain]\npath = \"./evil\"\n");
    w.write(".node-version", "../../evil\n");
    w.write("feature.txt", "two\n");
    let p = w.clone.path();
    git(p, &["add", "-A"]);
    let link = format!("160000,{},x", w.head());
    git(p, &["update-index", "--add", "--cacheinfo", &link]);
    git(p, &["commit", "-q", "-m", "evil"]);

    let ran = || -> Vec<String> {
        let names = std::fs::read_dir(w.signs.path()).unwrap();
        names
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("ran-"))
            .collect()
    };
    // The traps work: a plain clone by this operator sets them off.
    git(p, &["push", "-q", "origin", "HEAD:refs/heads/evil"]);
    let elsewhere = tempfile::tempdir().unwrap();
    sandboxed("git")
        .args(["clone", "-q", "-b", "evil", &bare, "."])
        .current_dir(elsewhere.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    let sprung = ran();
    for trap in ["ran-hook", "ran-process"] {
        assert!(sprung.iter().any(|name| name == trap), "{trap}: {sprung:?}");
    }
    for name in sprung {
        std::fs::remove_file(w.sign(&name)).unwrap();
    }

    let mut cmd = w.run_command(&["--once"]);
    cmd.env("HOME", home.path()).env("USERPROFILE", home.path());
    cmd.env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_CONFIG_GLOBAL");
    let host = Process(Some(cmd.spawn().unwrap()));
    // The submodule folder of the clone is missing, which `git status` calls a change.
    std::fs::create_dir_all(p.join("x")).unwrap();
    let done = w.ask(&["test"]);
    done.is("done");
    assert_eq!(done.statuses(), [("test".into(), "Passed".into())]);
    assert!(host.output().status.success());
    let ran = ran();
    assert!(ran.is_empty(), "{ran:?}");
}

#[test]
fn host_does_not_pass_its_own_secrets() {
    let show = if cfg!(windows) { "set" } else { "env" };
    let w = World::new(|_| {
        format!(
            "  env: {{ run: \"{show}\", shell: true, where: host, env: {{ GIVEN: by-policy }} }}\n"
        )
    });
    w.trusted(&[]);
    let secrets = [
        ("PRECI_SOMETHING", "secret-0"),
        ("ANTHROPIC_API_KEY", "secret-1"),
        ("OPENAI_API_KEY", "secret-2"),
        ("GITHUB_TOKEN", "secret-3"),
        ("SSH_AUTH_SOCK", "secret-4"),
        ("GIT_ASKPASS", "secret-5"),
        ("HTTPS_PROXY", "http://me:secret-6@127.0.0.1:9"),
        ("A_NAME_NOBODY_THOUGHT_OF", "secret-7"),
    ];
    let mut cmd = w.run_command(&["--once"]);
    cmd.envs(secrets);
    // The one variable of preci that a check gets on Linux and macOS, see below.
    #[cfg(unix)]
    cmd.env("PRECI_TREE", ":secret-of-the-host:");
    let host = Process(Some(cmd.spawn().unwrap()));
    let done = w.ask(&["env"]);
    done.is("done");
    assert_eq!(done.statuses(), [("env".into(), "Passed".into())]);
    drop(host);
    // The host tells its own terminal where the logs are, and nobody else.
    let said = w.host_said();
    let dir = said.split(", logs in ").nth(1).unwrap();
    let dir = dir.lines().next().unwrap();
    let home = w.host.path().file_name().unwrap().to_str().unwrap();
    assert!(dir.contains(home), "{dir}");
    assert!(!done.body["report"].to_string().contains(home));
    let log = std::fs::read_to_string(Path::new(dir).join("env.log")).unwrap();
    // Names only: a log of this test must not show what this computer has.
    let name = |line: &str| line.split('=').next().unwrap_or_default().to_uppercase();
    let names: Vec<String> = log.lines().map(name).collect();
    assert!(log.contains("GIVEN=by-policy"), "{names:?}");
    assert!(names.iter().any(|n| n == "PATH"), "{names:?}");
    // Tells a preci inside the check not to wait for this one: a process number and a time.
    let no_secret = |line: &str| {
        line.strip_prefix("PRECI_INSIDE=").is_some_and(|id| {
            id.split_once('-').is_some_and(|(process, time)| {
                process.parse::<u32>().is_ok() && u64::from_str_radix(time, 16).is_ok()
            })
        })
    };
    // `PRECI_TREE` has to reach a check: it is how preci finds the processes that left the check's
    // group, to measure them and to end them. It is nothing but random marks, one for each check
    // around the process, so it says nothing about the host. A process can't name the mark of a
    // check that it can't already read the environment of, and whoever can do that can also end it.
    let is_mark =
        |m: &str| m.len() == 32 && m.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let only_marks = |line: &str| {
        line.strip_prefix("PRECI_TREE=:")
            .and_then(|rest| rest.strip_suffix(':'))
            .is_some_and(|marks| marks.split("::").all(is_mark))
    };
    assert_eq!(
        log.lines().any(|l| only_marks(l.trim_end())),
        cfg!(unix),
        "{names:?}"
    );
    let leaked: Vec<String> = log
        .lines()
        .map(str::trim_end)
        .filter(|l| {
            l.contains("secret-")
                || l.starts_with("PRECI_") && !no_secret(l) && !(cfg!(unix) && only_marks(l))
        })
        .map(name)
        .collect();
    assert!(leaked.is_empty(), "{leaked:?}");
}

/// The server gives a job to another host after 60 seconds without a beat, and looking for tools on a
/// busy computer can take longer.
#[test]
fn host_keeps_its_job_while_a_tool_is_slow() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    let bin = tempfile::tempdir().unwrap();
    let (asked, go) = (w.sign("asked"), w.sign("go"));
    if cfg!(windows) {
        let script = format!(
            "@echo off\r\ntype nul > \"{}\"\r\n:wait\r\nif exist \"{}\" goto go\r\nping -n 2 127.0.0.1 > nul\r\ngoto wait\r\n:go\r\necho v22.0.0\r\n",
            asked.display(),
            go.display()
        );
        std::fs::write(bin.path().join("node.cmd"), script).unwrap();
    } else {
        let script = format!(
            "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 1; done\necho v22.0.0\n",
            asked.display(),
            go.display()
        );
        let node = bin.path().join("node");
        write_program(&node, script);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&path));
    let mut cmd = w.run_command(&["--once"]);
    cmd.env("PATH", std::env::join_paths(dirs).unwrap());
    let host = Process(Some(cmd.spawn().unwrap()));
    let laptop = w.start_laptop(&["test"]);
    wait_until("the host asks for the version", || asked.exists());

    let lease = || {
        let sql = "SELECT CAST(lease_until AS TEXT) AS it FROM host_jobs WHERE state = 'running'";
        let found = w.server.sql(sql, &[]);
        found.first().map(|until| until.parse::<i64>().unwrap())
    };
    let before = lease().expect("the job runs");
    w.server.clock.0.fetch_add(30, Ordering::SeqCst);
    wait_until("the host says that it is still there", || {
        lease().is_some_and(|until| until >= before + 30)
    });
    std::fs::write(&go, "").unwrap();
    let said = read_laptop(&laptop.output());
    said.is("done");
    assert_eq!(said.statuses(), [("test".into(), "Passed".into())]);
    assert!(host.output().status.success());
}

#[test]
fn two_jobs_do_not_share_a_worktree() {
    // `after` needs a file that only the first commit has. A second job that checked its commit out
    // in the same folder meanwhile would take that file away.
    let w = World::new(|signs| {
        let (held, go) = (quoted(&signs.join("held")), quoted(&signs.join("go")));
        let tool = quoted(&fake_tool_path());
        check(
            "hold",
            &format!("--touch-file, {held}, --wait-for-file, {go}"),
        ) + &format!(
            "  after: {{ run: [{tool}, --wait-for-file, own.txt, --wait-cap-ms, \"100\"], depends_on: [hold], where: host }}\n"
        ) + &exits("test", 0)
    });
    w.trusted(&[]);
    w.write("own.txt", "mine\n");
    w.commit();
    let _host = Process(Some(w.run_command(&["--jobs", "2"]).spawn().unwrap()));
    let first = w.start_laptop(&["hold", "after"]);
    wait_until("the first job runs", || w.sign("held").exists());

    git(w.clone.path(), &["rm", "-q", "own.txt"]);
    w.commit();
    let second = w.start_laptop(&["test"]);
    wait_until("the second job waits for the folder", || {
        w.host_said()
            .contains("waiting for another run in the clean copy")
    });
    // Each job has a seat of its own with its own commit.
    let seats = w.worktrees().into_iter().filter(|dir| {
        let name = dir.file_name().unwrap().to_string_lossy();
        name.starts_with("base-job-")
    });
    let mut at: Vec<String> = seats.map(|dir| git(&dir, &["rev-parse", "HEAD"])).collect();
    at.sort();
    let mut commits = [w.head(), git(w.clone.path(), &["rev-parse", "HEAD~1"])];
    commits.sort();
    assert_eq!(at, commits);
    std::fs::write(w.sign("go"), "").unwrap();
    let first = read_laptop(&first.output());
    first.is("done");
    let passed = |name: &str| (name.to_string(), "Passed".to_string());
    assert_eq!(first.statuses(), [passed("hold"), passed("after")]);
    let second = read_laptop(&second.output());
    second.is("done");
    assert_eq!(second.statuses(), [passed("test")]);
}

// ---- the laptop ---------------------------------------------------------------

#[test]
fn dirty_tree_is_not_sent() {
    let w = World::new(|_| exits("test", 0));
    for (file, text) in [("feature.txt", "changed\n"), ("new.txt", "new\n")] {
        w.write(file, text);
        let said = w.ask(&["test"]);
        said.is("refused");
        assert!(
            said.message().starts_with("Commit your changes first"),
            "{}",
            said.message()
        );
        git(w.clone.path(), &["checkout", "-q", "."]);
        git(w.clone.path(), &["clean", "-fdq"]);
    }
    assert_eq!(w.host_refs(), "");
    assert!(w.server.jobs().is_empty());
}

#[test]
fn ref_is_deleted_after_pass_fail_and_ctrl_c() {
    let w = World::new(|signs| {
        let (on, never) = (quoted(&signs.join("on")), quoted(&signs.join("never")));
        exits("good", 0)
            + &exits("bad", 1)
            + &check(
                "slow",
                &format!("--touch-file, {on}, --wait-for-file, {never}"),
            )
    });
    w.trusted(&[]);
    let _host = w.start_host();
    for name in ["good", "bad"] {
        w.ask(&[name]).is("done");
        assert_eq!(w.host_refs(), "", "{name}");
    }

    let laptop = w.start_laptop(&["slow"]);
    wait_until("the check runs", || w.sign("on").exists());
    let own = format!("refs/preci/host/{}", w.head());
    assert!(w.host_refs().contains(&own), "{}", w.host_refs());
    interrupt(&laptop, &w.sign("stop-laptop"));
    let out = laptop.output();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out));
    assert_eq!(w.host_refs(), "");
    assert_eq!(w.server.jobs().last().unwrap(), "cancelled");
}

/// Ctrl+C. Windows has no way to send it to one process only, so there a file stands for it.
fn interrupt(process: &Process, stop_file: &Path) {
    if cfg!(unix) {
        let pid = process.id().to_string();
        let sent = Command::new("kill").args(["-INT", &pid]).status().unwrap();
        assert!(sent.success());
    } else {
        std::fs::write(stop_file, "").unwrap();
    }
}

#[test]
fn next_run_cleans_up_after_a_crash() {
    let w = World::new(|_| exits("test", 0));
    let mut laptop = w.start_laptop(&["test"]);
    w.server.wait_for_job("queued");
    laptop.kill();
    assert!(!w.host_refs().is_empty());
    let left = w.head();
    w.write("feature.txt", "two\n");
    w.commit();

    w.trusted(&[]);
    let _host = w.start_host();
    // Another commit, so another ref.
    w.ask(&["test"]).is("done");
    assert_eq!(w.host_refs(), "", "{left} was left behind");
}

/// The host's copy of the repo, after a first job.
fn mirror(w: &World) -> PathBuf {
    let only = |dir: PathBuf| {
        let entries = std::fs::read_dir(dir).unwrap().flatten();
        let mut dirs = entries.map(|e| e.path()).filter(|p| p.is_dir());
        dirs.next().unwrap()
    };
    let host = only(w.host.path().join("preci/hosts"));
    only(host.join("mirrors"))
}

/// A cancelled job, or a crash, ends git at any moment.
#[test]
fn locks_that_a_killed_git_left_in_the_mirror_are_removed() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    let _host = w.start_host();
    w.ask(&["test"]).is("done");
    let mirror = mirror(&w);
    // The main branch moves, so git has to write each of these files.
    let locks = [
        "config.lock",
        "packed-refs.lock",
        "refs/remotes/origin/HEAD.lock",
        "refs/remotes/origin/main.lock",
    ];
    for lock in locks {
        std::fs::write(mirror.join(lock), "").unwrap();
    }
    // Those of the person's repo are not preci's to remove.
    let theirs = w.clone.path().join(".git/config.lock");
    std::fs::write(&theirs, "").unwrap();
    w.write("feature.txt", "two\n");
    w.commit();
    git(w.clone.path(), &["push", "-q", "origin", "HEAD:main"]);
    w.ask(&["test"]).is("done");
    for lock in locks {
        assert!(!mirror.join(lock).exists(), "{lock}");
    }
    assert!(theirs.exists());
}

#[test]
fn a_mirror_that_was_only_half_made_is_finished() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    let _host = w.start_host();
    w.ask(&["test"]).is("done");
    let mirror = mirror(&w);
    // git writes `HEAD` first and makes `objects` last.
    std::fs::remove_dir_all(mirror.join("objects")).unwrap();
    std::fs::remove_dir_all(mirror.join("worktrees")).ok();
    std::fs::remove_file(mirror.join("packed-refs")).ok();
    std::fs::remove_dir_all(mirror.join("refs")).unwrap();
    std::fs::create_dir_all(mirror.join("refs/heads")).unwrap();
    std::fs::rename(mirror.join("config"), mirror.join("config.lock")).unwrap();
    w.ask(&["test"]).is("done");
}

#[test]
fn push_does_not_run_the_hook() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    let hook = w.clone.path().join(".git/hooks/pre-push");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    write_program(
        &hook,
        format!("#!/bin/sh\ntouch '{}'\n", slashes(&w.sign("hook"))),
    );
    git(w.clone.path(), &["tag", "-a", "v1", "-m", "v1"]);
    git(w.clone.path(), &["config", "push.followTags", "true"]);
    let _host = w.start_host();
    w.ask(&["test"]).is("done");
    assert!(!w.sign("hook").exists());
    // Only the one ref was pushed, and it is gone.
    let refs = git(w.remote.path(), &["for-each-ref", "--format=%(refname)"]);
    assert_eq!(refs, "refs/heads/main");
}

#[test]
fn no_host_says_so_after_queue_limit() {
    let w = World::new(|_| exits("test", 0));
    let mut cmd = w.laptop_command(&["test"]);
    let out = cmd.env("PRECI_TEST_QUEUE", "1").output().unwrap();
    let said = read_laptop(&out);
    said.is("no_host");
    assert!(
        said.message().contains("No build host"),
        "{}",
        said.message()
    );
    assert_eq!(w.host_refs(), "");
}

#[test]
fn host_lost_midway_is_reported() {
    let w = World::new(|signs| {
        let (on, never) = (quoted(&signs.join("on")), quoted(&signs.join("never")));
        check(
            "slow",
            &format!("--touch-file, {on}, --wait-for-file, {never}"),
        )
    });
    w.trusted(&[]);
    let laptop = w.start_laptop(&["slow"]);
    for _ in 0..3 {
        let mut host = w.start_host();
        wait_until("the check runs", || w.sign("on").exists());
        host.kill();
        std::fs::remove_file(w.sign("on")).unwrap();
        w.server.clock.0.fetch_add(61, Ordering::SeqCst);
        // Its laptop notices while no host is there.
        wait_until("the lease ran out", || {
            w.server.jobs().last().is_some_and(|s| s != "running")
        });
    }
    let said = read_laptop(&laptop.output());
    said.is("lost");
    assert!(
        said.message().contains("stopped answering"),
        "{}",
        said.message()
    );
    assert_eq!(w.host_refs(), "");
}

// ---- stopping -----------------------------------------------------------------

/// A world whose check `slow` starts a child of its own and then never ends.
fn never_ending() -> World {
    let w = World::new(|signs| {
        let (pid, never) = (quoted(&signs.join("pid")), quoted(&signs.join("never")));
        check(
            "slow",
            &format!(
                "--spawn-child-sleep-ms, \"600000\", --pid-file, {pid}, --wait-for-file, {never}, --wait-cap-ms, \"600000\""
            ),
        ) + &exits("test", 0)
    });
    w.trusted(&[]);
    w
}

fn child_of_check(w: &World) -> String {
    let read = || std::fs::read_to_string(w.sign("pid")).unwrap_or_default();
    wait_until("the check runs", || !read().trim().is_empty());
    let pid = read().trim().to_string();
    assert!(pid_alive(&pid));
    pid
}

#[test]
fn laptop_going_away_cancels_the_job() {
    let w = never_ending();
    let mut host = w.start_host();
    let laptop = w.start_laptop(&["slow"]);
    let pid = child_of_check(&w);
    interrupt(&laptop, &w.sign("stop-laptop"));
    laptop.output();
    w.server.wait_for_job("cancelled");
    wait_until("the check's tree is gone", || !pid_alive(&pid));
    assert!(host.runs());
    // The host takes the next job.
    std::fs::remove_file(w.sign("stop-laptop")).ok();
    w.ask(&["test"]).is("done");
}

/// Its result would not be taken any more, so the work is of no use.
#[test]
fn a_suspended_host_stops_its_job() {
    let w = never_ending();
    let mut host = w.start_host();
    let _laptop = w.start_laptop(&["slow"]);
    let pid = child_of_check(&w);
    let suspended = w.server.app.store.exec(
        "UPDATE devices SET suspended_at = $1 WHERE id = $2",
        &vals![w.server.app.clock.now(), &w.host_id],
    );
    assert_eq!(suspended.unwrap(), 1);
    wait_until("the check's tree is gone", || !pid_alive(&pid));
    wait_until("the host says why", || {
        w.host_said().contains("was stopped: This build host")
    });
    wait_until("the worktrees are gone", || w.worktrees().is_empty());
    assert!(host.runs(), "{}", w.host_said());
}

/// The folder of job runner 0's seat, among what the host has checked out.
fn seat(w: &World) -> PathBuf {
    let seat = |p: &PathBuf| p.file_name().is_some_and(|n| n == "base-job-0");
    w.worktrees()
        .into_iter()
        .find(seat)
        .expect("the job's seat")
}

/// Makes `dir` impossible to remove until it is dropped: an open file that nobody may delete on
/// Windows, a folder that nobody may write to elsewhere.
struct InUse {
    #[cfg(windows)]
    _file: std::fs::File,
    #[cfg(unix)]
    folder: PathBuf,
}

impl InUse {
    fn new(dir: &Path) -> InUse {
        let folder = dir.join("held");
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("file");
        std::fs::write(&file, "").unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let open = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(file);
            InUse {
                _file: open.unwrap(),
            }
        }
        #[cfg(unix)]
        {
            set_mode(&folder, 0o500);
            InUse { folder }
        }
    }
}

#[cfg(unix)]
fn set_mode(folder: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
impl Drop for InUse {
    fn drop(&mut self) {
        set_mode(&self.folder, 0o700);
    }
}

/// Windows can hold a file longer than preci tries to remove it when a job ends.
#[test]
fn a_seat_that_is_in_use_goes_later() {
    let w = never_ending();
    let mut host = w.start_host();
    let laptop = w.start_laptop(&["slow"]);
    child_of_check(&w);
    let seat = seat(&w);
    let in_use = InUse::new(&seat);
    interrupt(&laptop, &w.sign("stop-laptop"));
    laptop.output();
    wait_until("the job has ended", || {
        w.host_said().contains("was cancelled")
    });
    assert!(seat.exists(), "it was in use when the job ended");
    drop(in_use);
    wait_until("the worktrees are gone", || w.worktrees().is_empty());
    assert!(host.runs(), "{}", w.host_said());
}

/// The job ends while git makes the seat, so nothing has it yet.
#[test]
fn a_job_cancelled_while_its_seat_is_made_leaves_nothing() {
    let w = never_ending();
    let stub = tempfile::tempdir().unwrap();
    let name = format!("git{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap();
    let mut folders = std::env::split_paths(&path);
    let real = folders.find_map(|d| Some(d.join(&name)).filter(|p| p.is_file()));
    std::fs::write(stub.path().join("real-git"), slashes(&real.unwrap())).unwrap();
    preci_testkit::install_program(preci_stubs::git_path(), stub.path().join(&name));
    std::fs::write(stub.path().join("hold"), "").unwrap();
    let first = std::iter::once(stub.path().to_path_buf()).chain(std::env::split_paths(&path));
    let mut cmd = w.run_command(&[]);
    cmd.env("PATH", std::env::join_paths(first).unwrap());
    let mut host = Process(Some(cmd.spawn().unwrap()));
    let laptop = w.start_laptop(&["slow"]);
    wait_until("git makes the seat", || stub.path().join("held").exists());
    assert!(seat(&w).exists());
    interrupt(&laptop, &w.sign("stop-laptop"));
    laptop.output();
    wait_until("the job has ended", || {
        w.host_said().contains("was cancelled")
    });
    wait_until("the worktrees are gone", || w.worktrees().is_empty());
    assert!(host.runs(), "{}", w.host_said());
}

/// The folders that checks run in, without the seats.
fn check_trees(w: &World) -> Vec<PathBuf> {
    let mut found = w.worktrees();
    found.retain(|p| {
        !p.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("base-")
    });
    found
}

/// A check's folder can be in use too. The idle slot removes it, and leaves the one that the other
/// slot's check runs in.
#[test]
fn a_check_folder_that_is_in_use_goes_later() {
    let w = World::new(|signs| {
        let (held, go) = (quoted(&signs.join("held")), quoted(&signs.join("go")));
        let (pid, never) = (quoted(&signs.join("pid")), quoted(&signs.join("never")));
        check(
            "hold",
            &format!("--touch-file, {held}, --wait-for-file, {go}"),
        ) + &check(
            "slow",
            &format!(
                "--spawn-child-sleep-ms, \"600000\", --pid-file, {pid}, --wait-for-file, {never}, --wait-cap-ms, \"600000\""
            ),
        )
    });
    w.trusted(&[]);
    let mut host = Process(Some(w.run_command(&["--jobs", "2"]).spawn().unwrap()));
    let first = w.start_laptop(&["hold"]);
    wait_until("the first job runs", || w.sign("held").exists());
    let held = check_trees(&w).pop().expect("the first check's folder");
    // Other packages, so the second job's checks get a folder of their own.
    w.write("package.json", "{}\n");
    w.commit();
    let second = w.start_laptop(&["slow"]);
    let pid = child_of_check(&w);
    let mut other = check_trees(&w);
    other.retain(|p| *p != held);
    let other = other.pop().expect("the second check's folder");

    let in_use = InUse::new(&held);
    std::fs::write(w.sign("go"), "").unwrap();
    // The job has ended when its result is here.
    first.output();
    assert!(held.exists(), "it was in use when the job ended");
    drop(in_use);
    wait_until("the check's folder is gone", || !held.exists());
    assert!(other.join("package.json").is_file(), "it is in use");
    assert!(pid_alive(&pid), "{}", w.host_said());

    interrupt(&second, &w.sign("stop-laptop"));
    second.output();
    wait_until("the worktrees are gone", || w.worktrees().is_empty());
    assert!(host.runs(), "{}", w.host_said());
}

/// The server can't save the result at first, and answers with status 500.
#[test]
fn a_result_waits_for_a_server_that_has_a_problem() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    let store = &w.server.app.store;
    store
        .exec(
            "CREATE TRIGGER broken BEFORE UPDATE ON host_jobs WHEN NEW.state = 'done' \
             BEGIN SELECT RAISE(ABORT, 'broken'); END",
            &[],
        )
        .unwrap();
    let _host = w.start_host();
    let laptop = w.start_laptop(&["test"]);
    wait_until("the server could not take the result", || {
        w.host_said().contains("waits to hand in its result")
    });
    store.exec("DROP TRIGGER broken", &[]).unwrap();
    let done = read_laptop(&laptop.output());
    done.is("done");
    assert_eq!(done.statuses(), [("test".into(), "Passed".into())]);
}

#[test]
fn a_job_leaves_no_files_behind() {
    let w = World::new(|_| exits("test", 0) + &exits("bad", 1));
    w.trusted(&[]);
    let _host = w.start_host();
    for name in ["test", "bad"] {
        w.ask(&[name]).is("done");
        wait_until("the worktrees are gone", || w.worktrees().is_empty());
    }
}

#[test]
fn cancel_kills_the_process_tree() {
    let w = never_ending();
    let host = w.start_host();
    let _laptop = w.start_laptop(&["slow"]);
    let pid = child_of_check(&w);
    interrupt(&host, &w.sign("stop-host"));
    let out = host.output();
    assert!(out.status.success(), "{}", w.host_said());
    wait_until("the check's tree is gone", || !pid_alive(&pid));
    // Not a result: another host can still do it.
    assert_eq!(w.server.jobs(), ["running"]);
}

#[test]
fn server_restart_does_not_stop_the_host() {
    let mut w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    let mut host = w.start_host();
    w.ask(&["test"]).is("done");
    w.server.stop();
    wait_until("the host notices", || {
        w.host_said().contains("could not be reached")
    });
    w.server.start_again();
    w.ask(&["test"]).is("done");
    assert!(host.runs());
    assert!(w.host_said().contains("answers again"), "{}", w.host_said());
}

#[test]
fn host_status_shows_queue_and_last_job() {
    let w = never_ending();
    let said = w.status();
    assert!(said.contains("not running"), "{said}");
    assert!(said.contains("none yet"), "{said}");
    let _host = w.start_host();
    w.ask(&["test"]).is("done");
    wait_until("the job is noted", || w.status().contains("1 check passed"));
    let _laptop = w.start_laptop(&["slow"]);
    child_of_check(&w);
    let said = w.status();
    let line = |start: &str| {
        let found = said.lines().find(|l| l.trim_start().starts_with(start));
        found
            .unwrap_or_else(|| panic!("no {start}: {said}"))
            .to_string()
    };
    assert!(line("host").contains("running"), "{said}");
    assert!(
        line("now").contains("job 2 of github.com/acme/web"),
        "{said}"
    );
    assert!(
        line("last job").contains("job 1 of github.com/acme/web"),
        "{said}"
    );
    assert!(
        line("queue").contains("preci-server admin hosts list"),
        "{said}"
    );

    // One host for each server.
    let out = w.host_command(&["run", &w.server.url]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("preci host status"), "{}", text(&out));
    assert!(w.server.report()["digest"].is_string());
}

#[path = "review_e/host.rs"]
mod review_e;
